use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use ring::aead::LessSafeKey;

use crate::crypto::{self, TAG_LEN};
use crate::sock;
use crate::trail::{self, Spot};

const HEADER_LEN: usize = 4;
const BODY_LEN: usize = 12;
/// The fractions a fine datagram carries after the body.
const FRAC_LEN: usize = 2;

/// Motion datagram: `seq:u32 | encrypted(t_us:u32 | x:i32 | y:i32) | tag:[u8;16]`.
pub const MOTION_PACKET_LEN: usize = HEADER_LEN + BODY_LEN + TAG_LEN;

/// Fine motion datagram, the position with its fractions:
/// `seq:u32 | encrypted(t_us:u32 | x:i32 | y:i32 | fx:u8 | fy:u8) | tag:[u8;16]`.
/// Sent only to a client whose keepalives carry [`KEEPALIVE_FRACTIONS`]: one
/// that does not takes only [`MOTION_PACKET_LEN`] bytes.
pub const MOTION_FINE_PACKET_LEN: usize = MOTION_PACKET_LEN + FRAC_LEN;

/// The longest motion datagram: one of a stroke, sent while a button is held
/// to a client whose keepalives carry [`KEEPALIVE_STROKES`]:
/// `seq:u32 | encrypted(t_us:u32 | x:i32 | y:i32 | fx:u8 | fy:u8 | trail) | tag:[u8;16]`.
/// The trail (see [`crate::trail`]) holds the positions numbered just before
/// `seq`, for those lost on the way, and is a byte at least, so the length
/// tells it from the other two. It is cut so that the datagram fits in one
/// packet on any network.
pub const MOTION_PACKET_MAX: usize = 1200;

/// The most bytes of a trail in a datagram.
const TRAIL_ROOM: usize = MOTION_PACKET_MAX - MOTION_FINE_PACKET_LEN;

/// How many parts a pixel is cut into for the fractions of a position.
pub const SUBPIXELS: i32 = 256;

/// How far past a whole pixel position a position is, across and down, in
/// 1/[`SUBPIXELS`] of a pixel.
pub type Frac = (u8, u8);

/// Bit of the `x` of a keepalive, the motion datagram a client sends to the
/// server's port: the client puts in positions with fractions, so they may
/// come to it as [`MOTION_FINE_PACKET_LEN`] datagrams. A server up to 0.2.2
/// only checks that a keepalive is authentic and learns where it came from.
pub const KEEPALIVE_FRACTIONS: i32 = 1;

/// Bit of the `x` of a keepalive: the client takes `Msg::ButtonAt` and the
/// datagrams of a stroke (see [`MOTION_PACKET_MAX`]). A server up to 0.3.2
/// looks only at [`KEEPALIVE_FRACTIONS`].
pub const KEEPALIVE_STROKES: i32 = 2;

/// Bit of the `x` of a keepalive: this connection of a Windows client (its
/// user's Floe's, or its input helper's) takes `Msg::Helper`, so the server
/// may have the helper take all of the client's input (see
/// [`crate::HelperNote`]). It does once both connections say so.
pub const KEEPALIVE_HELPER: i32 = 4;

/// Bit of the `x` of a keepalive: this connection takes
/// [`crate::HelperNote::Word`] and `Msg::Late`.
pub const KEEPALIVE_LATE: i32 = 8;

/// The `y` of a keepalive, else 0, of a connection that takes `Msg::Helper`
/// and gets on with what it is sent: several a second while the server pings
/// it more often than usual. The server does not take it for one that hangs
/// then, though its answers are held up behind segments the network lost.
pub const KEEPALIVE_BEAT: i32 = 1;

/// Another bit of the `y` of a keepalive, of an input helper that proved
/// itself (`HelperNote::Proof`): ever since its last keepalive the input
/// desktop was the user's, with no window above the user's level in front or
/// under the cursor. Sent on whether the helper gets on or not, also alone:
/// while these come, what is typed may go to the client's user's Floe. Only
/// for a server that takes the proof (`Conn::takes_helper_proof`): one from
/// before 0.5.0 takes a `y` of [`KEEPALIVE_BEAT`] alone for a beat.
pub const KEEPALIVE_OWN: i32 = 2;

/// The x and y of a motion that moves nothing: the server sends it to an
/// input helper that takes `Msg::Helper`, to learn whether the motion gets
/// there at all (see [`crate::HelperNote::Hears`]).
pub const MOTION_PROBE: i32 = i32::MIN;

/// Absolute cursor position in client screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Motion {
    pub seq: u32,
    /// `seq` extended past its wraps: the number of the position.
    pub index: u64,
    /// Sender clock in microseconds, wraps every ~71 minutes.
    pub t_us: u32,
    pub x: i32,
    pub y: i32,
    /// Past (x, y); (0, 0) from a [`MOTION_PACKET_LEN`] datagram.
    pub frac: Frac,
    /// The sender held a button down: from a datagram of a stroke.
    pub held: bool,
    /// Of a stroke: how many buttons had gone down or up when the position
    /// was made, as `Msg::ButtonAt` counts them.
    pub count: u8,
}

/// What a datagram carries besides its position.
#[derive(Debug, Clone, Copy)]
pub enum Form<'a> {
    /// Nothing, the fractions dropped: [`MOTION_PACKET_LEN`].
    Whole,
    /// The fractions: [`MOTION_FINE_PACKET_LEN`].
    Fine,
    /// The fractions, the [`Motion::count`] and the positions numbered just
    /// before it with the same count, oldest first and none left out: as
    /// many of the newest as fit.
    Stroke(u8, &'a [Spot]),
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

    pub(crate) fn aead(&self) -> &LessSafeKey {
        &self.0
    }

    /// Builds the datagram for packet number `index`. The nonce is the full 64-bit
    /// index; only its low 32 bits go on the wire as `seq`. Each index must be used
    /// at most once per key.
    pub fn seal(&self, index: u64, t_us: u32, x: i32, y: i32) -> [u8; MOTION_PACKET_LEN] {
        self.seal_body(index, t_us, x, y, None)
    }

    /// [`MotionKey::seal`] with the fractions past (x, y): a
    /// [`MOTION_FINE_PACKET_LEN`] datagram.
    pub fn seal_fine(
        &self,
        index: u64,
        t_us: u32,
        x: i32,
        y: i32,
        frac: Frac,
    ) -> [u8; MOTION_FINE_PACKET_LEN] {
        self.seal_body(index, t_us, x, y, Some(frac))
    }

    /// [`MotionKey::seal_fine`] with the count and the positions numbered
    /// just before `index` (see [`Form::Stroke`]): at most
    /// [`MOTION_PACKET_MAX`] bytes.
    pub fn seal_stroke(
        &self,
        index: u64,
        t_us: u32,
        at: Spot,
        count: u8,
        trail: &[Spot],
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        self.seal_stroke_into(index, t_us, at, (count, trail), &mut buf);
        buf
    }

    /// [`MotionKey::seal_stroke`] into `buf`, whatever is in it.
    fn seal_stroke_into(
        &self,
        index: u64,
        t_us: u32,
        at: Spot,
        (count, trail): (u8, &[Spot]),
        buf: &mut Vec<u8>,
    ) {
        let header = (index as u32).to_be_bytes();
        buf.clear();
        buf.extend_from_slice(&header);
        buf.extend_from_slice(&t_us.to_be_bytes());
        buf.extend_from_slice(&at.x.to_be_bytes());
        buf.extend_from_slice(&at.y.to_be_bytes());
        buf.extend_from_slice(&[at.frac.0, at.frac.1]);
        trail::put(buf, at, count, trail, TRAIL_ROOM);
        crypto::seal(&self.0, index, &header, buf, HEADER_LEN)
            .expect("sealing a short buffer cannot fail");
    }

    fn seal_body<const N: usize>(
        &self,
        index: u64,
        t_us: u32,
        x: i32,
        y: i32,
        frac: Option<Frac>,
    ) -> [u8; N] {
        let header = (index as u32).to_be_bytes();
        let mut buf = Vec::with_capacity(N);
        buf.extend_from_slice(&header);
        buf.extend_from_slice(&t_us.to_be_bytes());
        buf.extend_from_slice(&x.to_be_bytes());
        buf.extend_from_slice(&y.to_be_bytes());
        if let Some((fx, fy)) = frac {
            buf.extend_from_slice(&[fx, fy]);
        }
        crypto::seal(&self.0, index, &header, &mut buf, HEADER_LEN)
            .expect("sealing a fixed-size buffer cannot fail");
        let mut out = [0u8; N];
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
    /// See [`MotionFilter::passed`].
    passed: Vec<Motion>,
    /// Kept from datagram to datagram.
    spots: Vec<Spot>,
}

impl MotionFilter {
    pub fn new(key: MotionKey) -> Self {
        Self {
            key,
            highest: None,
            passed: Vec::new(),
            spots: Vec::new(),
        }
    }

    /// The positions between the packet accepted before the last one and
    /// the last one, as far as its trail holds them: lost, or late (then
    /// stale when they come). Oldest first, each once.
    pub fn passed(&self) -> &[Motion] {
        &self.passed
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

    /// Opens a [`MOTION_PACKET_LEN`] or a [`MOTION_FINE_PACKET_LEN`]
    /// datagram, or a longer one of a stroke, up to [`MOTION_PACKET_MAX`].
    pub fn open(&mut self, packet: &[u8]) -> Result<Motion, MotionDrop> {
        match packet.len() {
            MOTION_PACKET_LEN | MOTION_FINE_PACKET_LEN => {
                self.open_in(packet, &mut [0; BODY_LEN + FRAC_LEN + TAG_LEN])
            }
            n if n > MOTION_FINE_PACKET_LEN && n <= MOTION_PACKET_MAX => {
                self.open_in(packet, &mut [0; MOTION_PACKET_MAX])
            }
            _ => Err(MotionDrop::Malformed),
        }
    }

    /// [`MotionFilter::open`] for a datagram of a length checked, with room
    /// in `body` for what follows its header.
    fn open_in(&mut self, packet: &[u8], body: &mut [u8]) -> Result<Motion, MotionDrop> {
        let header = [packet[0], packet[1], packet[2], packet[3]];
        let seq = u32::from_be_bytes(header);
        let index = self.index_of(seq);
        if self.highest.is_some_and(|h| index <= h) {
            return Err(MotionDrop::Stale);
        }
        let body = &mut body[..packet.len() - HEADER_LEN];
        body.copy_from_slice(&packet[HEADER_LEN..]);
        let plain =
            crypto::open(&self.key.0, index, &header, body).map_err(|_| MotionDrop::BadTag)?;
        let word = |i: usize| [plain[i], plain[i + 1], plain[i + 2], plain[i + 3]];
        let frac = match plain.len() {
            BODY_LEN => (0, 0),
            _ => (plain[BODY_LEN], plain[BODY_LEN + 1]),
        };
        let trail = plain.get(BODY_LEN + FRAC_LEN..).unwrap_or_default();
        let mut m = Motion {
            seq,
            index,
            t_us: u32::from_be_bytes(word(0)),
            x: i32::from_be_bytes(word(4)),
            y: i32::from_be_bytes(word(8)),
            frac,
            held: !trail.is_empty(),
            count: 0,
        };
        self.spots.clear();
        if m.held {
            let at = Spot {
                x: m.x,
                y: m.y,
                frac,
            };
            m.count = trail::take(trail, at, &mut self.spots).map_err(|_| MotionDrop::Malformed)?;
            if self.spots.len() as u64 > index {
                return Err(MotionDrop::Malformed);
            }
        }
        let first = index - self.spots.len() as u64;
        let known = self.highest.map_or(0, |h| h + 1);
        self.passed.clear();
        self.passed.extend(
            (first..index)
                .zip(&self.spots)
                .filter(|(i, _)| *i >= known)
                .map(|(i, s)| Motion {
                    seq: i as u32,
                    index: i,
                    x: s.x,
                    y: s.y,
                    frac: s.frac,
                    ..m
                }),
        );
        self.highest = Some(index);
        Ok(m)
    }
}

/// Sends motion datagrams to one peer.
pub struct MotionSender {
    socket: UdpSocket,
    peer: SocketAddr,
    key: MotionKey,
    /// The number of the next position (see [`MotionSender::numbers`]).
    next: Arc<AtomicU64>,
    /// No datagram went out under this number or a later one: its nonce is
    /// free.
    free: u64,
    /// The datagram of a stroke, kept so that one allocates nothing.
    stroke: Vec<u8>,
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
            next: Arc::default(),
            free: 0,
            stroke: Vec::with_capacity(MOTION_PACKET_MAX),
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

    /// The number of the next position. Whoever numbers a position before
    /// it can be sent takes the number here, adding one, and sends it with
    /// [`MotionSender::send_as`].
    pub fn numbers(&self) -> Arc<AtomicU64> {
        self.next.clone()
    }

    /// Sends `at` as position number `index`, which was taken from
    /// [`MotionSender::numbers`]. Refused when that number or a later one
    /// went out before: no nonce is used twice.
    pub fn send_as(&mut self, index: u64, at: Spot, form: Form<'_>) -> io::Result<()> {
        if index < self.free {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a later position went out before",
            ));
        }
        self.free = index + 1;
        let t_us = self.start.elapsed().as_micros() as u32;
        match form {
            Form::Whole => self.send_packet(&self.key.seal(index, t_us, at.x, at.y)),
            Form::Fine => self.send_packet(&self.key.seal_fine(index, t_us, at.x, at.y, at.frac)),
            Form::Stroke(count, trail) => {
                let mut packet = std::mem::take(&mut self.stroke);
                self.key
                    .seal_stroke_into(index, t_us, at, (count, trail), &mut packet);
                let sent = self.send_packet(&packet);
                self.stroke = packet;
                sent
            }
        }
    }

    /// Sends the absolute position (x, y) and returns the `seq` used.
    pub fn send(&mut self, x: i32, y: i32) -> io::Result<u32> {
        let index = self.next.fetch_add(1, Ordering::Relaxed);
        let at = Spot { x, y, frac: (0, 0) };
        self.send_as(index, at, Form::Whole)?;
        Ok(index as u32)
    }

    /// [`MotionSender::send`] with the fractions past (x, y), in a
    /// [`MOTION_FINE_PACKET_LEN`] datagram: only for a client that takes
    /// them (see [`KEEPALIVE_FRACTIONS`]).
    pub fn send_fine(&mut self, x: i32, y: i32, frac: Frac) -> io::Result<u32> {
        let index = self.next.fetch_add(1, Ordering::Relaxed);
        self.send_as(index, Spot { x, y, frac }, Form::Fine)?;
        Ok(index as u32)
    }

    pub(crate) fn send_packet(&mut self, packet: &[u8]) -> io::Result<()> {
        if let Some(ip) = self.source {
            match sock::send_from(&self.socket, packet, ip, self.peer) {
                Ok(_) => return Ok(()),
                Err(e) => {
                    self.socket.send_to(packet, self.peer)?;
                    self.source = None;
                    self.source_failed = Some((ip, e));
                    return Ok(());
                }
            }
        }
        self.socket.send_to(packet, self.peer)?;
        Ok(())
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
        loop {
            if let Some(got) = self.recv_one()? {
                return Ok(got);
            }
        }
    }

    /// Reads one datagram: `None` if it was dropped. After
    /// [`readable_within`](crate::sock::readable_within) this does not wait,
    /// where [`Self::recv`] would after a dropped one.
    pub fn recv_one(&mut self) -> io::Result<Option<(Motion, SocketAddr)>> {
        let mut buf = [0u8; MOTION_PACKET_MAX + 1];
        let (n, from) = self.socket.recv_from(&mut buf)?;
        Ok(self.accept(&buf[..n]).map(|m| (m, from)))
    }

    /// Filters a datagram read from [`Self::socket`] some other way (for
    /// example without waiting): the motion if it is accepted, `None` if it
    /// was dropped and counted. A buffer of `MOTION_PACKET_MAX + 1` bytes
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

    /// Takes the datagrams of `waiting`, as [`Self::accept`] each, their
    /// positions into `read`, and empties it; returns how many were
    /// accepted. When all are of a stroke, the trail of the last one mostly
    /// has every position of the others: they are not opened then, which
    /// takes longer than reading them (10000 wait after a second at 8000 Hz).
    pub fn accept_waiting(&mut self, waiting: &mut Waiting, read: &mut Vec<Motion>) -> u64 {
        let n = waiting.lens.len();
        let before = read.len();
        let mut accepted = 0;
        let strokes = waiting.lens.iter().all(|&l| l > MOTION_FINE_PACKET_LEN);
        let highest = self.filter.highest;
        if n > 1
            && strokes
            && let Some(h) = highest
            && let Ok(m) = self.filter.open(waiting.packet(n - 1))
        {
            if m.index - h == self.filter.passed.len() as u64 + 1 {
                read.extend_from_slice(&self.filter.passed);
                read.push(m);
                accepted = n.min(read.len() - before) as u64;
                waiting.lens.clear();
                return accepted;
            }
            // Lost ones, or of more than one stroke.
            self.filter.highest = highest;
        }
        for i in 0..n {
            if let Some(m) = self.accept(waiting.packet(i)) {
                read.extend_from_slice(self.passed());
                read.push(m);
                accepted += 1;
            }
        }
        waiting.lens.clear();
        accepted
    }

    /// The positions the trail of the last datagram accepted made up for
    /// (see [`MotionFilter::passed`]).
    pub fn passed(&self) -> &[Motion] {
        self.filter.passed()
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

/// Datagrams read and not opened yet, for [`MotionReceiver::accept_waiting`].
pub struct Waiting {
    buf: Vec<u8>,
    lens: Vec<usize>,
}

impl Waiting {
    /// As many as it holds: the trail of a datagram has more positions.
    const ROOM: usize = 64;
    /// One byte more than a datagram may have, for a longer one to show up
    /// as malformed.
    const EACH: usize = MOTION_PACKET_MAX + 1;

    /// Where the next one is to be read to; `None` when full.
    pub fn room(&mut self) -> Option<&mut [u8]> {
        let at = self.lens.len();
        if at == Self::ROOM {
            return None;
        }
        if self.buf.len() < (at + 1) * Self::EACH {
            self.buf.resize((at + 1) * Self::EACH, 0);
        }
        Some(&mut self.buf[at * Self::EACH..][..Self::EACH])
    }

    /// The next one was read, `len` bytes of it.
    pub fn came(&mut self, len: usize) {
        self.lens.push(len.min(Self::EACH));
    }

    fn packet(&self, i: usize) -> &[u8] {
        &self.buf[i * Self::EACH..][..self.lens[i]]
    }
}

impl Default for Waiting {
    fn default() -> Waiting {
        Waiting {
            buf: Vec::new(),
            lens: Vec::with_capacity(Self::ROOM),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Cipher;

    /// What waits is taken the same whether the last one is opened alone or
    /// each in turn, with datagrams lost, of two strokes, and other ones.
    #[test]
    fn datagrams_waiting_are_taken_as_one_by_one() {
        let k = key(1);
        let spot = |i: u64| Spot {
            x: i as i32,
            y: -(i as i32),
            frac: (i as u8, 0),
        };
        // Datagram `i` of a stroke that began with `first`.
        let stroke = |first: u64, i: u64, count: u8| {
            let trail: Vec<Spot> = (first..i).map(spot).collect();
            k.seal_stroke(i, 0, spot(i), count, &trail)
        };
        let plain = |i: u64| k.seal_fine(i, 0, i as i32, 0, (0, 0)).to_vec();
        let long = |from: u64, to: u64| (from..to).map(move |i| stroke(1, i, 1));
        let cases: Vec<(&str, Vec<Vec<u8>>)> = vec![
            ("one stroke", long(1, 60).collect()),
            ("lost", long(1, 60).filter(|p| p.len() % 3 != 0).collect()),
            ("begun before", long(700, 760).collect()),
            (
                "two strokes",
                long(1, 30)
                    .chain((30..60).map(|i| stroke(30, i, 3)))
                    .collect(),
            ),
            (
                "then none",
                long(1, 30).chain((30..60).map(plain)).collect(),
            ),
            ("none", (1..60).map(plain).collect()),
            ("twice", long(1, 30).chain(long(1, 30)).collect()),
        ];
        for (what, packets) in cases {
            let take = |at_once: usize| {
                let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
                let mut rx = MotionReceiver::new(socket, k.clone());
                rx.accept(&plain(0)).unwrap();
                let (mut read, mut waiting) = (Vec::new(), Waiting::default());
                for some in packets.chunks(at_once) {
                    for p in some {
                        waiting.room().unwrap()[..p.len()].copy_from_slice(p);
                        waiting.came(p.len());
                    }
                    let had = read.len();
                    let n = rx.accept_waiting(&mut waiting, &mut read);
                    assert!(n as usize <= read.len() - had, "{what}");
                }
                read.iter()
                    .map(|m| (m.index, m.x, m.y, m.frac, m.held, m.count))
                    .collect::<Vec<_>>()
            };
            assert_eq!(take(60), take(1), "{what}");
        }
    }

    #[test]
    fn as_many_wait_as_there_is_room_for() {
        let mut w = Waiting::default();
        for _ in 0..Waiting::ROOM {
            assert_eq!(w.room().unwrap().len(), MOTION_PACKET_MAX + 1);
            w.came(1);
        }
        assert!(w.room().is_none());
    }

    fn key(b: u8) -> MotionKey {
        MotionKey::new(crypto::aead_key(Cipher::ChaCha20Poly1305, &[b; 32]))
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
        let gone = crate::sock::tests::address_not_here();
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
    fn fine_packet_layout_and_round_trip() {
        let k = key(1);
        let p = k.seal_fine(0x1_0000_0005, 9, -1, 2, (0x80, 0xff));
        assert_eq!(p.len(), 34);
        assert_eq!(&p[..4], &[0, 0, 0, 5]);
        let mut f = MotionFilter::new(k.clone());
        assert_eq!(
            f.open(&k.seal_fine(7, 9, -3, 4, (1, 255))),
            Ok(Motion {
                seq: 7,
                index: 7,
                t_us: 9,
                x: -3,
                y: 4,
                frac: (1, 255),
                held: false,
                count: 0
            })
        );
        // A whole datagram has no fractions; both kinds share the window.
        assert_eq!(
            f.open(&k.seal(8, 1, 5, 6)),
            Ok(Motion {
                seq: 8,
                index: 8,
                t_us: 1,
                x: 5,
                y: 6,
                frac: (0, 0),
                held: false,
                count: 0
            })
        );
        assert_eq!(
            f.open(&k.seal_fine(8, 0, 0, 0, (1, 1))),
            Err(MotionDrop::Stale)
        );
        let mut bad = k.seal_fine(9, 0, 0, 0, (1, 1));
        bad[17] ^= 1;
        assert_eq!(f.open(&bad), Err(MotionDrop::BadTag));
        // Cut to the whole length, a fine datagram does not pass for one.
        let fine = k.seal_fine(9, 0, 0, 0, (1, 1));
        assert_eq!(f.open(&fine[..32]), Err(MotionDrop::BadTag));
        assert_eq!(f.open(&fine[..33]), Err(MotionDrop::Malformed));
        assert_eq!(f.open(&fine).unwrap().frac, (1, 1));
    }

    /// What a receiver of 0.2.2 or older does with a datagram: it reads
    /// into a buffer one byte longer than [`MOTION_PACKET_LEN`] and takes
    /// only that length.
    fn open_as_whole_only(f: &mut MotionFilter, packet: &[u8]) -> Result<Motion, MotionDrop> {
        let n = packet.len().min(MOTION_PACKET_LEN + 1);
        if n != MOTION_PACKET_LEN {
            return Err(MotionDrop::Malformed);
        }
        f.open(&packet[..n])
    }

    #[test]
    fn a_receiver_of_whole_positions_drops_fine_datagrams_only() {
        let k = key(1);
        let mut f = MotionFilter::new(k.clone());
        assert_eq!(
            open_as_whole_only(&mut f, &k.seal_fine(1, 0, 3, 4, (5, 6))),
            Err(MotionDrop::Malformed)
        );
        assert_eq!(
            open_as_whole_only(&mut f, &k.seal(2, 0, 3, 4)).unwrap().x,
            3
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_fine_send_arrives_with_its_fractions() {
        let k = key(1);
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let to = rx.local_addr().unwrap();
        let mut rx = MotionReceiver::new(rx, k.clone());
        let mut tx = MotionSender::new(UdpSocket::bind("127.0.0.1:0").unwrap(), to, k);
        tx.send_fine(10, 20, (64, 192)).unwrap();
        tx.send(11, 21).unwrap();
        let (a, _) = rx.recv().unwrap();
        let (b, _) = rx.recv().unwrap();
        assert_eq!((a.x, a.y, a.frac), (10, 20, (64, 192)));
        assert_eq!((b.x, b.y, b.frac), (11, 21, (0, 0)));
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
                index: 5,
                t_us: 0,
                x: 50,
                y: 51,
                frac: (0, 0),
                held: false,
                count: 0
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

    fn spot(x: i32, y: i32, frac: Frac) -> Spot {
        Spot { x, y, frac }
    }

    fn whole(xs: std::ops::Range<i32>) -> Vec<Spot> {
        xs.map(|x| spot(x, 7, (0, 0))).collect()
    }

    fn passed(f: &MotionFilter) -> Vec<(u64, i32)> {
        f.passed().iter().map(|m| (m.index, m.x)).collect()
    }

    #[test]
    fn a_stroke_makes_up_for_what_was_lost_and_only_that() {
        let k = key(1);
        let mut f = MotionFilter::new(k.clone());
        f.open(&k.seal_stroke(10, 0, spot(10, 7, (0, 0)), 3, &[]))
            .unwrap();
        // 11 and 12 are lost: 13 brings them, and 10, which is known.
        let m = f
            .open(&k.seal_stroke(13, 0, spot(13, 7, (0, 0)), 3, &whole(10..13)))
            .unwrap();
        assert_eq!((m.index, m.x, m.held, m.count), (13, 13, true, 3));
        assert_eq!(passed(&f), [(11, 11), (12, 12)]);
        assert!(f.passed().iter().all(|p| p.held && p.count == 3));
        // Late, 12 is stale; nothing goes in twice.
        assert_eq!(
            f.open(&k.seal_stroke(12, 0, spot(12, 7, (0, 0)), 3, &whole(10..12))),
            Err(MotionDrop::Stale)
        );
        f.open(&k.seal_stroke(14, 0, spot(14, 7, (0, 0)), 3, &whole(10..14)))
            .unwrap();
        assert_eq!(passed(&f), []);
        // One without a button held says so and brings nothing.
        let m = f.open(&k.seal(20, 0, 20, 7)).unwrap();
        assert!(!m.held);
        assert_eq!(passed(&f), []);
    }

    #[test]
    fn a_stroke_goes_on_past_the_wrap_of_seq() {
        let k = key(1);
        let mut f = MotionFilter::new(k.clone());
        let last = u64::from(u32::MAX);
        f.open(&k.seal(last - 1, 0, 0, 7)).unwrap();
        let m = f
            .open(&k.seal_stroke(last + 3, 0, spot(4, 7, (0, 0)), 3, &whole(-1..4)))
            .unwrap();
        assert_eq!((m.seq, m.index), (2, last + 3));
        assert_eq!(passed(&f), [(last, 1), (last + 1, 2), (last + 2, 3)]);
        assert_eq!(f.passed()[1].seq, 0);
    }

    #[test]
    fn a_long_trail_is_cut_to_the_newest_that_fit() {
        let k = key(1);
        let far: Vec<Spot> = (0..2000)
            .map(|i| spot(i * 1000, -i * 1000, (i as u8, 3)))
            .collect();
        let p = k.seal_stroke(5000, 0, spot(0, 0, (0, 0)), 3, &far);
        assert!(p.len() <= MOTION_PACKET_MAX, "{}", p.len());
        assert!(p.len() > MOTION_PACKET_MAX - 20, "{}", p.len());
        let mut f = MotionFilter::new(k);
        f.open(&p).unwrap();
        let n = f.passed().len();
        assert!(n > 100, "{n}");
        let got: Vec<Spot> = f.passed().iter().map(|m| spot(m.x, m.y, m.frac)).collect();
        assert_eq!(got, far[far.len() - n..]);
        assert_eq!(f.passed()[0].index, 5000 - n as u64);
    }

    #[test]
    fn a_broken_stroke_is_refused_and_moves_nothing_on() {
        let k = key(1);
        let mut f = MotionFilter::new(k.clone());
        f.open(&k.seal(1, 0, 1, 7)).unwrap();
        let p = k.seal_stroke(9, 0, spot(9, 7, (0, 0)), 3, &whole(2..9));
        for n in 0..p.len() {
            assert!(f.open(&p[..n]).is_err(), "cut to {n}");
        }
        let long = vec![0; MOTION_PACKET_MAX + 1];
        assert_eq!(f.open(&long), Err(MotionDrop::Malformed));
        assert_eq!(f.open(&long[1..]), Err(MotionDrop::Stale));
        let mut bad = p.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert_eq!(f.open(&bad), Err(MotionDrop::BadTag));
        // Sealed with the key, but more positions than were ever numbered,
        // or a trail that does not end where it should.
        assert_eq!(
            f.open(&k.seal_stroke(2, 0, spot(9, 7, (0, 0)), 3, &whole(0..9))),
            Err(MotionDrop::Malformed)
        );
        let header = 9u32.to_be_bytes();
        let mut cut = header.to_vec();
        cut.extend_from_slice(&[0; BODY_LEN + FRAC_LEN]);
        cut.extend_from_slice(&[0, 0x80]);
        crypto::seal(&k.0, 9, &header, &mut cut, HEADER_LEN).unwrap();
        assert_eq!(f.open(&cut), Err(MotionDrop::Malformed));
        assert_eq!((f.highest(), f.passed().len()), (Some(1), 0));
        assert!(f.open(&p).is_ok());
    }

    /// Datagrams of the peer's own key with anything in them: each is refused
    /// and moves nothing on, or gives positions numbered one after another.
    #[test]
    fn a_datagram_of_anything_is_refused_or_in_order() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut below = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let k = key(4);
        let mut f = MotionFilter::new(k.clone());
        let (mut taken, mut held) = (0, 0);
        for _ in 0..100_000 {
            let was = f.highest();
            // Ahead, behind, and as far ahead as can be told.
            let next = was.map_or(0, |h| h + 1);
            let index = match below(20) {
                0 => next.saturating_sub(below(100)),
                1 => next + below(1 << 31),
                _ => next + below(4),
            };
            let header = (index as u32).to_be_bytes();
            let mut buf = header.to_vec();
            let len = match below(4) {
                0 => below(40),
                1 => BODY_LEN as u64,
                _ => (BODY_LEN + FRAC_LEN) as u64 + below(30),
            };
            // Small numbers as a rule, for positions that are there.
            let most = if below(4) == 0 { 256 } else { 4 };
            buf.extend((0..len).map(|_| below(most) as u8));
            crypto::seal(k.aead(), index, &header, &mut buf, HEADER_LEN).unwrap();
            match f.open(&buf) {
                Ok(m) => {
                    taken += 1;
                    held += u32::from(m.held);
                    assert_eq!((m.index, f.highest()), (index, Some(index)));
                    let numbers: Vec<u64> = f.passed().iter().map(|p| p.index).collect();
                    assert!(numbers.iter().all(|&n| n >= next && n < index));
                    assert!(numbers.windows(2).all(|w| w[1] == w[0] + 1));
                }
                Err(_) => assert_eq!(f.highest(), was),
            }
        }
        assert!(taken > 1000 && held > 1000, "{taken} taken, {held} held");
    }

    #[test]
    fn a_number_goes_out_once() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = rx.local_addr().unwrap();
        let mut tx = MotionSender::new(UdpSocket::bind("127.0.0.1:0").unwrap(), to, key(1));
        let numbers = tx.numbers();
        let at = spot(1, 2, (0, 0));
        let (a, b) = (
            numbers.fetch_add(1, Ordering::Relaxed),
            numbers.fetch_add(1, Ordering::Relaxed),
        );
        tx.send_as(b, at, Form::Whole).unwrap();
        for used in [a, b] {
            let e = tx.send_as(used, at, Form::Stroke(0, &[])).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        }
        assert_eq!(tx.send(3, 4).unwrap(), 2);
        assert_eq!(numbers.load(Ordering::Relaxed), 3);
    }
}
