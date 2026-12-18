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
}
