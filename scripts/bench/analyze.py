#!/usr/bin/env python3
"""Matches injected motion events to client cursor positions.

    analyze.py RESULTS_DIR

RESULTS_DIR holds one folder per run, named TOOL__COND__RATE__N, each with
inject.txt (written by inject-x11 / inject-wl) and observe.txt (written by
observe-x11). Writes RESULTS_DIR/summary.json and prints a table.

Matching: a stroke starts where the client cursor rests just before its first
event. Event j of the stroke should bring the cursor to start + dir * j * dx.
Its latency is the time from its injection to the first observed cursor
position at or past that point (in the stroke's direction). A tool that
coalesces several moves into one is then measured by when the coalesced move
lands. An event whose position is never reached before the next stroke
starts (one second after the last stroke) did not arrive.

A stroke's start is moved along when the cursor is ever further along than
the moves injected so far allow: then the tool meant the cursor to rest
further along but the last update before the pause was lost (with absolute
positions over a lossy link). Such strokes are counted in rebased_strokes.
"""
import json
import os
import sys


def read_inject(path):
    meta, events = {}, []
    with open(path) as f:
        for line in f:
            if line.startswith("#"):
                for kv in line[1:].split():
                    k, v = kv.split("=")
                    meta[k] = int(v)
                continue
            seq, stroke, j, d, dx, t = map(int, line.split())
            events.append((stroke, j, d, dx, t))
    return meta, events


def read_observe(path):
    obs = []
    with open(path) as f:
        for line in f:
            parts = line.split()
            if len(parts) == 3:
                obs.append((int(parts[0]), int(parts[1])))
    return obs


def match_run(inject_path, observe_path):
    meta, events = read_inject(inject_path)
    obs = read_observe(observe_path)
    strokes = {}
    for e in events:
        strokes.setdefault(e[0], []).append(e)
    order = sorted(strokes)
    lat = []
    reach = []  # per stroke: observed displacement / expected displacement
    early = 0
    rebased = 0
    k = 0
    for i, s in enumerate(order):
        evs = strokes[s]
        t_first = evs[0][4]
        t_end = strokes[order[i + 1]][0][4] if i + 1 < len(order) else evs[-1][4] + 1_000_000_000
        # Where the cursor rests before the stroke.
        while k + 1 < len(obs) and obs[k + 1][0] < t_first:
            k += 1
        if not obs or obs[k][0] >= t_first:
            return None
        x0 = obs[k][1]
        window = [o for o in obs[k + 1:] if o[0] < t_end]
        d = evs[0][2]
        # The cursor cannot be further along than the moves injected so far.
        # If it is, the rest position was short of where the tool meant it
        # to be (a tool that sends absolute positions lost the last one
        # before the pause), and the stroke really starts further along.
        ahead, n = 0, 0
        for (t, x) in window:
            while n < len(evs) and evs[n][4] <= t:
                n += 1
            ahead = max(ahead, d * (x - x0) - n * evs[0][3])
        if ahead > 0:
            x0 += d * ahead
            rebased += 1
        p = 0
        for (_, j, _, dx, t) in evs:
            target = x0 + d * j * dx
            while p < len(window) and d * (window[p][1] - target) < 0:
                p += 1
            if p == len(window):
                break
            if window[p][0] < t:
                early += 1
            lat.append((window[p][0] - t) / 1e6)
        last = window[-1][1] if window else x0
        reach.append(d * (last - x0) / (len(evs) * evs[0][3]))
    return {
        "sent": len(events),
        "arrived": len(lat),
        "early": early,
        "rebased_strokes": rebased,
        "observed_positions": len(obs),
        "reach": reach,
        "lat_ms": lat,
        "meta": meta,
    }


def pct(sorted_vals, q):
    if not sorted_vals:
        return None
    i = min(len(sorted_vals) - 1, max(0, int(round(q / 100 * (len(sorted_vals) - 1)))))
    return sorted_vals[i]


def stats(vals):
    v = sorted(vals)
    return {
        "median": pct(v, 50),
        "p95": pct(v, 95),
        "p99": pct(v, 99),
        "max": v[-1] if v else None,
    }


def main():
    root = sys.argv[1]
    groups = {}
    for name in sorted(os.listdir(root)):
        run_dir = os.path.join(root, name)
        inj, obs = os.path.join(run_dir, "inject.txt"), os.path.join(run_dir, "observe.txt")
        if not (os.path.isfile(inj) and os.path.isfile(obs)):
            continue
        tool, cond, rate, n = name.split("__")
        r = match_run(inj, obs)
        if r is None:
            print(f"{name}: no cursor position before the first stroke, skipped", file=sys.stderr)
            continue
        g = groups.setdefault((tool, cond, int(rate)), {"runs": [], "lat": [], "sent": 0, "arrived": 0})
        run_stats = stats(r["lat_ms"])
        loads = []
        for side in ("before", "after"):
            lp = os.path.join(run_dir, f"load-{side}.txt")
            if os.path.isfile(lp):
                loads.append(float(open(lp).read().split()[0]))
        g["runs"].append({
            "run": int(n), "host_load_1min": loads, "sent": r["sent"], "arrived": r["arrived"], "early": r["early"],
            "rebased_strokes": r["rebased_strokes"],
            "observed_positions": r["observed_positions"],
            "reach_min": min(r["reach"]) if r["reach"] else None,
            **run_stats,
        })
        g["lat"].extend(r["lat_ms"])
        g["sent"] += r["sent"]
        g["arrived"] += r["arrived"]
    summary = []
    for (tool, cond, rate), g in sorted(groups.items()):
        summary.append({
            "tool": tool, "condition": cond, "rate_hz": rate,
            "runs": len(g["runs"]), "sent": g["sent"], "arrived": g["arrived"],
            **stats(g["lat"]),
            "per_run": g["runs"],
        })
    with open(os.path.join(root, "summary.json"), "w") as f:
        json.dump(summary, f, indent=1)
    hdr = f"{'tool':<10} {'condition':<8} {'Hz':>5} {'runs':>4} {'arrived/sent':>14} {'median':>7} {'p95':>7} {'p99':>7} {'max':>7}  (ms)"
    print(hdr)
    for s in summary:
        f = lambda v: f"{v:7.2f}" if v is not None else "      -"
        print(f"{s['tool']:<10} {s['condition']:<8} {s['rate_hz']:>5} {s['runs']:>4} "
              f"{s['arrived']:>6}/{s['sent']:<7} {f(s['median'])} {f(s['p95'])} {f(s['p99'])} {f(s['max'])}")


if __name__ == "__main__":
    main()
