use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ring::aead::LessSafeKey;

use crate::crypto::{
    self, CONFIRM_LEN, LABEL_CLIENT, LABEL_SERVER, RANDOM_LEN, SessionKeys, TAG_LEN,
};
use crate::error::ProtoError;
use crate::motion::{MotionKey, MotionReceiver, MotionSender};
use crate::msg::Msg;
use crate::{MAX_FRAME_LEN, PROTOCOL_VERSION};

const MAGIC: [u8; 4] = *b"FLOE";
const FILES_MAGIC: [u8; 4] = *b"FLOF";
const HELLO_LEN: usize = MAGIC.len() + 2 + RANDOM_LEN;
const PEEK_PAUSE: Duration = Duration::from_millis(10);

/// What a TCP connection to the server port carries. The first four bytes of
/// the handshake tell it: `FLOE` for the control channel, `FLOF` for a file
/// channel. They are part of the transcript the confirm values cover, so a
/// connection cannot be passed off as the other kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Control,
    /// Bulk file copy, apart from the control channel so a large file does not
    /// hold up keys and pings.
    Files,
}

impl Channel {
    fn magic(self) -> [u8; 4] {
        match self {
            Channel::Control => MAGIC,
            Channel::Files => FILES_MAGIC,
        }
    }

    /// The channel whose handshake starts with `prefix` (at least four bytes).
    pub fn of_prefix(prefix: &[u8]) -> Option<Channel> {
        [Channel::Control, Channel::Files]
            .into_iter()
            .find(|c| prefix.get(..4) == Some(&c.magic()[..]))
    }

    /// Waits up to `wait` for the first four bytes of an accepted stream and
    /// tells its channel without consuming them. `Ok(None)` when they name no
    /// channel or the peer closed first; `TimedOut` when they did not come.
    pub fn peek(stream: &TcpStream, wait: Duration) -> io::Result<Option<Channel>> {
        let end = Instant::now() + wait;
        let mut buf = [0u8; 4];
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            stream.set_read_timeout(Some(left))?;
            let n = match stream.peek(&mut buf) {
                Ok(n) => n,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock) => {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n == 0 {
                return Ok(None);
            }
            if n >= buf.len() {
                return Ok(Channel::of_prefix(&buf));
            }
            // Fewer than four bytes so far; peek returns at once until more come.
            thread::sleep(PEEK_PAUSE);
        }
    }
}
const MAX_WIRE_LEN: usize = MAX_FRAME_LEN + TAG_LEN;

/// Encrypted control channel over a TCP stream.
///
/// Any error from `send` or `recv` leaves the channel unusable; close it.
pub struct Conn {
    reader: ConnReader,
    writer: ConnWriter,
    udp_tx: MotionKey,
    udp_rx: MotionKey,
}

/// Receiving half of a [`Conn`], for use on its own thread.
pub struct ConnReader {
    stream: BufReader<Heard>,
    key: LessSafeKey,
    counter: u64,
}

/// When a [`ConnReader`] last read any bytes from its peer, for another
/// thread to tell a peer gone quiet from one whose large frame is still on its
/// way: each read counts, not only each whole frame.
#[derive(Clone)]
pub struct LastHeard {
    base: Instant,
    /// Milliseconds after `base`.
    at_ms: Arc<AtomicU64>,
}

impl LastHeard {
    fn new() -> Self {
        LastHeard {
            base: Instant::now(),
            at_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    fn touch(&self) {
        let ms = self.base.elapsed().as_millis() as u64;
        self.at_ms.store(ms, Ordering::Relaxed);
    }

    /// How long ago bytes last came; counted from the end of the handshake
    /// until the first do.
    pub fn since(&self) -> Duration {
        let at = Duration::from_millis(self.at_ms.load(Ordering::Relaxed));
        self.base.elapsed().saturating_sub(at)
    }
}

/// The stream a [`ConnReader`] reads, noting when bytes come.
struct Heard {
    stream: TcpStream,
    last: LastHeard,
}

impl Read for Heard {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.stream.read(buf)?;
        if n > 0 {
            self.last.touch();
        }
        Ok(n)
    }
}

/// Sending half of a [`Conn`], for use on its own thread.
pub struct ConnWriter {
    stream: TcpStream,
    key: LessSafeKey,
    counter: u64,
}

fn hello_bytes(magic: [u8; 4], random: &[u8; RANDOM_LEN]) -> [u8; HELLO_LEN] {
    let mut out = [0u8; HELLO_LEN];
    out[..4].copy_from_slice(&magic);
    out[4..6].copy_from_slice(&PROTOCOL_VERSION.to_be_bytes());
    out[6..].copy_from_slice(random);
    out
}

fn parse_hello(magic: [u8; 4], buf: &[u8; HELLO_LEN]) -> Result<[u8; RANDOM_LEN], ProtoError> {
    if buf[..4] != magic {
        return Err(ProtoError::BadMagic);
    }
    let theirs = u16::from_be_bytes([buf[4], buf[5]]);
    if theirs != PROTOCOL_VERSION {
        return Err(ProtoError::VersionMismatch {
            ours: PROTOCOL_VERSION,
            theirs,
        });
    }
    let mut random = [0u8; RANDOM_LEN];
    random.copy_from_slice(&buf[6..]);
    Ok(random)
}

fn transcript(client_hello: &[u8; HELLO_LEN], server_hello: &[u8; HELLO_LEN]) -> Vec<u8> {
    let mut t = Vec::with_capacity(HELLO_LEN * 2);
    t.extend_from_slice(client_hello);
    t.extend_from_slice(server_hello);
    t
}

fn next_counter(counter: &mut u64) -> Result<u64, ProtoError> {
    let n = *counter;
    *counter = n.checked_add(1).ok_or(ProtoError::NonceExhausted)?;
    Ok(n)
}

fn write_frame<W: Write>(
    w: &mut W,
    key: &LessSafeKey,
    counter: &mut u64,
    msg: &Msg,
) -> Result<(), ProtoError> {
    let plain = msg.encode()?;
    let mut buf = Vec::with_capacity(4 + plain.len() + TAG_LEN);
    buf.extend_from_slice(&((plain.len() + TAG_LEN) as u32).to_be_bytes());
    buf.extend_from_slice(&plain);
    crypto::seal(key, next_counter(counter)?, &[], &mut buf, 4)?;
    w.write_all(&buf)?;
    w.flush()?;
    Ok(())
}

fn read_frame<R: Read>(r: &mut R, key: &LessSafeKey, counter: &mut u64) -> Result<Msg, ProtoError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_WIRE_LEN {
        return Err(ProtoError::TooLarge {
            len,
            max: MAX_WIRE_LEN,
        });
    }
    if len < TAG_LEN {
        return Err(ProtoError::Truncated);
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    let plain = crypto::open(key, next_counter(counter)?, &[], &mut buf)?;
    Msg::decode(plain)
}

impl Conn {
    /// Runs the client side of the handshake on a connected stream.
    pub fn client(stream: TcpStream, secret: &str) -> Result<Conn, ProtoError> {
        Conn::client_for(stream, secret, Channel::Control)
    }

    /// Runs the server side of the handshake on an accepted stream.
    pub fn server(stream: TcpStream, secret: &str) -> Result<Conn, ProtoError> {
        Conn::server_for(stream, secret, Channel::Control)
    }

    /// [`Conn::client`] for a connection that carries `channel`.
    pub fn client_for(
        stream: TcpStream,
        secret: &str,
        channel: Channel,
    ) -> Result<Conn, ProtoError> {
        let magic = channel.magic();
        if secret.is_empty() {
            return Err(ProtoError::EmptySecret);
        }
        let mut stream = stream;
        stream.set_nodelay(true)?;
        let client_hello = hello_bytes(magic, &crypto::random()?);
        stream.write_all(&client_hello)?;

        let mut server_hello = [0u8; HELLO_LEN];
        stream.read_exact(&mut server_hello)?;
        let server_random = parse_hello(magic, &server_hello)?;
        let mut server_confirm = [0u8; CONFIRM_LEN];
        stream.read_exact(&mut server_confirm)?;

        let client_random = parse_hello(magic, &client_hello)?;
        let keys = SessionKeys::derive(secret.as_bytes(), &client_random, &server_random);
        let t = transcript(&client_hello, &server_hello);
        stream.write_all(&keys.confirm(LABEL_CLIENT, &t))?;
        if !keys.verify_confirm(LABEL_SERVER, &t, &server_confirm) {
            return Err(ProtoError::SecretMismatch);
        }
        Conn::new(
            stream,
            keys.tcp_s2c,
            keys.tcp_c2s,
            keys.udp_c2s,
            keys.udp_s2c,
        )
    }

    /// [`Conn::server`] for a connection that carries `channel`; a client
    /// that opened another kind gets [`ProtoError::BadMagic`].
    pub fn server_for(
        stream: TcpStream,
        secret: &str,
        channel: Channel,
    ) -> Result<Conn, ProtoError> {
        let magic = channel.magic();
        if secret.is_empty() {
            return Err(ProtoError::EmptySecret);
        }
        let mut stream = stream;
        stream.set_nodelay(true)?;
        let mut client_hello = [0u8; HELLO_LEN];
        stream.read_exact(&mut client_hello)?;
        if client_hello[..4] != magic {
            return Err(ProtoError::BadMagic);
        }
        let server_hello = hello_bytes(magic, &crypto::random()?);
        let client_random = match parse_hello(magic, &client_hello) {
            Ok(r) => r,
            Err(e) => {
                stream.write_all(&server_hello)?;
                return Err(e);
            }
        };
        let server_random = parse_hello(magic, &server_hello)?;
        let keys = SessionKeys::derive(secret.as_bytes(), &client_random, &server_random);
        let t = transcript(&client_hello, &server_hello);
        let mut out = Vec::with_capacity(HELLO_LEN + CONFIRM_LEN);
        out.extend_from_slice(&server_hello);
        out.extend_from_slice(&keys.confirm(LABEL_SERVER, &t));
        stream.write_all(&out)?;

        let mut client_confirm = [0u8; CONFIRM_LEN];
        stream.read_exact(&mut client_confirm)?;
        if !keys.verify_confirm(LABEL_CLIENT, &t, &client_confirm) {
            return Err(ProtoError::SecretMismatch);
        }
        Conn::new(
            stream,
            keys.tcp_c2s,
            keys.tcp_s2c,
            keys.udp_s2c,
            keys.udp_c2s,
        )
    }

    fn new(
        stream: TcpStream,
        rx: LessSafeKey,
        tx: LessSafeKey,
        udp_tx: LessSafeKey,
        udp_rx: LessSafeKey,
    ) -> Result<Conn, ProtoError> {
        let read_half = stream.try_clone()?;
        Ok(Conn {
            reader: ConnReader {
                stream: BufReader::new(Heard {
                    stream: read_half,
                    last: LastHeard::new(),
                }),
                key: rx,
                counter: 0,
            },
            writer: ConnWriter {
                stream,
                key: tx,
                counter: 0,
            },
            udp_tx: MotionKey::new(udp_tx),
            udp_rx: MotionKey::new(udp_rx),
        })
    }

    pub fn send(&mut self, msg: &Msg) -> Result<(), ProtoError> {
        self.writer.send(msg)
    }

    pub fn recv(&mut self) -> Result<Msg, ProtoError> {
        self.reader.recv()
    }

    pub fn peer_addr(&self) -> Result<SocketAddr, ProtoError> {
        Ok(self.writer.stream.peer_addr()?)
    }

    /// Sets the read timeout of the socket handle messages are read from. On
    /// Windows each handle of a socket keeps its own, so setting it on another
    /// clone does not reach this one.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), ProtoError> {
        self.reader.set_read_timeout(timeout)
    }

    /// The write timeout of the handle this connection writes through (see
    /// [`Conn::set_read_timeout`] for why it must be this one).
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> Result<(), ProtoError> {
        self.writer.set_write_timeout(timeout)
    }

    /// Key for motion datagrams this side sends (server: s2c, client: c2s).
    pub fn udp_tx_key(&self) -> MotionKey {
        self.udp_tx.clone()
    }

    /// Key for motion datagrams this side receives (server: c2s, client: s2c).
    pub fn udp_rx_key(&self) -> MotionKey {
        self.udp_rx.clone()
    }

    pub fn motion_sender(&self, socket: UdpSocket, peer: SocketAddr) -> MotionSender {
        MotionSender::new(socket, peer, self.udp_tx_key())
    }

    pub fn motion_receiver(&self, socket: UdpSocket) -> MotionReceiver {
        MotionReceiver::new(socket, self.udp_rx_key())
    }

    /// Splits into halves that can be moved to separate threads.
    pub fn split(self) -> (ConnReader, ConnWriter) {
        (self.reader, self.writer)
    }
}

impl ConnReader {
    /// Blocks for the next message. A frame that fails authentication shuts the
    /// stream down and returns `ProtoError::Decrypt`.
    pub fn recv(&mut self) -> Result<Msg, ProtoError> {
        let r = read_frame(&mut self.stream, &self.key, &mut self.counter);
        if matches!(r, Err(ProtoError::Decrypt)) {
            let _ = self.stream.get_ref().stream.shutdown(Shutdown::Both);
        }
        r
    }

    /// Sets the read timeout of the socket handle this half reads from (see
    /// [`Conn::set_read_timeout`]). A `recv` that times out leaves the channel
    /// unusable.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), ProtoError> {
        self.stream.get_ref().stream.set_read_timeout(timeout)?;
        Ok(())
    }

    /// When this half last read bytes from the peer.
    pub fn last_heard(&self) -> LastHeard {
        self.stream.get_ref().last.clone()
    }
}

impl ConnWriter {
    pub fn send(&mut self, msg: &Msg) -> Result<(), ProtoError> {
        write_frame(&mut self.stream, &self.key, &mut self.counter, msg)
    }

    /// Sets the write timeout of the socket handle this half writes to, so a
    /// peer that stopped reading cannot block `send` for ever. A `send` that
    /// times out leaves the channel unusable.
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> Result<(), ProtoError> {
        self.stream.set_write_timeout(timeout)?;
        Ok(())
    }

    /// Shuts the socket down in both directions, which also wakes a blocked `recv`.
    pub fn shutdown(&self) -> Result<(), ProtoError> {
        Ok(self.stream.shutdown(Shutdown::Both)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn key() -> LessSafeKey {
        crypto::aead_key(&[7; 32])
    }

    fn frames(msgs: &[Msg]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut c = 0;
        for m in msgs {
            write_frame(&mut out, &key(), &mut c, m).unwrap();
        }
        out
    }

    #[test]
    fn frames_round_trip_in_order() {
        let msgs = [Msg::Leave, Msg::Enter { x: 3, y: 4 }, Msg::Bye];
        let wire = frames(&msgs);
        let mut r = Cursor::new(wire);
        let mut c = 0;
        for m in &msgs {
            assert_eq!(&read_frame(&mut r, &key(), &mut c).unwrap(), m);
        }
        assert!(matches!(
            read_frame(&mut r, &key(), &mut c),
            Err(ProtoError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn flipped_byte_fails_authentication() {
        let wire = frames(&[Msg::Key {
            code: 30,
            down: true,
        }]);
        for i in 4..wire.len() {
            let mut bad = wire.clone();
            bad[i] ^= 0x01;
            assert!(matches!(
                read_frame(&mut Cursor::new(bad), &key(), &mut 0),
                Err(ProtoError::Decrypt)
            ));
        }
    }

    #[test]
    fn replayed_or_reordered_frame_fails() {
        let one = frames(&[Msg::Leave]);
        let mut twice = one.clone();
        twice.extend_from_slice(&one);
        let mut r = Cursor::new(twice);
        let mut c = 0;
        assert_eq!(read_frame(&mut r, &key(), &mut c).unwrap(), Msg::Leave);
        assert!(matches!(
            read_frame(&mut r, &key(), &mut c),
            Err(ProtoError::Decrypt)
        ));
    }

    #[test]
    fn oversized_and_short_lengths_are_rejected() {
        let wire = ((MAX_WIRE_LEN + 1) as u32).to_be_bytes().to_vec();
        assert!(matches!(
            read_frame(&mut Cursor::new(wire), &key(), &mut 0),
            Err(ProtoError::TooLarge { .. })
        ));
        let wire = u32::MAX.to_be_bytes().to_vec();
        assert!(matches!(
            read_frame(&mut Cursor::new(wire), &key(), &mut 0),
            Err(ProtoError::TooLarge { .. })
        ));
        let mut wire = ((TAG_LEN - 1) as u32).to_be_bytes().to_vec();
        wire.extend_from_slice(&[0; TAG_LEN - 1]);
        assert!(matches!(
            read_frame(&mut Cursor::new(wire), &key(), &mut 0),
            Err(ProtoError::Truncated)
        ));
        let mut wire = frames(&[Msg::Bye]);
        wire.pop();
        assert!(matches!(
            read_frame(&mut Cursor::new(wire), &key(), &mut 0),
            Err(ProtoError::Io(_))
        ));
    }

    #[test]
    fn exhausted_counter_is_an_error() {
        let mut c = u64::MAX;
        assert!(matches!(
            write_frame(&mut Vec::new(), &key(), &mut c, &Msg::Bye),
            Err(ProtoError::NonceExhausted)
        ));
    }
}
