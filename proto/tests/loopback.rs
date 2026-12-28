use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::thread;
use std::time::Duration;

use proto::{
    Channel, Conn, KEEPALIVE_FRACTIONS, MOTION_PACKET_LEN, Motion, MotionDrop, MotionFilter, Msg,
    PROTOCOL_VERSION, ProtoError,
};

fn connect(
    client_secret: &'static str,
    server_secret: &'static str,
) -> (Result<Conn, ProtoError>, Result<Conn, ProtoError>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        Conn::server(s, server_secret, &proto::Identity::generate().unwrap())
    });
    let client = Conn::client(TcpStream::connect(addr).unwrap(), client_secret, None);
    (client, server.join().unwrap())
}

#[test]
fn handshake_then_hello_welcome_enter_key() {
    let (client, server) = connect("correct horse", "correct horse");
    let (mut client, mut server) = (client.unwrap(), server.unwrap());

    let hello = Msg::Hello {
        version: PROTOCOL_VERSION,
        screen_w: 2560,
        screen_h: 1440,
        name: "laptop".into(),
        scale_pct: 100,
        monitors: vec![proto::Monitor {
            x: 0,
            y: 0,
            w: 2560,
            h: 1440,
        }],
        app: proto::APP_VERSION.into(),
        helper: false,
    };
    client.send(&hello).unwrap();
    assert_eq!(server.recv().unwrap(), hello);

    let welcome = Msg::Welcome {
        version: PROTOCOL_VERSION,
        session_id: 42,
        app: proto::APP_VERSION.into(),
    };
    server.send(&welcome).unwrap();
    assert_eq!(client.recv().unwrap(), welcome);

    let script = [
        Msg::Enter { x: 0, y: 700 },
        Msg::Key {
            code: 30,
            down: true,
        },
        Msg::Key {
            code: 30,
            down: false,
        },
        Msg::Leave,
    ];
    for m in &script {
        server.send(m).unwrap();
    }
    for m in &script {
        assert_eq!(&client.recv().unwrap(), m);
    }

    client.send(&Msg::Ping { t_us: 77 }).unwrap();
    assert_eq!(server.recv().unwrap(), Msg::Ping { t_us: 77 });

    let (mut reader, writer) = client.split();
    server.send(&Msg::Bye).unwrap();
    assert_eq!(reader.recv().unwrap(), Msg::Bye);
    writer.shutdown().unwrap();
    assert!(matches!(server.recv(), Err(ProtoError::Io(_))));
}

#[test]
fn different_secrets_fail_on_both_sides() {
    let (client, server) = connect("secret-a", "secret-b");
    assert!(matches!(client, Err(ProtoError::SecretMismatch)));
    assert!(matches!(server, Err(ProtoError::SecretMismatch)));
}

#[test]
fn empty_secret_is_refused() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    assert!(matches!(
        Conn::client(stream, "", None),
        Err(ProtoError::EmptySecret)
    ));
}

#[test]
fn non_protocol_peer_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        Conn::server(
            listener.accept().unwrap().0,
            "x",
            &proto::Identity::generate().unwrap(),
        )
        .err()
    });
    let mut raw = TcpStream::connect(addr).unwrap();
    raw.write_all(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n12345678901")
        .unwrap();
    assert!(matches!(server.join().unwrap(), Some(ProtoError::BadMagic)));
}

#[test]
fn version_mismatch_is_reported_to_both_sides() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        Conn::server(
            listener.accept().unwrap().0,
            "x",
            &proto::Identity::generate().unwrap(),
        )
        .err()
    });
    let mut raw = TcpStream::connect(addr).unwrap();
    let mut hello = b"FLOE".to_vec();
    hello.extend_from_slice(&(PROTOCOL_VERSION + 1).to_be_bytes());
    hello.extend_from_slice(&[0; 32]);
    raw.write_all(&hello).unwrap();
    let mut reply = [0u8; 38];
    raw.read_exact(&mut reply).unwrap();
    assert_eq!(&reply[..4], b"FLOE");
    assert_eq!(u16::from_be_bytes([reply[4], reply[5]]), PROTOCOL_VERSION);
    assert!(matches!(
        server.join().unwrap(),
        Some(ProtoError::VersionMismatch { theirs, .. }) if theirs == PROTOCOL_VERSION + 1
    ));
}

#[test]
fn an_older_server_is_reported_as_a_version_mismatch() {
    // What a version 4 server does: read the 38-byte hello, answer with its
    // own and close.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let old = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut hello = [0u8; 38];
        s.read_exact(&mut hello).unwrap();
        let mut reply = b"FLOE".to_vec();
        reply.extend_from_slice(&(PROTOCOL_VERSION - 1).to_be_bytes());
        reply.extend_from_slice(&[0; 32]);
        s.write_all(&reply).unwrap();
    });
    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    assert!(matches!(
        Conn::client(stream, "x", None),
        Err(ProtoError::VersionMismatch { theirs, .. }) if theirs == PROTOCOL_VERSION - 1
    ));
    old.join().unwrap();
}

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn pos(index: u64) -> (i32, i32) {
    ((index % 2560) as i32, (index / 2560) as i32)
}

enum Kind {
    Good,
    Tampered,
}

#[test]
fn ten_thousand_motions_with_reorder_duplicates_and_tampering() {
    const N: u64 = 10_000;
    let (client, server) = connect("pw", "pw");
    let (client, server) = (client.unwrap(), server.unwrap());
    let tx_key = server.udp_tx_key();

    let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
    let mut order: Vec<u64> = (0..N).collect();
    for i in 0..order.len() {
        let span = (rng.next() % 8) as usize;
        let j = (i + span).min(order.len() - 1);
        order.swap(i, j);
    }
    let mut wire: Vec<([u8; MOTION_PACKET_LEN], Kind)> = Vec::new();
    for &index in &order {
        let (x, y) = pos(index);
        let packet = tx_key.seal(index, index as u32, x, y);
        match rng.next() % 10 {
            0 => {
                wire.push((packet, Kind::Good));
                wire.push((packet, Kind::Good));
            }
            1 => {
                let mut bad = packet;
                let at = rng.next() as usize % MOTION_PACKET_LEN;
                bad[at] ^= 1 << (rng.next() % 8);
                wire.push((bad, Kind::Tampered));
                wire.push((packet, Kind::Good));
            }
            2 => {
                let mut bad = tx_key.seal(index + N, 0, -1, -1);
                bad[0..4].copy_from_slice(&(index as u32).to_be_bytes());
                wire.push((bad, Kind::Tampered));
                wire.push((packet, Kind::Good));
            }
            _ => wire.push((packet, Kind::Good)),
        }
    }
    let last = tx_key.seal(N, N as u32, pos(N).0, pos(N).1);
    for _ in 0..8 {
        wire.push((last, Kind::Good));
    }
    let tampered = wire
        .iter()
        .filter(|(_, k)| matches!(k, Kind::Tampered))
        .count() as u64;
    assert!(tampered > 1000);

    let mut expected = MotionFilter::new(server.udp_tx_key());
    let mut expected_accepted = Vec::new();
    let mut expected_bad = 0u64;
    for (p, kind) in &wire {
        match (expected.open(p), kind) {
            (Ok(m), Kind::Good) => expected_accepted.push(m),
            (Ok(m), Kind::Tampered) => panic!("tampered packet accepted: {m:?}"),
            (Err(MotionDrop::BadTag), Kind::Tampered) => expected_bad += 1,
            (Err(MotionDrop::BadTag | MotionDrop::Malformed), Kind::Good) => {
                panic!("good packet rejected as bad")
            }
            (Err(_), _) => {}
        }
    }
    assert!(
        expected_bad > 500,
        "auth path exercised {expected_bad} times"
    );
    assert_eq!(expected.highest(), Some(N));

    let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let rx_addr = rx_sock.local_addr().unwrap();
    let mut receiver = client.motion_receiver(rx_sock);
    receiver
        .socket()
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let total = wire.len() as u64;
    let recv_thread = thread::spawn(move || {
        let mut got: Vec<Motion> = Vec::new();
        let mut came: Vec<Vec<u8>> = Vec::new();
        let mut buf = [0u8; MOTION_PACKET_LEN + 1];
        while let Ok(n) = receiver.socket().recv(&mut buf) {
            came.push(buf[..n].to_vec());
            got.extend(receiver.accept(&buf[..n]));
            if got.len() as u64 + receiver.dropped_stale() + receiver.dropped_bad() == total {
                break;
            }
        }
        (got, came, receiver.dropped_stale(), receiver.dropped_bad())
    });

    let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    for (i, (p, _)) in wire.iter().enumerate() {
        tx_sock.send_to(p, rx_addr).unwrap();
        if i % 128 == 127 || i + 8 >= wire.len() {
            thread::sleep(Duration::from_millis(1));
        }
    }
    let (got, came, stale, bad) = recv_thread.join().unwrap();

    let lost = total - (got.len() as u64 + stale + bad);
    // Some systems (WSL 2) now and then turn two around even on loopback.
    let as_sent = came.iter().zip(&wire).all(|(c, (p, _))| c[..] == p[..]);
    if lost == 0 && as_sent {
        assert_eq!(bad, expected_bad);
        assert_eq!(got, expected_accepted);
    } else {
        eprintln!("loopback dropped {lost} of {total} datagrams, in order: {as_sent}");
        assert!(bad <= tampered);
    }
    assert!(bad > 0);
    for pair in got.windows(2) {
        assert!(pair[1].seq > pair[0].seq, "accepted out of order: {pair:?}");
    }
    for m in &got {
        assert_eq!((m.x, m.y), pos(u64::from(m.seq)));
        assert_eq!(m.t_us, m.seq);
    }
    let newest = got.last().unwrap();
    assert_eq!(newest.seq as u64, N);
    assert_eq!((newest.x, newest.y), pos(N));
}

#[test]
fn motion_sender_to_receiver() {
    let (client, server) = connect("pw", "pw");
    let (client, server) = (client.unwrap(), server.unwrap());
    let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let rx_addr = rx_sock.local_addr().unwrap();
    let mut receiver = client.motion_receiver(rx_sock);
    receiver
        .socket()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut sender = server.motion_sender(UdpSocket::bind("127.0.0.1:0").unwrap(), rx_addr);
    for i in 0..5 {
        assert_eq!(sender.send(i * 10, i * 20).unwrap(), i as u32);
        let (m, from) = receiver.recv().unwrap();
        assert_eq!((m.seq, m.x, m.y), (i as u32, i * 10, i * 20));
        assert_eq!(from, sender.socket().local_addr().unwrap());
    }

    let mut wrong_dir = client.motion_sender(UdpSocket::bind("127.0.0.1:0").unwrap(), rx_addr);
    for _ in 0..10 {
        wrong_dir.send(1, 1).unwrap();
    }
    // All of them before the next good one, which could overtake some.
    let mut buf = [0u8; MOTION_PACKET_LEN + 1];
    for _ in 0..10 {
        let n = receiver.socket().recv(&mut buf).unwrap();
        assert!(receiver.accept(&buf[..n]).is_none());
    }
    sender.send(99, 99).unwrap();
    let (m, _) = receiver.recv().unwrap();
    assert_eq!((m.x, m.y), (99, 99));
    assert_eq!(receiver.dropped_stale(), 5);
    assert_eq!(receiver.dropped_bad(), 5);
}

/// What a server or client of 0.2.2 or older does with a motion datagram:
/// reads it into `MOTION_PACKET_LEN + 1` bytes and opens what came. A longer
/// datagram is cut short there, or on Windows not read at all
/// (WSAEMSGSIZE); either way it is not taken.
fn open_as_0_2_2(sock: &UdpSocket, filter: &mut MotionFilter) -> Result<Motion, MotionDrop> {
    const WSAEMSGSIZE: i32 = 10040;
    let mut buf = [0u8; MOTION_PACKET_LEN + 1];
    let (n, _) = match sock.recv_from(&mut buf) {
        Ok(got) => got,
        Err(e) if cfg!(windows) && e.raw_os_error() == Some(WSAEMSGSIZE) => {
            return Err(MotionDrop::Malformed);
        }
        Err(e) => panic!("receiving a motion datagram: {e}"),
    };
    if n != MOTION_PACKET_LEN {
        return Err(MotionDrop::Malformed);
    }
    filter.open(&buf[..n])
}

fn udp() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    s
}

#[test]
fn old_and_new_ends_of_the_motion_channel_get_along() {
    let (client, server) = connect("pw", "pw");
    let (client, server) = (client.unwrap(), server.unwrap());
    let (server_sock, old_client, new_client) = (udp(), udp(), udp());
    let server_addr = server_sock.local_addr().unwrap();

    // A new client asks for fractions in its keepalive; a server of 0.2.2
    // only needs it to open, to learn where the client is.
    let mut keepalive = client.motion_sender(new_client.try_clone().unwrap(), server_addr);
    keepalive.send(KEEPALIVE_FRACTIONS, 0).unwrap();
    let mut punched = MotionFilter::new(server.udp_rx_key());
    let m = open_as_0_2_2(&server_sock, &mut punched).unwrap();
    assert_eq!((m.x, m.y), (KEEPALIVE_FRACTIONS, 0));

    // That server sends whole positions, which the new client takes.
    let new_at = new_client.local_addr().unwrap();
    let mut to_new = server.motion_sender(server_sock.try_clone().unwrap(), new_at);
    let mut receiver = client.motion_receiver(new_client);
    to_new.send(5, 6).unwrap();
    let (m, _) = receiver.recv().unwrap();
    assert_eq!((m.x, m.y, m.frac), (5, 6, (0, 0)));

    // New to new: the fractions come through.
    to_new.send_fine(7, 8, (1, 255)).unwrap();
    let (m, _) = receiver.recv().unwrap();
    assert_eq!((m.x, m.y, m.frac), (7, 8, (1, 255)));

    // A client of 0.2.2 cannot read a fine datagram, so a new server sends
    // it only whole ones; those it reads.
    let old_at = old_client.local_addr().unwrap();
    let mut to_old = server.motion_sender(server_sock, old_at);
    let mut old = MotionFilter::new(client.udp_rx_key());
    to_old.send_fine(9, 10, (1, 1)).unwrap();
    assert_eq!(
        open_as_0_2_2(&old_client, &mut old),
        Err(MotionDrop::Malformed)
    );
    to_old.send(11, 12).unwrap();
    let m = open_as_0_2_2(&old_client, &mut old).unwrap();
    assert_eq!((m.x, m.y, m.frac), (11, 12, (0, 0)));
}

fn connect_channel(
    client_channel: Channel,
    server_channel: Channel,
) -> (
    Result<Conn, ProtoError>,
    Result<Conn, ProtoError>,
    Option<Channel>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        let seen = Channel::peek(&s, Duration::from_secs(5)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (
            Conn::server_for(
                s,
                "pw",
                &proto::Identity::generate().unwrap(),
                server_channel,
            ),
            seen,
        )
    });
    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let client = Conn::client_for(stream, "pw", None, client_channel);
    let (server, seen) = server.join().unwrap();
    (client, server, seen)
}

#[test]
fn a_file_channel_is_told_apart_and_carries_messages() {
    let (client, server, seen) = connect_channel(Channel::Files, Channel::Files);
    assert_eq!(seen, Some(Channel::Files));
    let (mut client, mut server) = (client.unwrap(), server.unwrap());
    let offer = Msg::FileOffer {
        transfer_id: 3,
        drag: false,
        seq: 1,
        files: vec![("dir/".into(), 0), ("dir/a.txt".into(), 5)],
    };
    client.send(&offer).unwrap();
    assert_eq!(server.recv().unwrap(), offer);
    server.send(&Msg::Bye).unwrap();
    assert_eq!(client.recv().unwrap(), Msg::Bye);

    let (_, _, seen) = connect_channel(Channel::Control, Channel::Control);
    assert_eq!(seen, Some(Channel::Control));
}

#[test]
fn a_channel_of_the_wrong_kind_is_refused() {
    let (client, server, _) = connect_channel(Channel::Files, Channel::Control);
    assert!(matches!(server, Err(ProtoError::BadMagic)));
    assert!(client.is_err());
    let (client, server, _) = connect_channel(Channel::Control, Channel::Files);
    assert!(matches!(server, Err(ProtoError::BadMagic)));
    assert!(client.is_err());
}

#[test]
fn peek_waits_for_four_bytes_and_leaves_them() {
    assert_eq!(Channel::of_prefix(b"FLOE...."), Some(Channel::Control));
    assert_eq!(Channel::of_prefix(b"FLOF"), Some(Channel::Files));
    assert_eq!(Channel::of_prefix(b"FLO"), None);
    assert_eq!(Channel::of_prefix(b"HTTP"), None);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let writer = thread::spawn(move || {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(b"FL").unwrap();
        thread::sleep(Duration::from_millis(100));
        s.write_all(b"OFxyz").unwrap();
        thread::sleep(Duration::from_millis(300));
        s
    });
    let (mut s, _) = listener.accept().unwrap();
    assert_eq!(
        Channel::peek(&s, Duration::from_secs(5)).unwrap(),
        Some(Channel::Files)
    );
    let mut all = [0u8; 7];
    s.read_exact(&mut all).unwrap();
    assert_eq!(&all, b"FLOFxyz");
    drop(writer.join().unwrap());

    let silent = TcpStream::connect(addr).unwrap();
    let (s, _) = listener.accept().unwrap();
    let e = Channel::peek(&s, Duration::from_millis(100)).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    drop(silent);
    assert_eq!(Channel::peek(&s, Duration::from_secs(5)).unwrap(), None);
}
