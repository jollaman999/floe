# Next to cap.py run with a FIFO (cap.py DIR fifo): reads the PPM frames the
# QEMU monitor writes into DIR/fifo, one per open, and encodes them as they
# come into DIR/take.mkv (25 a second, as cap.py takes them), so no frame is
# kept on the disk. Ends at an open of the FIFO that writes nothing once
# DIR/stop exists (stop: touch DIR/stop, then open DIR/fifo for writing and
# close it). Runs where ffmpeg is (the Ubuntu image), with DIR mounted.
# usage: pipeenc.py DIR [WIDTHxHEIGHT]   (the size to scale to, default: as it comes)
import os, subprocess, sys

d = sys.argv[1]
size = sys.argv[2] if len(sys.argv) > 2 else ""
fifo = os.path.join(d, "fifo")
if not os.path.exists(fifo):
    os.mkfifo(fifo)
    os.chmod(fifo, 0o666)
vf = ["-vf", f"scale={size.replace('x', ':')}:flags=lanczos"] if size else []
enc = subprocess.Popen(["nice", "-n", "5", "ffmpeg", "-loglevel", "error", "-y", "-threads", "6", "-f", "image2pipe",
                        "-c:v", "ppm", "-framerate", "25", "-i", "-", *vf, "-c:v", "libx264", "-preset", "veryfast",
                        "-crf", "10", "-pix_fmt", "yuv444p", os.path.join(d, "take.mkv")], stdin=subprocess.PIPE)
frames = 0
while True:
    with open(fifo, "rb") as f:                    # waits for the next writer
        got = f.read()
    if got:
        enc.stdin.write(got)
        frames += 1
    elif os.path.exists(os.path.join(d, "stop")):
        break
enc.stdin.close()
enc.wait()
print(f"{frames} frames encoded", flush=True)
