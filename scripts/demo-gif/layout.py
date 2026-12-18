# Screen points the scene uses, for a 1280x720 screen. Points inside a
# window are offsets from its frame's top left corner (the frame includes
# the title bar). Recalibrate with "desk.py shot" when the screen size
# changes.
L = {
    # where the client's own pointer waits before the server's cursor enters
    "park": (1120, 200),
    # GNOME's Remote Desktop dialog: "Allow Remote Interaction", "Share"
    "dlg_input": (575, 157),
    "dlg_share": (616, 23),
    # where the editor's frame goes, and a point in its text
    "editor_at": (250, 70),
    "editor_text": (300, 150),
    # a point on the Writer page, where Files goes, and a point in its file list
    "writer_text": (350, 330),
    "files_at": (200, 80),
    "files_inside": (450, 300),
    # the settings window's close button in its title bar, as an offset from the window
    "settings_close": (681, 18),
}
