# Draws the Floe icon: python3 scripts/draw-icon.py assets
#
# A cursor crosses from one ice floe to another, trailing light. Writes
# floe.svg, then the PNGs and floe.ico from it. Soft edges are thin layers laid
# over one another, not SVG blur filters, which some renderers show as faint
# boxes. Needs Pillow, shapely and Chrome or Chromium (set CHROME to choose one).

import math
import os
import shutil
import subprocess
import sys
import tempfile

from PIL import Image
from shapely.geometry import Polygon

SIZES = (16, 24, 32, 48, 64, 128, 256, 512, 1024)
ICO = (16, 24, 32, 48, 64, 128, 256)

# The icon's box, and the blue tile in it.
VIEW, INSET, TILE, CORNER = 1024, 32, 960, 220

DEFS = """<defs>
<linearGradient id="bg" x1=".15" y1="0" x2=".85" y2="1"><stop offset="0" stop-color="#46b4fa"/><stop offset=".48" stop-color="#3b6fe6"/><stop offset="1" stop-color="#3a26a6"/></linearGradient>
<linearGradient id="top" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#ffffff"/><stop offset=".55" stop-color="#d3f5ff"/><stop offset="1" stop-color="#9fe2ff"/></linearGradient>
<radialGradient id="core" cx=".5" cy=".55" r=".6"><stop offset="0" stop-color="#8fe0ff" stop-opacity=".72"/><stop offset=".45" stop-color="#9fe5ff" stop-opacity=".40"/><stop offset=".82" stop-color="#bff0ff" stop-opacity="0"/></radialGradient>
<radialGradient id="sheen"><stop offset="0" stop-color="#fff" stop-opacity=".62"/><stop offset=".5" stop-color="#fff" stop-opacity=".34"/><stop offset="1" stop-color="#fff" stop-opacity="0"/></radialGradient>
<radialGradient id="pool"><stop offset="0" stop-color="#4f7fe0" stop-opacity=".12"/><stop offset=".5" stop-color="#4f7fe0" stop-opacity=".06"/><stop offset="1" stop-color="#4f7fe0" stop-opacity="0"/></radialGradient>
<linearGradient id="left" gradientUnits="userSpaceOnUse" x1="-60" y1="60" x2="40" y2="230"><stop offset="0" stop-color="#ffffff"/><stop offset="1" stop-color="#e9efff"/></linearGradient>
<linearGradient id="right" gradientUnits="userSpaceOnUse" x1="0" y1="20" x2="70" y2="220"><stop offset="0" stop-color="#e6edff"/><stop offset="1" stop-color="#9fb4f6"/></linearGradient>
<linearGradient id="edge" gradientUnits="userSpaceOnUse" x1="-80" y1="200" x2="90" y2="170"><stop offset="0" stop-color="#8ea2f0"/><stop offset=".5" stop-color="#6379e0"/><stop offset="1" stop-color="#4450bd"/></linearGradient>
</defs>"""

# The floes seen from above.
FRONT = [(-1.02, .06), (-.76, -.24), (-.42, -.35), (.08, -.60), (.40, -.45), (.78, -.33), (1.01, .10),
         (.82, .36), (.54, .42), (.30, .60), (-.18, .50), (-.52, .58), (-.86, .34)]
BACK = [(-1.0, -.02), (-.80, -.34), (-.34, -.42), (-.02, -.58), (.46, -.50), (.80, -.24), (1.0, .08),
        (.78, .42), (.30, .50), (-.08, .60), (-.56, .48), (-.88, .30)]


def rounded(points, radius, steps):
    """The polygon with its corners rounded; `radius` may differ by corner."""
    out = []
    for i, p in enumerate(points):
        r = radius[i] if isinstance(radius, list) else radius
        if not r:
            out.append(p)
            continue

        def toward(q):
            d = math.dist(p, q)
            k = min(r, d * .48) / d
            return p[0] + (q[0] - p[0]) * k, p[1] + (q[1] - p[1]) * k

        a, b = toward(points[i - 1]), toward(points[(i + 1) % len(points)])
        for j in range(steps + 1):
            t = j / steps
            out.append(tuple((1 - t) ** 2 * a[n] + 2 * t * (1 - t) * p[n] + t * t * b[n] for n in (0, 1)))
    return out


def line(points):
    return "M" + "L".join(f"{x:.1f} {y:.1f}" for x, y in points)


def path(points):
    return line(points) + "Z"


def hull(points):
    points = sorted(set(points))

    def half(run):
        out = []
        for c in run:
            while len(out) > 1 and ((out[-1][0] - out[-2][0]) * (c[1] - out[-2][1])
                                    - (out[-1][1] - out[-2][1]) * (c[0] - out[-2][0])) <= 0:
                out.pop()
            out.append(c)
        return out[:-1]

    return half(points) + half(points[::-1])


def mix(a, b, t):
    ca, cb = ([int(c[i:i + 2], 16) for i in (1, 3, 5)] for c in (a, b))
    return "#" + "".join(f"{round(x + (y - x) * t):02x}" for x, y in zip(ca, cb))


def camera(scale, cx, cy, tilt=math.radians(40), away=14):
    """From a place on the water, with its height, to a point of the picture."""
    def at(x, y, z=0):
        up = y * math.sin(tilt) + z * math.cos(tilt)
        k = away / (away + y * math.cos(tilt) - z * math.sin(tilt))
        return cx + x * scale * k, cy - up * scale * k
    return at


def below(x):
    """The share of a normal distribution below x."""
    return .5 * (1 + math.erf(x / math.sqrt(2)))


def alphas(wanted):
    """What each layer must add for the layers so far to reach `wanted`."""
    have = 0
    for w in wanted:
        yield 1 - (1 - w) / (1 - have)
        have = w


def haze(points, paint, opacity, spread, steps, attrs=""):
    """The shape with a soft edge: its outline grown and shrunk step by step."""
    shape = Polygon(points).buffer(0)
    at = [2.3 * (1 - 2 * (i + .5) / steps) for i in range(steps)]
    out = ""
    for z, a in zip(at, alphas([opacity * (1 - below(z)) for z in at])):
        grown = shape.buffer(z * spread, quad_segs=10).simplify(max(.05, spread * .012))
        d = "".join(path(list(ring.coords)[:-1])
                    for part in getattr(grown, "geoms", [grown]) if not part.is_empty
                    for ring in (part.exterior, *part.interiors))
        if d:
            out += f'<path d="{d}" fill-opacity="{a:.4f}"/>'
    return f'<g fill="{paint}"{attrs}>{out}</g>'


def soft_line(name, d, paint, opacity, width, spread, steps, attrs=""):
    """A line with soft sides, along the path `d`."""
    at = [(width / 2 + 2.4 * spread) * (1 - (i + .5) / steps) for i in range(steps)]
    want = [opacity * (below((x + width / 2) / spread) - below((x - width / 2) / spread)) for x in at]
    out = "".join(f'<use href="#{name}" stroke-width="{2 * x:.1f}" stroke-opacity="{a:.4f}"/>'
                  for x, a in zip(at, alphas(want)) if a > .0005)
    return (f'<defs><path id="{name}" d="{d}"/></defs>'
            f'<g fill="none" stroke="{paint}" stroke-linejoin="round" stroke-linecap="round"{attrs}>{out}</g>')


def floe(name, points, scale, cx, cy):
    """An ice floe: the top, the wall facing the viewer, and its glow in the water."""
    thick, deep = .32, .5
    cam = camera(scale, cx, cy)
    edge = rounded(points, .15, 18)
    n = len(edge)
    mx, my = (sum(p[i] for p in points) / len(points) for i in (0, 1))
    top = [cam(x, y, thick) for x, y in edge]
    low = [cam(x, y) for x, y in edge]
    under = hull(low + [cam(mx + (x - mx) * .62, my + (y - my) * .5, -deep) for x, y in edge])

    # The parts of the wall that face the viewer, from left to right.
    wall = []
    for i in range(n):
        j = (i + 1) % n
        ex, ey = edge[j][0] - edge[i][0], edge[j][1] - edge[i][1]
        length = math.hypot(ex, ey)
        if length < 1e-6:
            continue
        a, b, c = top[i], top[j], low[i]
        if (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]) > 0:
            wall.append((a, b, c, low[j], ey / length, -ex / length))
    wall.sort(key=lambda w: w[0][0] + w[1][0])
    x0, x1 = min(w[0][0] for w in wall), max(w[1][0] for w in wall)

    def tone(x):
        # The way the wall faces around x, so that its shade changes without steps.
        nx = ny = 0
        for a, b, _, _, wx, wy in wall:
            g = math.exp(-(((a[0] + b[0]) / 2 - x) / ((x1 - x0) * .035)) ** 2) * abs(b[0] - a[0])
            nx, ny = nx + g * wx, ny + g * wy
        d = math.hypot(nx, ny) or 1
        light = max(0, min(1, .5 - .62 * nx / d - .10 * ny / d))
        return mix("#3f93f5", "#e2fdff", min(1, light * 1.25) ** .8)

    stops = "".join(f'<stop offset="{i / 40:.3f}" stop-color="{tone(x0 + (x1 - x0) * i / 40)}"/>' for i in range(41))
    rim = [w[0] for w in wall] + [wall[-1][1]]
    foot = [w[2] for w in wall] + [wall[-1][3]]
    # The wall runs on beneath the top, so that nothing behind shows through
    # where the two meet.
    tx, ty = (sum(p[i] for p in top) / n for i in (0, 1))
    tuck = [rim[0]] + [(tx + (x - tx) * .86, ty + (y - ty) * .70) for x, y in rim[1:-1]] + [rim[-1]]
    face = path(tuck + foot[::-1])
    high = thick * scale * math.cos(math.radians(40))

    inner = path([cam(mx + (x - mx) * .90, my + (y - my) * .86, thick) for x, y in edge])
    wide = max(p[0] for p in points) - min(p[0] for p in points)
    sx, sy = cam(mx - wide * .20, my + .16, thick)
    y0, y1 = min(p[1] for p in under), max(p[1] for p in under)
    return "\n".join((
        f'<linearGradient id="{name}-under" gradientUnits="userSpaceOnUse" x1="0" y1="{max(p[1] for p in low) - (y1 - y0) * .35:.0f}" x2="0" y2="{y1:.0f}"><stop offset="0" stop-color="#7fe9ff" stop-opacity=".60"/><stop offset="1" stop-color="#58b8ff" stop-opacity="0"/></linearGradient>',
        haze(low, "#5fe0ff", .70, 38, 28),
        haze(under, f"url(#{name}-under)", 1, .060 * scale, 26),
        f'<linearGradient id="{name}-wall" gradientUnits="userSpaceOnUse" x1="{x0:.0f}" y1="0" x2="{x1:.0f}" y2="0">{stops}</linearGradient>',
        f'<clipPath id="{name}-face"><path d="{face}"/></clipPath>',
        f'<path d="{face}" fill="url(#{name}-wall)" stroke="url(#{name}-wall)" stroke-width="1"/>',
        f'<g clip-path="url(#{name}-face)">',
        soft_line(f"{name}-deep", line(foot), "#0a8dff", .62, high * 1.05, high * .24, 40),
        soft_line(f"{name}-foot", line(foot), "#c8f7ff", .34, high * .30, high * .13, 14),
        "</g>",
        f'<path d="{path(top)}" fill="url(#top)"/>',
        f'<clipPath id="{name}-top"><path d="{path(top)}"/></clipPath>',
        f'<g clip-path="url(#{name}-top)"><path d="{inner}" fill="url(#core)"/><ellipse cx="{sx:.0f}" cy="{sy:.0f}" rx="{wide * .40 * scale + 80:.0f}" ry="{wide * .17 * scale + 80:.0f}" fill="url(#sheen)"/></g>',
        f'<path d="{path(top)}" fill="none" stroke="#fff" stroke-width="1.6" opacity=".35" stroke-linejoin="round"/>',
    ))


def trail(p0, p1, p2, width):
    """The light behind the cursor: thin and faint where it left."""
    one, two = [], []
    for i in range(41):
        t = i / 40
        x, y = ((1 - t) ** 2 * p0[n] + 2 * t * (1 - t) * p1[n] + t * t * p2[n] for n in (0, 1))
        dx, dy = (2 * (1 - t) * (p1[n] - p0[n]) + 2 * t * (p2[n] - p1[n]) for n in (0, 1))
        d, w = math.hypot(dx, dy), width * t ** 1.3
        one.append((x - dy / d * w, y + dx / d * w))
        two.append((x + dy / d * w, y - dx / d * w))
    shape = one + two[::-1]
    return (f'<linearGradient id="trail" gradientUnits="userSpaceOnUse" x1="{p0[0]}" y1="{p0[1]}" x2="{p2[0]}" y2="{p2[1]}"><stop offset="0" stop-color="#bff4ff" stop-opacity="0"/><stop offset="1" stop-color="#e9fcff" stop-opacity=".85"/></linearGradient>\n'
            + haze(shape, "url(#trail)", .35, 12, 14) + f'\n<path d="{path(shape)}" fill="url(#trail)"/>')


def cursor(x, y, scale):
    """The cursor with its tip at (x, y): the same on both sides of its axis,
    and turned so that its left side stands upright."""
    w, h = 190 * math.sin(math.radians(21.5)), 190 * math.cos(math.radians(21.5)) - 14
    tail, end, notch = 15, h + 16.5, h - 33.5 + 6.3
    corners = [(0, 0), (w, h), (tail, notch), (tail * .92, end), (-tail * .92, end), (-tail, notch), (-w, h)]
    front = rounded(corners, [9, 9, 0, 9, 9, 0, 9], 12)
    turn = -23.16

    def turned(vx, vy):
        a = math.radians(-turn)
        return vx * math.cos(a) - vy * math.sin(a), vx * math.sin(a) + vy * math.cos(a)

    # The side: the front moved down and right, and what lies between the two.
    dx, dy = turned(2.16, 5.58)
    side = f'<path d="{path([(px + dx, py + dy) for px, py in front])}"/>'
    for a, b in zip(front, front[1:] + front[:1]):
        if math.dist(a, b) > .01:
            side += f'<path d="{path([a, b, (b[0] + dx, b[1] + dy), (a[0] + dx, a[1] + dy)])}"/>'
    d = path(front)
    # The right half's shade, let in softly along the axis.
    at = [12.5 * (2 * (i + .5) / 20 - 1) for i in range(20)]
    shade = "".join(f'<path d="M{px:.2f} -30H190V320H{px:.2f}Z" fill="url(#right)" fill-opacity="{a:.4f}"/>'
                    for px, a in zip(at, alphas([below(px / 5) for px in at[:-1]] + [1])))
    sx, sy = turned(9, 17)
    lx, ly = turned(3.2, 4.2)
    return "\n".join((
        f'<g transform="translate({x} {y}) rotate({turn}) scale({scale})">',
        haze(front, "#10135a", .38, 8, 18, f' transform="translate({sx:.1f} {sy:.1f})"'),
        f'<g opacity=".8" fill="#0a0f30" stroke="#0a0f30" stroke-width="3" stroke-linejoin="round"><path d="{d}"/>{side}</g>',
        f'<g fill="url(#edge)" stroke="url(#edge)" stroke-width=".7" stroke-linejoin="round">{side}</g>',
        f'<clipPath id="cursor"><path d="{d}"/></clipPath><path d="{d}" fill="url(#left)"/>',
        f'<g clip-path="url(#cursor)">{shade}',
        soft_line("cursor-dark", d, "#7d92ea", .30, 6, 1.7, 7, f' transform="translate({-lx:.1f} {-ly:.1f})"'),
        soft_line("cursor-light", d, "#fff", .30, 2.4, 1.7, 7, f' transform="translate({lx * .55:.1f} {ly * .55:.1f})"'),
        "</g></g>",
    ))


def draw():
    return "\n".join((
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {VIEW} {VIEW}" width="{VIEW}" height="{VIEW}" role="img">',
        "<title>Floe</title>",
        DEFS,
        f'<rect x="{INSET}" y="{INSET}" width="{TILE}" height="{TILE}" rx="{CORNER}" fill="url(#bg)"/>',
        floe("back", BACK, 146, 286, 560),
        floe("front", FRONT, 240, 628, 752),
        '<ellipse cx="640" cy="706" rx="150" ry="88" fill="url(#pool)"/>',
        trail((280, 490), (276, 250), (566, 233), 22),
        cursor(530, 180, 1.88),
        "</svg>\n",
    ))


def render(svg, size, chrome, tmp):
    """The icon at `size` pixels, drawn many times larger and scaled down. The
    tile's sides are put on whole pixels, or small sizes get a pale border."""
    unit = TILE / (size - 2 * round(size * INSET / VIEW))
    start = INSET - round(size * INSET / VIEW) * unit
    big = size * math.ceil(2048 / size)
    box = f'viewBox="{start} {start} {size * unit} {size * unit}" width="{big}" height="{big}"'
    page, shot = os.path.join(tmp, "icon.html"), os.path.join(tmp, "icon.png")
    with open(page, "w") as f:
        f.write('<!doctype html><body style="margin:0">'
                + svg.replace(f'viewBox="0 0 {VIEW} {VIEW}" width="{VIEW}" height="{VIEW}"', box))
    subprocess.run([chrome, "--headless", "--disable-gpu", "--hide-scrollbars", "--force-device-scale-factor=1",
                    "--default-background-color=00000000", f"--user-data-dir={tmp}/profile",
                    f"--window-size={big},{big}", f"--screenshot={shot}", f"file://{page}"],
                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    with Image.open(shot) as im:
        assert im.size == (big, big), im.size
        return im.convert("RGBA").resize((size, size), Image.BOX)


def main(folder):
    names = ("google-chrome", "chromium", "chromium-browser")
    chrome = os.environ.get("CHROME") or next(filter(None, map(shutil.which, names)), None)
    if not chrome:
        sys.exit("Chrome or Chromium is needed to make the PNGs; set CHROME to its path")
    svg = draw()
    with open(f"{folder}/floe.svg", "w") as f:
        f.write(svg)
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        made = {size: render(svg, size, chrome, tmp) for size in SIZES}
    for size, im in made.items():
        im.save(f"{folder}/floe-{size}.png", optimize=True)
    made[max(ICO)].save(f"{folder}/floe.ico", sizes=[(s, s) for s in ICO], append_images=[made[s] for s in ICO[:-1]])


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else ".")
