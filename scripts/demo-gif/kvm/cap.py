# Inside the Windows VM's container: records the guest screen with the QEMU
# monitor's screendump, 30 a second at most, into DIR as numbered PPM frames,
# and writes DIR/times.txt ("INDEX SECONDS" since the start) and DIR/t0.txt (the start, in unix time). Stops on
# SIGINT/SIGTERM or when DIR/stop exists.
# usage: cap.py DIR
import os, signal, socket, sys, time

d = sys.argv[1]
os.makedirs(d, exist_ok=True)
s = socket.socket(socket.AF_UNIX)
s.connect("/run/shm/monitor.sock")
s.settimeout(5)
buf = b""
try:
    buf = s.recv(4096)
except OSError:
    pass
run = [True]
signal.signal(signal.SIGINT, lambda *a: run.__setitem__(0, False))
signal.signal(signal.SIGTERM, lambda *a: run.__setitem__(0, False))
t0 = time.monotonic()
open(os.path.join(d, "t0.txt"), "w").write(f"{time.time():.3f}\n")
PERIOD = 1 / 30
times = open(os.path.join(d, "times.txt"), "w")
i = 0
while run[0] and not os.path.exists(os.path.join(d, "stop")):
    path = os.path.join(d, f"{i:05d}.ppm")
    t = time.monotonic() - t0
    s.sendall(f"screendump {path}\n".encode())
    got = b""
    while b"(qemu)" not in got.split(b"screendump")[-1]:
        got += s.recv(4096)
    times.write(f"{i} {t:.3f}\n")
    times.flush()
    i += 1
    time.sleep(max(0.0, PERIOD - (time.monotonic() - t0 - t)))
print(f"{i} frames in {time.monotonic() - t0:.1f}s")
