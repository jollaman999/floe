# Inside the Ubuntu container, for record_tabs.sh: accepts GNOME's permission
# dialog for the Floe client (scene_kvm.py does it on film) and waits until
# the client is connected.
import json, os, sys, time

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import desk
from layout import L

DIALOG = "xdg-desktop-portal-gnome"


def d(*args):
    out = desk.send([str(a) for a in args])
    if out.startswith(("fail", "unknown")):
        sys.exit(f"allow: desk {args}: {out}")
    return out


def until(what, test, timeout=40):
    end = time.time() + timeout
    while time.time() < end:
        if found := test():
            return found
        time.sleep(0.2)
    sys.exit(f"allow: {what}")


def dialog():
    return next((w for w in json.loads(d("windows")) if w["wmclass"] == DIALOG), None)


until("the permission dialog did not open", dialog)
time.sleep(1.5)
w = dialog()
for name in ("dlg_input", "dlg_share"):
    d("move", w["x"] + L[name][0], w["y"] + L[name][1], 0.3)
    time.sleep(0.3)
    d("click")
    time.sleep(0.8)
until("the permission dialog stayed open", lambda: dialog() is None)
until("the client did not connect", lambda: "connected to" in open("/tmp/client.err", errors="replace").read())
