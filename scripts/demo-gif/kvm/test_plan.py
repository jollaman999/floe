# Checks plan.py's event list: python3 test_plan.py (no output when it holds).
import plan

p = plan.build("Typed on Windows", "Hello Floe")
m = p.marks
# the cursor reaches the first Ubuntu screen, then the second, within the chain scene
assert m["chain_start"] < m["cross"] < m["cross2"] < m["chain_end"], m
# every relative move keeps the cursor on the three screens, and the plan's
# cursor ends on Windows where the moves add up to
x, y = 0, 0
for t, kind, a, b in p.ev:
    if kind == 3:
        x, y = a, b
    elif kind == 0:
        x, y = x + a, y + b
        assert 0 <= x < plan.SCREENS * plan.W and 0 <= y < 800, (t, x, y)
assert (x, y) == (p.x, p.y) and x < plan.W, (x, y, p.x, p.y)
# the cursor is set back on Windows once after each of the four returns, never on a client
sets = [(a, b) for t, kind, a, b in p.ev[1:] if kind == 3]
assert len(sets) == 4 and all(a < plan.W for a, _ in sets), sets
# the events are in time order
assert all(p.ev[i][0] <= p.ev[i + 1][0] for i in range(len(p.ev) - 1))
