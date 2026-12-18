use std::io::{BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, UdpSocket};

use ring::aead::LessSafeKey;

use crate::crypto::{
    self, CONFIRM_LEN, LABEL_CLIENT, LABEL_SERVER, RANDOM_LEN, SessionKeys, TAG_LEN,
};
use crate::error::ProtoError;
use crate::motion::{MotionKey, MotionReceiver, MotionSender};
use crate::msg::Msg;
use crate::{MAX_FRAME_LEN, PROTOCOL_VERSION};

const MAGIC: [u8; 4] = *b"JKVM";
const HELLO_LEN: usize = MAGIC.len() + 2 + RANDOM_LEN;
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
    stream: BufReader<TcpStream>,
    key: LessSafeKey,
    counter: u64,
}

/// Sending half of a [`Conn`], for use on its own thread.
pub struct ConnWriter {
    stream: TcpStream,
    key: LessSafeKey,
    counter: u64,
}

fn hello_bytes(random: &[u8; RANDOM_LEN]) -> [u8; HELLO_LEN] {
    let mut out = [0u8; HELLO_LEN];
    out[..4].copy_from_slice(&MAGIC);
    out[4..6].copy_from_slice(&PROTOCOL_VERSION.to_be_bytes());
    out[6..].copy_from_slice(random);
    out
}

fn parse_hello(buf: &[u8; HELLO_LEN]) -> Result<[u8; RANDOM_LEN], ProtoError> {
    if buf[..4] != MAGIC {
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
        if secret.is_empty() {
            return Err(ProtoError::EmptySecret);
        }
        let mut stream = stream;
        stream.set_nodelay(true)?;
        let client_hello = hello_bytes(&crypto::random()?);
        stream.write_all(&client_hello)?;

        let mut server_hello = [0u8; HELLO_LEN];
        stream.read_exact(&mut server_hello)?;
        let server_random = parse_hello(&server_hello)?;
        let mut server_confirm = [0u8; CONFIRM_LEN];
        stream.read_exact(&mut server_confirm)?;

        let client_random = parse_hello(&client_hello)?;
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

    /// Runs the server side of the handshake on an accepted stream.
    pub fn server(stream: TcpStream, secret: &str) -> Result<Conn, ProtoError> {
        if secret.is_empty() {
            return Err(ProtoError::EmptySecret);
        }
        let mut stream = stream;
        stream.set_nodelay(true)?;
        let mut client_hello = [0u8; HELLO_LEN];
        stream.read_exact(&mut client_hello)?;
        if client_hello[..4] != MAGIC {
            return Err(ProtoError::BadMagic);
        }
        let server_hello = hello_bytes(&crypto::random()?);
        let client_random = match parse_hello(&client_hello) {
            Ok(r) => r,
            Err(e) => {
                stream.write_all(&server_hello)?;
                return Err(e);
            }
        };
        let server_random = parse_hello(&server_hello)?;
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
                stream: BufReader::new(read_half),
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
            let _ = self.stream.get_ref().shutdown(Shutdown::Both);
        }
        r
    }
}

impl ConnWriter {
    pub fn send(&mut self, msg: &Msg) -> Result<(), ProtoError> {
        write_frame(&mut self.stream, &self.key, &mut self.counter, msg)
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
