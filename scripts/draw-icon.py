# Draws the Floe icon: python3 scripts/draw-icon.py assets
#
# Seen from above: two ice floes on open water, and a cursor (the
# synergy-middle pointer outline) hopping from one to the other along a soft
# trail, its shadow on the water below. Few, bold shapes so it still reads at small sizes.
# Drawn four times larger, then scaled down, for smooth edges. Needs Pillow.

import math
import sys

from PIL import Image, ImageChops, ImageDraw, ImageFilter

OUT = 1024
K = 4  # supersampling factor
S = OUT * K

# The synergy-middle pointer, in its 256-unit box (contrib/synergy-middle.svg).
POINTER = [(56, 12), (56, 216), (108, 163), (129, 208), (154, 196), (134, 152), (196, 152)]

INK = (18, 20, 46, 255)


def s(v):
    return round(v * K)


def lerp(a, b, t):
    return tuple(round(a[i] + (b[i] - a[i]) * t) for i in range(len(a)))


def water():
    """Open water from above: light in the middle, deep purple at the edges."""
    im = Image.new("RGBA", (S, S))
    px = im.load()
    inner, outer = (64, 170, 245), (60, 40, 170)
    cx, cy = S * 0.46, S * 0.44
    step = K * 2
    d = ImageDraw.Draw(im)
    for y in range(0, S, step):
        for x in range(0, S, step):
            r = math.hypot(x - cx, y - cy) / (S * 0.72)
            d.rectangle((x, y, x + step, y + step), fill=lerp(inner, outer, min(1.0, r)) + (255,))
    del px
    return im.filter(ImageFilter.GaussianBlur(K * 2))


def blob(points, smooth):
    """A rounded floe outline: the polygon grown and shrunk by `smooth`."""
    m = Image.new("L", (S, S), 0)
    ImageDraw.Draw(m).polygon([(s(x), s(y)) for x, y in points], fill=255)
    m = m.filter(ImageFilter.GaussianBlur(s(smooth)))
    return m.point(lambda v: 255 if v > 128 else 0)


def shifted(mask, dx, dy):
    return ImageChops.offset(mask, s(dx), s(dy))


def layer(im, rgba, mask):
    """Blends `rgba` over `im` where `mask` is set, at the colour's alpha."""
    top = Image.new("RGBA", (S, S), rgba[:3] + (0,))
    top.putalpha(mask.point(lambda v: v * rgba[3] // 255))
    im.alpha_composite(top)


def draw():
    im = water()
    d = ImageDraw.Draw(im)

    # Faint ripple rings around the floes.
    rings = Image.new("L", (S, S), 0)
    for (cx, cy, r) in [(300, 650, 240), (720, 770, 200)]:
        ImageDraw.Draw(rings).ellipse((s(cx - r), s(cy - r * 0.8), s(cx + r), s(cy + r * 0.8)), outline=255, width=s(8))
    layer(im, (255, 255, 255, 45), rings)

    floes = [
        [(150, 610), (230, 540), (380, 548), (452, 628), (420, 712), (300, 762), (186, 722)],
        [(596, 730), (668, 668), (812, 676), (878, 760), (826, 850), (676, 868), (606, 812)],
    ]
    for pts in floes:
        body = blob(pts, 6)
        layer(im, (10, 20, 70, 150), shifted(body, 16, 22).filter(ImageFilter.GaussianBlur(s(12))))
        layer(im, (150, 215, 250, 255), shifted(body, 6, 10))  # the edge seen at the side
        layer(im, (255, 255, 255, 255), body)

    # The hop: a soft trail from the left floe to the cursor, thin and faint
    # where it left, wider and brighter where the cursor is.
    trail = Image.new("L", (S, S), 0)
    td = ImageDraw.Draw(trail)
    p0, p1, p2 = (320, 560), (330, 330), (560, 250)
    steps = 120
    for i in range(steps + 1):
        t = i / steps
        x = (1 - t) ** 2 * p0[0] + 2 * (1 - t) * t * p1[0] + t * t * p2[0]
        y = (1 - t) ** 2 * p0[1] + 2 * (1 - t) * t * p1[1] + t * t * p2[1]
        r = 6 + 30 * t
        td.ellipse((s(x - r), s(y - r), s(x + r), s(y + r)), fill=round(60 + 160 * t))
    layer(im, (190, 240, 255, 255), trail.filter(ImageFilter.GaussianBlur(s(6))))

    # The cursor above the water, its shadow cast down and to the right.
    scale, ox, oy = 1.9, 520, 170
    pts = [(s(ox + x * scale), s(oy + y * scale)) for x, y in POINTER]
    sh = Image.new("L", (S, S), 0)
    ImageDraw.Draw(sh).polygon([(x + s(46), y + s(58)) for x, y in pts], fill=255)
    layer(im, (10, 20, 70, 130), sh.filter(ImageFilter.GaussianBlur(s(14))))
    d = ImageDraw.Draw(im)
    width = s(40)
    d.line(pts + [pts[0]], fill=INK, width=width, joint="curve")
    for (x, y) in pts:
        r = width // 2
        d.ellipse((x - r, y - r, x + r, y + r), fill=INK)
    d.polygon(pts, fill=(255, 255, 255, 255))

    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).rounded_rectangle((s(32), s(32), s(992), s(992)), radius=s(220), fill=255)
    out = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    out.paste(im, (0, 0), mask)
    return out.resize((OUT, OUT), Image.LANCZOS)


def main(folder):
    big = draw()
    big.save(f"{folder}/floe-1024.png")
    for size in (16, 24, 32, 48, 64, 128, 256, 512):
        big.resize((size, size), Image.LANCZOS).save(f"{folder}/floe-{size}.png")


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else ".")
