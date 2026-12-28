# Next to cap.py run with a FIFO (cap.py DIR fifo): reads the PPM frames the
# QEMU monitor writes into DIR/fifo, and encodes them as they come into
# DIR/take.mkv (25 a second, as cap.py takes them), so no frame is kept on the
# disk. The FIFO stays open from the first frame to the last: closed between
# two, it could close on a frame QEMU has begun to write, and QEMU then
# removes the FIFO and writes the frames after it into a regular file.
# Ends once DIR/stop exists and nothing more comes. Runs where ffmpeg is (the
# Ubuntu image), with DIR mounted.
# QEMU writes a frame from its main loop, so the VM stands still while the
# FIFO is full: hence the fastest encoding (lossless), and a larger pipe.
# usage: pipeenc.py DIR [WIDTHxHEIGHT]   (the size to scale to, default: as it comes)
import fcntl, os, re, select, subprocess, sys

d = sys.argv[1]
size = sys.argv[2] if len(sys.argv) > 2 else ""
fifo = os.path.join(d, "fifo")
if not os.path.exists(fifo):
    os.mkfifo(fifo)
    os.chmod(fifo, 0o666)
vf = ["-vf", f"scale={size.replace('x', ':')}:flags=lanczos"] if size else []
enc = subprocess.Popen(["ffmpeg", "-loglevel", "error", "-y", "-threads", "6", "-f", "image2pipe",
                        "-c:v", "ppm", "-framerate", "25", "-i", "-", *vf, "-c:v", "libx264rgb",
                        "-preset", "ultrafast", "-qp", "0", os.path.join(d, "take.mkv")], stdin=subprocess.PIPE)
HEAD = re.compile(rb"P6\s+(\d+)\s+(\d+)\s+255\s")
fd = os.open(fifo, os.O_RDWR)                      # a writer of its own too: no end of file between frames
fcntl.fcntl(fd, fcntl.F_SETPIPE_SZ, 1 << 20)
frames = 0
buf = bytearray()
while True:
    if not select.select([fd], [], [], 1)[0]:
        if os.path.exists(os.path.join(d, "stop")):
            break
        continue
    buf += os.read(fd, 1 << 20)
    while m := HEAD.match(buf):
        end = m.end() + int(m[1]) * int(m[2]) * 3
        if len(buf) < end:
            break
        enc.stdin.write(buf[:end])
        del buf[:end]
        frames += 1
    if not m and len(buf) > 64:
        sys.exit(f"pipeenc: no frame starts after frame {frames}: {bytes(buf[:32])!r}")
if buf:
    print(f"{len(buf)} bytes of an unfinished frame left out", flush=True)
enc.stdin.close()
enc.wait()
print(f"{frames} frames encoded", flush=True)
