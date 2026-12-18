#!/usr/bin/env python3
"""Reads the registered tray item the way a panel does and checks it:
usage: probe.py EXPECTED_LINE..."""
import sys
import time

import dbus

bus = dbus.SessionBus()
watcher = bus.get_object("org.kde.StatusNotifierWatcher", "/StatusNotifierWatcher")
props = dbus.Interface(watcher, dbus.PROPERTIES_IFACE)
items = []
for _ in range(50):
    items = list(props.Get("org.kde.StatusNotifierWatcher", "RegisteredStatusNotifierItems"))
    if items:
        break
    time.sleep(0.2)
print("RegisteredStatusNotifierItems:", [str(i) for i in items])
if not items:
    sys.exit("no item registered")
name, path = items[0].split("/", 1)
item = dbus.Interface(bus.get_object(name, "/" + path), dbus.PROPERTIES_IFACE)
get = lambda p: item.Get("org.kde.StatusNotifierItem", p)
print("Id:", get("Id"), "Title:", get("Title"), "Status:", get("Status"))
sizes = [(int(w), int(h), len(d)) for w, h, d in get("IconPixmap")]
print("IconPixmap:", sizes)
tip = get("ToolTip")
print("ToolTip:", str(tip[2]), "|", str(tip[3]))

menu = bus.get_object(name, get("Menu"))
dbusmenu = dbus.Interface(menu, "com.canonical.dbusmenu")
_, layout = dbusmenu.GetLayout(0, -1, [])
entries = []
for child in layout[2]:
    cid, cprops, _ = child
    entries.append((int(cid), str(cprops.get("label", "")), cprops.get("type", ""),
                    bool(cprops.get("enabled", True))))
for e in entries:
    print("menu:", e)

failed = []
labels = [e[1] for e in entries]
for want in sys.argv[1:]:
    if not any(want in l for l in labels):
        failed.append(f"no menu line with {want!r}")
if sorted(s[0] for s in sizes) != [16, 24, 32, 48, 64] or any(d != w * h * 4 for w, h, d in sizes):
    failed.append(f"icon sizes {sizes}")
quit_ids = [e[0] for e in entries if e[1] == "Quit" and e[3]]
if not quit_ids:
    failed.append("no Quit item")
else:
    dbusmenu.Event(quit_ids[0], "clicked", dbus.String("", variant_level=1), dbus.UInt32(0))
    print("clicked Quit")
if failed:
    sys.exit("FAILED: " + "; ".join(failed))
print("probe ok")
