# Checks plan.py's event list: python3 test_plan.py (no output when it holds).
import plan

import sys

lang = sys.argv[1] if len(sys.argv) > 1 else "en"
p = plan.build("Copied on Windows", lang=lang)
m = p.marks
# scene 1 reaches Ubuntu, then the Mac; scene 2 comes after all of it, the
# second monitor before the trip, the split after the trip
assert m["txt"] < m["cross"] < m["cross2"] < m["one_end"] < m["split_start"], m
assert m["mon_add"] < m["mon_seen"] < m["trip"] < m["trip_end"] < m["split_on"] < m["split_end"] < m["sp_txt"] < m["end"], m
# every relative move keeps the cursor on the screens there are at that time
x, y = 0, 0
for t, kind, a, b in p.ev:
    if kind == 3:
        x, y = a, b
    elif kind == 0:
        x, y = x + a, y + b
        if t < m["mon_seen"]:
            lo, hi = 0, 3 * plan.W
        elif t < m["split_end"]:
            lo, hi = 0, 4 * plan.W
        else:
            lo, hi = -plan.W, 3 * plan.W
        assert lo <= x < hi and 0 <= y < plan.H, (t, x, y)
assert (x, y) == (p.x, p.y) and 0 <= x < plan.W, (x, y, p.x, p.y)
# the cursor is set on Windows only
sets = [(a, b) for t, kind, a, b in p.ev[1:] if kind == 3]
assert sets and all(0 <= a < plan.W for a, _ in sets), sets
# the first settings window is shown and parked once, the live one twice
assert [k for _, k, _, _ in p.ev if k >= 4] == [4, 5, 6, 7, 6, 7]
# the events are in time order
assert all(p.ev[i][0] <= p.ev[i + 1][0] for i in range(len(p.ev) - 1))
# Ubuntu's monitors in the plan: right of Windows at first, on each side of it once split
assert plan.mon(1, (10, 0)) == (plan.W + 10, 0) and plan.mon(2, (10, 0)) == (2 * plan.W + 10, 0)
assert plan.mon(1, (10, 0), True) == (10 - plan.W, 0) and plan.mon(2, (10, 0), True) == (plan.W + 10, 0)
