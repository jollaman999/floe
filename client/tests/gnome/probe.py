# A GTK 4 text editor window for the key test: whatever is typed into it is
# written to the file given as the first argument after every change.
import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gtk  # noqa: E402

OUT = sys.argv[1]


def on_activate(app):
    win = Gtk.ApplicationWindow(application=app, title="kvm-probe")
    win.set_default_size(500, 300)
    view = Gtk.TextView()
    buf = view.get_buffer()

    def changed(b):
        text = b.get_text(b.get_start_iter(), b.get_end_iter(), False)
        with open(OUT, "w") as f:
            f.write(text)

    buf.connect("changed", changed)
    win.set_child(view)
    win.present()
    view.grab_focus()


app = Gtk.Application(application_id="org.kvmtest.Editor")
app.connect("activate", on_activate)
app.run([sys.argv[0]])
