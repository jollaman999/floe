#!/usr/bin/env python3
"""Draws the latency chart from analyze.py's summary.json as a static SVG.

    chart.py SUMMARY_JSON OUT_SVG

Rows are the network and load conditions, columns the median and the 99th
percentile, one block per mouse rate; bars are the tools. The card has its
own light background so it reads on GitHub's light and dark themes alike.
"""
import json
import math
import os
import sys

TOOLS = [  # (key, label, color): fixed order, validated categorical slots 1-3
    ("floe", "Floe", "#257de0"),
    ("deskflow", "Deskflow", "#f47230"),
    ("lanmouse", "Lan Mouse*", "#00b894"),
]
CONDS = [
    ("clean", "Clean network"),
    ("lossy", "1% loss, 2 ms jitter"),
    ("busy", "Client CPU busy"),
]
STATS = [("median", "Median"), ("p99", "99th percentile")]
FONT = "-apple-system, 'Segoe UI', Helvetica, Arial, sans-serif"
TEXT, TEXT2, GRID, AXIS = "#191919", "#666666", "#ececec", "#bdbdbd"

BAR, GAP, GROUP_GAP = 11, 2, 16
LEFT, COL_W, COL_GAP, RIGHT = 170, 330, 50, 30
# Room after the longest bar for its value label.
LABEL_ROOM = 110


def nice_scale(v):
    """A top and a step for an axis from 0 to at least v, 4 or 5 steps."""
    if v <= 0:
        return 1.0, 0.25
    raw = v / 4
    e = 10 ** math.floor(math.log10(raw))
    for m in (1, 2, 2.5, 5, 10):
        if raw <= m * e:
            step = m * e
            break
    return math.ceil(v / step - 1e-9) * step, step


def ticks(top, step):
    n = int(round(top / step))
    return [round(i * step, 6) for i in range(n + 1)]


def fmt(v):
    return f"{v:g}"


def esc(s):
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def main():
    summary = json.load(open(sys.argv[1]))
    out = sys.argv[2]
    data = {(s["tool"], s["condition"], s["rate_hz"]): s for s in summary}
    versions = {}
    base = os.path.dirname(sys.argv[1])
    for key in ("floe", "deskflow", "lanmouse"):
        p = os.path.join(base, f"version-{key}.txt")
        if os.path.exists(p):
            v = open(p).read().split()[-1].strip()
            # dpkg says 1.27.0.0 for the 1.27.0 release.
            while v.count(".") > 2 and v.endswith(".0"):
                v = v[:-2]
            versions[key] = v
    runs = max(s["runs"] for s in summary)
    rates = sorted({s["rate_hz"] for s in summary}, reverse=True)
    tools = [t for t in TOOLS if any(k[0] == t[0] for k in data)]
    conds = [c for c in CONDS if any(k[1] == c[0] for k in data)]

    group_h = len(tools) * BAR + (len(tools) - 1) * GAP
    panel_h = len(conds) * group_h + (len(conds) - 1) * GROUP_GAP
    width = LEFT + 2 * COL_W + COL_GAP + RIGHT
    o = []
    y = 40
    o.append(f'<text x="24" y="{y}" font-size="20" font-weight="600" fill="{TEXT}">'
             "Cursor latency, mouse move to client cursor (lower is better)</text>")
    y += 22
    o.append(f'<text x="24" y="{y}" font-size="13" fill="{TEXT2}">'
             "Per-event time from injecting a motion on the server to the client cursor reaching it, "
             "in milliseconds</text>")
    y += 28
    lx = 24
    for key, label, color in tools:
        ver = versions.get(key, "")
        text = f"{label.rstrip('*')} {ver}".strip() + ("*" if label.endswith("*") else "")
        o.append(f'<rect x="{lx}" y="{y - 10}" width="12" height="12" rx="2" fill="{color}"/>')
        o.append(f'<text x="{lx + 18}" y="{y}" font-size="13" fill="{TEXT}">{esc(text)}</text>')
        lx += 18 + 8 * len(text) + 28
    y += 22

    for rate in rates:
        y += 18
        o.append(f'<text x="24" y="{y}" font-size="15" font-weight="600" fill="{TEXT}">'
                 f"{rate} Hz mouse</text>")
        y += 24
        top = y + 6
        for ci, (stat, stat_label) in enumerate(STATS):
            x0 = LEFT + ci * (COL_W + COL_GAP)
            span = COL_W - LABEL_ROOM
            vmax = max((data[(t[0], c[0], rate)][stat] or 0)
                       for t in tools for c in conds if (t[0], c[0], rate) in data)
            scale_top, step = nice_scale(vmax)
            o.append(f'<text x="{x0}" y="{y - 4}" font-size="13" font-weight="600" '
                     f'fill="{TEXT2}">{stat_label}</text>')
            for tv in ticks(scale_top, step):
                tx = x0 + tv / scale_top * span
                o.append(f'<line x1="{tx:.1f}" y1="{top}" x2="{tx:.1f}" y2="{top + panel_h}" '
                         f'stroke="{GRID}" stroke-width="1"/>')
                o.append(f'<text x="{tx:.1f}" y="{top + panel_h + 16}" font-size="11" '
                         f'text-anchor="middle" fill="{TEXT2}">{fmt(tv) if tv else "0"}</text>')
            o.append(f'<line x1="{x0}" y1="{top}" x2="{x0}" y2="{top + panel_h}" '
                     f'stroke="{AXIS}" stroke-width="1"/>')
            o.append(f'<text x="{x0 + span}" y="{top + panel_h + 31}" font-size="11" '
                     f'text-anchor="end" fill="{TEXT2}">milliseconds</text>')
            for gi, (cond, cond_label) in enumerate(conds):
                gy = top + gi * (group_h + GROUP_GAP)
                if ci == 0:
                    o.append(f'<text x="{LEFT - 12}" y="{gy + group_h / 2 + 4:.1f}" font-size="13" '
                             f'text-anchor="end" fill="{TEXT}">{esc(cond_label)}</text>')
                for ti, (key, label, color) in enumerate(tools):
                    s = data.get((key, cond, rate))
                    by = gy + ti * (BAR + GAP)
                    if not s or s[stat] is None:
                        o.append(f'<text x="{x0 + 4}" y="{by + BAR - 2}" font-size="11" '
                                 f'fill="{TEXT2}">not measured</text>')
                        continue
                    v = s[stat]
                    w = max(2.0, v / scale_top * span)
                    r = min(4, BAR / 2, w / 2)
                    # Rounded at the data end only, square on the axis.
                    o.append(f'<path d="M{x0} {by} h{w - r:.1f} a{r} {r} 0 0 1 {r} {r} '
                             f'v{BAR - 2 * r} a{r} {r} 0 0 1 {-r} {r} h{-(w - r):.1f} z" '
                             f'fill="{color}"><title>{esc(label.rstrip("*"))}, {esc(cond_label)}, '
                             f'{stat_label}: {v:.2f} ms</title></path>')
                    share = 100 * s["arrived"] / s["sent"]
                    digits = 1 if share < 99.9 else 2
                    note = f"  ({share:.{digits}f}% arrived)" if s["arrived"] < s["sent"] else ""
                    o.append(f'<text x="{x0 + w + 5:.1f}" y="{by + BAR - 1.5}" font-size="11" '
                             f'fill="{TEXT}">{v:.2f}{note}</text>')
        y = top + panel_h + 44

    host = []
    for name in ("cpu.txt", "kernel.txt"):
        p = os.path.join(base, name)
        if os.path.exists(p):
            host.append(open(p).read().strip())
    host = " on " + ", Linux ".join(host) if host else ""
    notes = [
        f"One host{host}: one Docker container per side on a bridge network, both sides 1920x1080.",
        f"Scripted 800 px strokes, 10 per run, {runs} runs per bar; the bars pool every event of those runs.",
        "Server input is XTEST on X11 (Floe, Deskflow); the client is X11 for every tool and a passive "
        "XInput 2 observer timestamps the cursor.",
        "* Lan Mouse cannot capture input on X11, so its server ran on a headless Sway (Wayland) "
        "with the same motions sent through a wlr virtual pointer.",
        "Loss and jitter are netem on both sides; busy is stress-ng on the client's CPUs. "
        "Lan Mouse sends relative moves, so a lost one leaves",
        "the cursor behind for the rest of the stroke, which counts as latency here. "
        "Method and script: scripts/bench/.",
    ]
    y += 2
    for n in notes:
        o.append(f'<text x="24" y="{y}" font-size="11.5" fill="{TEXT2}">{esc(n)}</text>')
        y += 17
    height = y + 10

    svg = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
        f'viewBox="0 0 {width} {height}" font-family="{FONT}" role="img" '
        f'aria-label="Cursor latency of Floe, Deskflow and Lan Mouse">',
        f'<rect x="0.5" y="0.5" width="{width - 1}" height="{height - 1}" rx="10" '
        f'fill="#ffffff" stroke="#d0d7de"/>',
        *o,
        "</svg>",
    ]
    with open(out, "w") as f:
        f.write("\n".join(svg) + "\n")


if __name__ == "__main__":
    main()
