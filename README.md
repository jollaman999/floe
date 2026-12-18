# Floe

A low-latency KVM built for high polling rate mice.

Floe shares one mouse and keyboard between computers over the network: the
machine with the mouse runs the server (Windows first) and the other machine runs
the client (Linux GNOME Wayland first), with the cursor crossing over at a screen
edge, plus clipboard text, images and files. It is a new program with its own
protocol and is not compatible with Synergy. Status: work in progress.
