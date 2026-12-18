# Draws the Floe icon: python3 scripts/draw-icon.py assets
#
# A night sky with an aurora over dark water, two ice floes, and a cursor
# (the synergy-middle pointer outline) hopping from one floe to the other
# along a trail of dots. Drawn four times larger, then scaled down, for
# smooth edges. Needs Pillow.

import math
import sys

from PIL import Image, ImageDraw, ImageFilter

OUT = 1024
K = 4  # supersampling factor
S = OUT * K

# The synergy-middle pointer, in its 256-unit box (contrib/synergy-middle.svg).
POINTER = [(56, 12), (56, 216), (108, 163), (129, 208), (154, 196), (134, 152), (196, 152)]


def lerp(a, b, t):
    return tuple(round(a[i] + (b[i] - a[i]) * t) for i in range(len(a)))


def gradient(size, stops):
    """A vertical gradient through `stops`, a list of (position 0..1, rgba)."""
    w, h = size
    im = Image.new("RGBA", size)
    d = ImageDraw.Draw(im)
    for y in range(h):
        t = y / (h - 1)
        for (p0, c0), (p1, c1) in zip(stops, stops[1:]):
            if p0 <= t <= p1:
                d.line((0, y, w, y), fill=lerp(c0, c1, (t - p0) / (p1 - p0)))
                break
    return im


def s(v):
    return round(v * K)


def rounded_mask():
    m = Image.new("L", (S, S), 0)
    ImageDraw.Draw(m).rounded_rectangle((s(32), s(32), s(992), s(992)), radius=s(220), fill=255)
    return m


def draw():
    mask = rounded_mask()
    horizon = 0.66
    sky = gradient(
        (S, S),
        [(0.0, (34, 18, 92, 255)), (0.45, (52, 52, 168, 255)), (horizon, (70, 140, 220, 255)), (1.0, (70, 140, 220, 255))],
    )
    im = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    im.alpha_composite(sky)

    # Aurora: two soft bands.
    aur = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    ad = ImageDraw.Draw(aur)
    for (cx, cy, rx, ry, col, wdt) in [
        (520, 520, 620, 330, (90, 255, 190, 150), 70),
        (470, 560, 640, 300, (170, 120, 255, 120), 55),
    ]:
        ad.arc((s(cx - rx), s(cy - ry), s(cx + rx), s(cy + ry)), 200, 330, fill=col, width=s(wdt))
    aur = aur.filter(ImageFilter.GaussianBlur(s(28)))
    im.alpha_composite(aur)

    # Stars.
    d = ImageDraw.Draw(im)
    for (x, y, r) in [(170, 170, 5), (300, 120, 3.5), (820, 150, 4.5), (900, 300, 3), (690, 110, 3), (130, 330, 3)]:
        d.ellipse((s(x - r), s(y - r), s(x + r), s(y + r)), fill=(255, 255, 255, 230))

    # Water.
    water = gradient((S, S - s(1024 * horizon)), [(0.0, (22, 70, 150, 255)), (1.0, (10, 28, 80, 255))])
    im.alpha_composite(water, (0, s(1024 * horizon)))
    d = ImageDraw.Draw(im)
    for (y, x0, x1) in [(735, 120, 330), (790, 520, 760), (860, 200, 450), (900, 640, 900)]:
        d.rounded_rectangle((s(x0), s(y), s(x1), s(y + 7)), radius=s(4), fill=(120, 180, 240, 110))

    def floe(x0, x1, top, depth, inset):
        # reflection in the water
        refl = Image.new("RGBA", (S, S), (0, 0, 0, 0))
        ImageDraw.Draw(refl).ellipse((s(x0 - 10), s(top + depth + 26), s(x1 + 10), s(top + depth + 70)), fill=(5, 15, 45, 140))
        im.alpha_composite(refl.filter(ImageFilter.GaussianBlur(s(10))))
        dd = ImageDraw.Draw(im)
        side = [(x0, top + 34), (x1, top + 34), (x1 - 18, top + 34 + depth), (x0 + 18, top + 34 + depth)]
        dd.polygon([(s(x), s(y)) for x, y in side], fill=(120, 200, 245, 255))
        dd.polygon([(s(x), s(y)) for x, y in [(x0 + 18, top + 34 + depth - 10), (x1 - 18, top + 34 + depth - 10), (x1 - 18, top + 34 + depth), (x0 + 18, top + 34 + depth)]], fill=(80, 160, 225, 255))
        topface = Image.new("RGBA", (S, S), (0, 0, 0, 0))
        ImageDraw.Draw(topface).rounded_rectangle((s(x0 + inset), s(top), s(x1 - inset), s(top + 44)), radius=s(18), fill=(255, 255, 255, 255))
        im.alpha_composite(topface)
        dd = ImageDraw.Draw(im)
        dd.rounded_rectangle((s(x0 + inset + 20), s(top + 8), s(x0 + inset + 120), s(top + 16)), radius=s(4), fill=(205, 235, 255, 255))

    floe(110, 440, 640, 58, 26)
    floe(590, 910, 676, 50, 24)

    # Trail of dots from the left floe to the cursor.
    p0, p1, p2 = (300, 622), (400, 150), (660, 296)
    n = 10
    for i in range(n):
        t = 0.05 + 0.85 * i / (n - 1)
        x = (1 - t) ** 2 * p0[0] + 2 * (1 - t) * t * p1[0] + t * t * p2[0]
        y = (1 - t) ** 2 * p0[1] + 2 * (1 - t) * t * p1[1] + t * t * p2[1]
        r = 9 + 9 * t
        a = round(110 + 145 * t)
        d.ellipse((s(x - r), s(y - r), s(x + r), s(y + r)), fill=(255, 214, 90, a))

    # The cursor, scaled from its 256 box, with a soft shadow on the floe below.
    scale, ox, oy = 1.55, 588, 268
    pts = [(ox + x * scale, oy + y * scale) for x, y in POINTER]
    shadow = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    ImageDraw.Draw(shadow).ellipse((s(670), s(680), s(840), s(704)), fill=(0, 20, 60, 110))
    im.alpha_composite(shadow.filter(ImageFilter.GaussianBlur(s(8))))
    glow = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    ImageDraw.Draw(glow).polygon([(s(x), s(y)) for x, y in pts], fill=(255, 255, 255, 120))
    im.alpha_composite(glow.filter(ImageFilter.GaussianBlur(s(18))))
    d = ImageDraw.Draw(im)
    poly = [(s(x), s(y)) for x, y in pts]
    d.polygon(poly, fill=(255, 255, 255, 255))
    d.line(poly + [poly[0]], fill=(16, 18, 40, 255), width=s(32), joint="curve")
    for (x, y) in poly:
        r = s(16)
        d.ellipse((x - r, y - r, x + r, y + r), fill=(16, 18, 40, 255))
    d.polygon(poly, fill=(255, 255, 255, 255))

    out = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    out.paste(im, (0, 0), mask)
    return out.resize((OUT, OUT), Image.LANCZOS)


def main(folder):
    big = draw()
    big.save(f"{folder}/floe-1024.png")
    for size in (16, 24, 32, 48, 64, 128, 256):
        big.resize((size, size), Image.LANCZOS).save(f"{folder}/floe-{size}.png")


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else ".")
