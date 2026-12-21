use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::Instant;

use ring::aead::LessSafeKey;

use crate::crypto::{self, TAG_LEN};
use crate::sock;

const HEADER_LEN: usize = 4;
const BODY_LEN: usize = 12;

/// Motion datagram: `seq:u32 | encrypted(t_us:u32 | x:i32 | y:i32) | tag:[u8;16]`.
pub const MOTION_PACKET_LEN: usize = HEADER_LEN + BODY_LEN + TAG_LEN;

/// Absolute cursor position in client screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Motion {
    pub seq: u32,
    /// Sender clock in microseconds, wraps every ~71 minutes.
    pub t_us: u32,
    pub x: i32,
    pub y: i32,
}

/// Key for one direction of the motion channel, obtained from a [`crate::Conn`].
#[derive(Clone)]
pub struct MotionKey(LessSafeKey);

impl fmt::Debug for MotionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MotionKey(..)")
    }
}

impl MotionKey {
    pub(crate) fn new(key: LessSafeKey) -> Self {
        Self(key)
    }

    /// Builds the datagram for packet number `index`. The nonce is the full 64-bit
    /// index; only its low 32 bits go on the wire as `seq`. Each index must be used
    /// at most once per key.
    pub fn seal(&self, index: u64, t_us: u32, x: i32, y: i32) -> [u8; MOTION_PACKET_LEN] {
        let header = (index as u32).to_be_bytes();
        let mut buf = Vec::with_capacity(MOTION_PACKET_LEN);
        buf.extend_from_slice(&header);
        buf.extend_from_slice(&t_us.to_be_bytes());
        buf.extend_from_slice(&x.to_be_bytes());
        buf.extend_from_slice(&y.to_be_bytes());
        crypto::seal(&self.0, index, &header, &mut buf, HEADER_LEN)
            .expect("sealing a fixed-size buffer cannot fail");
        let mut out = [0u8; MOTION_PACKET_LEN];
        out.copy_from_slice(&buf);
        out
    }
}

/// Why [`MotionFilter::open`] dropped a datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionDrop {
    /// Wrong length.
    Malformed,
    /// Not newer than the last accepted packet (late or duplicate).
    Stale,
    /// Failed authentication (tampered or wrong key).
    BadTag,
}

/// Accepts only authentic datagrams newer than the last accepted one.
///
/// The 32-bit `seq` is extended to a 64-bit index by picking the value closest to
/// the newest accepted index, so `seq` may wrap past `u32::MAX`.
pub struct MotionFilter {
    key: MotionKey,
    highest: Option<u64>,
}

impl MotionFilter {
    pub fn new(key: MotionKey) -> Self {
        Self { key, highest: None }
    }

    /// Index of the newest accepted packet.
    pub fn highest(&self) -> Option<u64> {
        self.highest
    }

    fn index_of(&self, seq: u32) -> u64 {
        const SPAN: u64 = 1 << 32;
        const HALF: u64 = 1 << 31;
        let Some(h) = self.highest else {
            return u64::from(seq);
        };
        let cand = (h & !(SPAN - 1)) | u64::from(seq);
        if cand > h && cand - h > HALF && cand >= SPAN {
            cand - SPAN
        } else if cand < h && h - cand > HALF {
            cand.saturating_add(SPAN)
        } else {
            cand
        }
    }

    pub fn open(&mut self, packet: &[u8]) -> Result<Motion, MotionDrop> {
        if packet.len() != MOTION_PACKET_LEN {
            return Err(MotionDrop::Malformed);
        }
        let header = [packet[0], packet[1], packet[2], packet[3]];
        let seq = u32::from_be_bytes(header);
        let index = self.index_of(seq);
        if self.highest.is_some_and(|h| index <= h) {
            return Err(MotionDrop::Stale);
        }
        let mut body = [0u8; BODY_LEN + TAG_LEN];
        body.copy_from_slice(&packet[HEADER_LEN..]);
        let plain =
            crypto::open(&self.key.0, index, &header, &mut body).map_err(|_| MotionDrop::BadTag)?;
        let word = |i: usize| [plain[i], plain[i + 1], plain[i + 2], plain[i + 3]];
        let m = Motion {
            seq,
            t_us: u32::from_be_bytes(word(0)),
            x: i32::from_be_bytes(word(4)),
            y: i32::from_be_bytes(word(8)),
        };
        self.highest = Some(index);
        Ok(m)
    }
}

/// Sends motion datagrams to one peer.
pub struct MotionSender {
    socket: UdpSocket,
    peer: SocketAddr,
    key: MotionKey,
    next: u64,
    start: Instant,
    source: Option<IpAddr>,
    source_failed: Option<(IpAddr, io::Error)>,
}

impl MotionSender {
    pub fn new(socket: UdpSocket, peer: SocketAddr, key: MotionKey) -> Self {
        Self {
            socket,
            peer,
            key,
            next: 0,
            start: Instant::now(),
            source: None,
            source_failed: None,
        }
    }

    pub fn set_peer(&mut self, peer: SocketAddr) {
        self.peer = peer;
    }

    /// Sends from the local address `ip` (see [`sock::send_from`]), the one
    /// the peer sends to. Once that fails where a plain send goes out, the
    /// datagrams go from where routing picks, and
    /// [`MotionSender::take_source_failure`] tells why.
    pub fn set_source(&mut self, ip: IpAddr) {
        self.source = Some(ip);
    }

    /// The address given to [`MotionSender::set_source`] and why sending
    /// from it failed, once.
    pub fn take_source_failure(&mut self) -> Option<(IpAddr, io::Error)> {
        self.source_failed.take()
    }

    pub fn socket(&self) -> &UdpSocket {
        &self.socket
    }

    /// Sends the absolute position (x, y) and returns the `seq` used.
    pub fn send(&mut self, x: i32, y: i32) -> io::Result<u32> {
        let index = self.next;
        self.next += 1;
        let t_us = self.start.elapsed().as_micros() as u32;
        let packet = self.key.seal(index, t_us, x, y);
        if let Some(ip) = self.source {
            match sock::send_from(&self.socket, &packet, ip, self.peer) {
                Ok(_) => return Ok(index as u32),
                Err(e) => {
                    self.socket.send_to(&packet, self.peer)?;
                    self.source = None;
                    self.source_failed = Some((ip, e));
                    return Ok(index as u32);
                }
            }
        }
        self.socket.send_to(&packet, self.peer)?;
        Ok(index as u32)
    }
}

/// Receives motion datagrams, silently dropping stale and inauthentic ones.
pub struct MotionReceiver {
    socket: UdpSocket,
    filter: MotionFilter,
    dropped_stale: u64,
    dropped_bad: u64,
}

impl MotionReceiver {
    pub fn new(socket: UdpSocket, key: MotionKey) -> Self {
        Self {
            socket,
            filter: MotionFilter::new(key),
            dropped_stale: 0,
            dropped_bad: 0,
        }
    }

    /// Use this to set a read timeout; `recv` then returns the timeout error.
    pub fn socket(&self) -> &UdpSocket {
        &self.socket
    }

    /// Blocks until a datagram is accepted and returns it with its source address.
    pub fn recv(&mut self) -> io::Result<(Motion, SocketAddr)> {
        let mut buf = [0u8; MOTION_PACKET_LEN + 1];
        loop {
            let (n, from) = self.socket.recv_from(&mut buf)?;
            if let Some(m) = self.accept(&buf[..n]) {
                return Ok((m, from));
            }
        }
    }

    /// Filters a datagram read from [`Self::socket`] some other way (for
    /// example without waiting): the motion if it is accepted, `None` if it
    /// was dropped and counted. A buffer of `MOTION_PACKET_LEN + 1` bytes
    /// lets a longer datagram show up as malformed.
    pub fn accept(&mut self, packet: &[u8]) -> Option<Motion> {
        match self.filter.open(packet) {
            Ok(m) => Some(m),
            Err(MotionDrop::Stale) => {
                self.dropped_stale += 1;
                None
            }
            Err(MotionDrop::Malformed | MotionDrop::BadTag) => {
                self.dropped_bad += 1;
                None
            }
        }
    }

    /// Late or duplicate datagrams dropped so far.
    pub fn dropped_stale(&self) -> u64 {
        self.dropped_stale
    }

    /// Malformed or inauthentic datagrams dropped so far.
    pub fn dropped_bad(&self) -> u64 {
        self.dropped_bad
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(b: u8) -> MotionKey {
        MotionKey::new(crypto::aead_key(&[b; 32]))
    }

    /// Where `n` motions `sender` sends to a new loopback socket come from.
    #[cfg(target_os = "linux")]
    fn sent_by(sender: &mut MotionSender, k: &MotionKey, n: i32) -> Vec<SocketAddr> {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        sender.set_peer(rx.local_addr().unwrap());
        let mut rx = MotionReceiver::new(rx, k.clone());
        (0..n)
            .map(|i| {
                sender.send(i, 0).unwrap();
                let (m, from) = rx.recv().unwrap();
                assert_eq!(m.x, i);
                from
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn motion_goes_from_the_source_given() {
        let k = key(1);
        let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let to = socket.local_addr().unwrap();
        let mut sender = MotionSender::new(socket, to, k.clone());
        let second = SocketAddr::from(([127, 0, 0, 2], port));
        sender.set_source(second.ip());
        assert_eq!(sent_by(&mut sender, &k, 2), [second, second]);
        assert!(sender.take_source_failure().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn motion_goes_from_where_routing_picks_once_the_source_fails() {
        let k = key(1);
        let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let to = socket.local_addr().unwrap();
        let mut sender = MotionSender::new(socket, to, k.clone());
        let gone: IpAddr = [192, 0, 2, 1].into();
        sender.set_source(gone);
        let first = SocketAddr::from(([127, 0, 0, 1], port));
        assert_eq!(sent_by(&mut sender, &k, 1), [first]);
        let (ip, _) = sender.take_source_failure().expect("the source failed");
        assert_eq!(ip, gone);
        assert_eq!(sent_by(&mut sender, &k, 1), [first]);
        assert!(sender.take_source_failure().is_none());
    }

    #[test]
    fn packet_layout() {
        let p = key(1).seal(0x1_0000_0005, 9, -1, 2);
        assert_eq!(p.len(), 32);
        assert_eq!(&p[..4], &[0, 0, 0, 5]);
    }

    #[test]
    fn accepts_newer_drops_older_duplicate_and_tampered() {
        let k = key(1);
        let mut f = MotionFilter::new(k.clone());
        let p5 = k.seal(5, 0, 50, 51);
        assert_eq!(
            f.open(&p5).unwrap(),
            Motion {
                seq: 5,
                t_us: 0,
                x: 50,
                y: 51
            }
        );
        assert_eq!(f.open(&p5), Err(MotionDrop::Stale));
        assert_eq!(f.open(&k.seal(3, 0, 0, 0)), Err(MotionDrop::Stale));
        let mut bad = k.seal(6, 0, 60, 61);
        bad[10] ^= 0x80;
        assert_eq!(f.open(&bad), Err(MotionDrop::BadTag));
        assert_eq!(f.open(&key(2).seal(7, 0, 0, 0)), Err(MotionDrop::BadTag));
        assert_eq!(f.open(&p5[..31]), Err(MotionDrop::Malformed));
        assert_eq!(f.highest(), Some(5));
        assert_eq!(f.open(&k.seal(6, 0, 60, 61)).unwrap().x, 60);
    }

    #[test]
    fn forged_seq_does_not_advance_window() {
        let k = key(1);
        let mut f = MotionFilter::new(k.clone());
        f.open(&k.seal(10, 0, 0, 0)).unwrap();
        let mut forged = k.seal(11, 0, 0, 0);
        forged[..4].copy_from_slice(&1000u32.to_be_bytes());
        assert_eq!(f.open(&forged), Err(MotionDrop::BadTag));
        assert_eq!(f.highest(), Some(10));
        assert!(f.open(&k.seal(11, 0, 0, 0)).is_ok());
    }

    #[test]
    fn seq_wraps_past_u32_max() {
        let k = key(1);
        let mut f = MotionFilter::new(k.clone());
        let start = u64::from(u32::MAX) - 20;
        for i in start..start + 40 {
            let m = f.open(&k.seal(i, 0, i as i32, 0)).unwrap();
            assert_eq!(m.seq, i as u32);
        }
        assert_eq!(f.highest(), Some(start + 39));
        assert_eq!(f.open(&k.seal(start + 5, 0, 0, 0)), Err(MotionDrop::Stale));
        assert_eq!(
            f.open(&k.seal(u64::from(u32::MAX), 0, 0, 0)),
            Err(MotionDrop::Stale)
        );
        assert!(f.open(&k.seal(start + 41, 0, 0, 0)).is_ok());
    }

    #[test]
    fn late_packet_from_before_wrap_is_stale_not_future() {
        let k = key(1);
        let mut f = MotionFilter::new(k.clone());
        f.open(&k.seal(u64::from(u32::MAX) - 1, 0, 0, 0)).unwrap();
        f.open(&k.seal(1 << 32 | 3, 0, 0, 0)).unwrap();
        assert_eq!(
            f.open(&k.seal(u64::from(u32::MAX), 0, 0, 0)),
            Err(MotionDrop::Stale)
        );
        assert_eq!(f.highest(), Some(1 << 32 | 3));
    }
}
