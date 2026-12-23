# Carries a Floe client's connection to a server it cannot reach directly,
# through an ssh tunnel that only the server's side can open (ssh -R): the
# macOS VM's PC cannot connect to the PC with the Windows VM, but that PC can
# ssh to it. TCP goes through the tunnel as it is; the UDP datagrams (the
# cursor, the keepalives) go through it framed on one TCP connection.
#
#   relay.py far ADDR PORT TCP_TO UDP_TO
#       on the client's PC: takes the client's TCP connections on ADDR:PORT
#       and passes each to TCP_TO (the tunnel's end for the server's port),
#       and the client's datagrams to ADDR:PORT over one connection to UDP_TO
#       (the tunnel's end for the near relay); the server's datagrams go back
#       to where the client's last one came from.
#   relay.py near LISTEN SERVER
#       on the server's PC: takes the framed datagrams on LISTEN and sends
#       them to SERVER (HOST:PORT) from one UDP socket, and frames back what
#       comes to that socket.
# Addresses are HOST:PORT. Datagrams are framed as a 2-byte length and the bytes.
import socket, struct, sys, threading, time


def addr(s):
    h, p = s.rsplit(":", 1)
    return h, int(p)


def nodelay(s):
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)


def pipe(a, b):
    try:
        while True:
            d = a.recv(65536)
            if not d:
                break
            b.sendall(d)
    except OSError:
        pass
    for s in (a, b):
        try:
            s.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass


def read_exact(s, n):
    buf = b""
    while len(buf) < n:
        d = s.recv(n - len(buf))
        if not d:
            raise EOFError
        buf += d
    return buf


def frames(s, out):
    """Calls out(datagram) for each framed datagram read from s."""
    while True:
        (n,) = struct.unpack("!H", read_exact(s, 2))
        out(read_exact(s, n))


def frame(s, lock, d):
    with lock:
        s.sendall(struct.pack("!H", len(d)) + d)


def far(host, port, tcp_to, udp_to):
    lst = socket.socket()
    lst.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    lst.bind((host, port))
    lst.listen(8)
    udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    udp.bind((host, port))
    peer = [None]

    def tcp_loop():
        while True:
            c, _ = lst.accept()
            try:
                u = socket.create_connection(tcp_to)
            except OSError as e:
                print(f"relay far: {tcp_to}: {e}", flush=True)
                c.close()
                continue
            nodelay(c)
            nodelay(u)
            threading.Thread(target=pipe, args=(c, u), daemon=True).start()
            threading.Thread(target=pipe, args=(u, c), daemon=True).start()

    def udp_loop():
        while True:
            try:
                t = socket.create_connection(udp_to)
            except OSError as e:
                print(f"relay far: {udp_to}: {e}", flush=True)
                time.sleep(1)
                continue
            nodelay(t)
            lock = threading.Lock()
            back = threading.Thread(target=lambda: frames(t, lambda d: peer[0] and udp.sendto(d, peer[0])),
                                    daemon=True)
            back.start()
            try:
                while True:
                    d, peer[0] = udp.recvfrom(65536)
                    frame(t, lock, d)
            except OSError:
                t.close()

    threading.Thread(target=tcp_loop, daemon=True).start()
    print(f"relay far on {host}:{port}", flush=True)
    udp_loop()


def near(listen, server):
    lst = socket.socket()
    lst.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    lst.bind(listen)
    lst.listen(2)
    print(f"relay near on {listen[0]}:{listen[1]}", flush=True)
    while True:
        t, _ = lst.accept()
        nodelay(t)
        udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        udp.connect(server)
        lock = threading.Lock()

        def back(t=t, udp=udp, lock=lock):
            while True:
                try:
                    frame(t, lock, udp.recv(65536))
                except ConnectionRefusedError:      # the server not up yet
                    continue
                except OSError:
                    return

        threading.Thread(target=back, daemon=True).start()
        try:
            frames(t, lambda d: udp.send(d))
        except (EOFError, OSError):
            pass
        t.close()
        udp.close()


if __name__ == "__main__":
    if sys.argv[1] == "far":
        h, p = sys.argv[2], int(sys.argv[3])
        far(h, p, addr(sys.argv[4]), addr(sys.argv[5]))
    elif sys.argv[1] == "near":
        near(addr(sys.argv[2]), addr(sys.argv[3]))
    else:
        sys.exit("usage: relay.py far ADDR PORT TCP_TO UDP_TO | relay.py near LISTEN SERVER")
