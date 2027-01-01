use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ring::aead::LessSafeKey;

use crate::crypto::{
    self, CONFIRM_LEN, Cipher, LABEL_CLIENT, LABEL_SERVER, PAKE1_LEN, PAKE2_LEN, PakeClient,
    PakeContext, RANDOM_LEN, SessionKeys, TAG_LEN,
};
use crate::error::ProtoError;
use crate::identity::{BINDING_LEN, Fingerprint, Identity, PUBLIC_LEN, SIGNATURE_LEN, ServerKey};
use crate::input::{InputPeer, InputReader, InputSender};
use crate::motion::{MotionKey, MotionReceiver, MotionSender};
use crate::msg::Msg;
use crate::sock::{self, PrivateClone};
use crate::{MAX_FRAME_LEN, PROTOCOL_VERSION};

const MAGIC: [u8; 4] = *b"FLOE";
const FILES_MAGIC: [u8; 4] = *b"FLOF";
const HELLO_LEN: usize = MAGIC.len() + 2 + RANDOM_LEN;
/// Stands in place of the last eight bytes of a hello's random and says that
/// AES-GCM may be used: the client's that it can, the server's, only in answer
/// to that, that it is. A Floe that does not know it reads random bytes, and
/// its own hold this by chance once in 2^64 connections. The other 24 bytes
/// keep the hellos from ever coming twice. Whoever changes it on the way makes
/// the confirm values fail, as they cover the hellos.
const AES_MARK: [u8; 8] = *b"\xf1oe-aes\x01";
/// Stands in place of eight other bytes of a server's hello random and says
/// that it takes an input helper's proof ([`Conn::helper_proof`]). A client
/// that does not know it reads random bytes; a server from before 0.5.0 holds
/// it by chance once in 2^64 connections. Sixteen bytes are random still.
const PROOF_MARK: [u8; 8] = *b"\xf1oe-prf\x01";
/// Where it is.
const PROOF_AT: usize = RANDOM_LEN - AES_MARK.len() - PROOF_MARK.len();
/// Put before the transcript for the value an input helper's proof is of
/// ([`Conn::binding`]).
const BIND_LABEL: &[u8] = b"floe v8 helper proof binding\0";
const PEEK_PAUSE: Duration = Duration::from_millis(10);
/// The handshake's last flight: the server's key and its signature over the
/// transcript, sealed with the session's identity key.
const IDENTITY_LEN: usize = PUBLIC_LEN + SIGNATURE_LEN + TAG_LEN;
/// Put before the transcript the server signs, so the signature is good for
/// nothing else.
const SIGN_LABEL: &[u8] = b"floe v7 server identity\0";

/// What a TCP connection to the server port carries. The first four bytes of
/// the handshake tell it: `FLOE` for the control channel, `FLOF` for a file
/// channel. They name both sides in the PAKE and are part of its transcript,
/// so a connection cannot be passed off as the other kind.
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

    /// The names the client and the server go by in the PAKE.
    fn pake_ids(self) -> (&'static str, &'static str) {
        match self {
            Channel::Control => ("FLOE client", "FLOE server"),
            Channel::Files => ("FLOF client", "FLOF server"),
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
    input_tx: MotionKey,
    input_rx: MotionKey,
    cipher: Cipher,
    server_key: Option<ServerKey>,
    /// See [`Conn::binding`].
    binding: [u8; CONFIRM_LEN],
    /// The server's hello said that it takes an input helper's proof.
    takes_proof: bool,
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
    /// Nanoseconds after `base`.
    at_ns: Arc<AtomicU64>,
}

impl Default for LastHeard {
    fn default() -> Self {
        Self::new()
    }
}

impl LastHeard {
    pub fn new() -> Self {
        LastHeard {
            base: Instant::now(),
            at_ns: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Something came from the peer now.
    pub fn touch(&self) {
        let ns = self.base.elapsed().as_nanos() as u64;
        self.at_ns.store(ns, Ordering::Relaxed);
    }

    /// How long ago bytes last came; counted from the end of the handshake
    /// until the first do.
    pub fn since(&self) -> Duration {
        let at = Duration::from_nanos(self.at_ns.load(Ordering::Relaxed));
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

/// The random of a hello, with [`AES_MARK`] in it if `aes`.
fn hello_random(aes: bool) -> Result<[u8; RANDOM_LEN], ProtoError> {
    let mut random = crypto::random()?;
    if aes {
        random[RANDOM_LEN - AES_MARK.len()..].copy_from_slice(&AES_MARK);
    }
    Ok(random)
}

fn marked(random: &[u8]) -> bool {
    random.ends_with(&AES_MARK)
}

/// The cipher the two hellos agree on.
fn agreed(client_random: &[u8; RANDOM_LEN], server_random: &[u8; RANDOM_LEN]) -> Cipher {
    if marked(client_random) && marked(server_random) {
        Cipher::Aes256Gcm
    } else {
        Cipher::ChaCha20Poly1305
    }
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

fn hellos(client_hello: &[u8; HELLO_LEN], server_hello: &[u8; HELLO_LEN]) -> [u8; HELLO_LEN * 2] {
    let mut t = [0u8; HELLO_LEN * 2];
    t[..HELLO_LEN].copy_from_slice(client_hello);
    t[HELLO_LEN..].copy_from_slice(server_hello);
    t
}

/// Everything sent before the confirm values, in the order it was sent.
fn transcript(
    hellos: &[u8; HELLO_LEN * 2],
    pake1: &[u8; PAKE1_LEN],
    pake2: &[u8; PAKE2_LEN],
) -> Vec<u8> {
    let mut t = Vec::with_capacity(hellos.len() + PAKE1_LEN + PAKE2_LEN);
    t.extend_from_slice(hellos);
    t.extend_from_slice(pake1);
    t.extend_from_slice(pake2);
    t
}

/// What the server signs: the label and the transcript. The transcript
/// holds both PAKE points, so a signature made in one connection does not
/// fit another, not even one relayed by someone who holds the secret.
fn to_sign(t: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(SIGN_LABEL.len() + t.len());
    m.extend_from_slice(SIGN_LABEL);
    m.extend_from_slice(t);
    m
}

/// The server's last flight.
fn identity_flight(
    keys: &SessionKeys,
    identity: &Identity,
    t: &[u8],
) -> Result<Vec<u8>, ProtoError> {
    let mut out = Vec::with_capacity(IDENTITY_LEN);
    out.extend_from_slice(identity.key().bytes());
    out.extend_from_slice(&identity.sign(&to_sign(t)));
    crypto::seal(&keys.identity, 0, &[], &mut out, 0)?;
    Ok(out)
}

/// The server's key from its last flight, once its signature checks out.
fn read_identity_flight(
    keys: &SessionKeys,
    t: &[u8],
    flight: &mut [u8; IDENTITY_LEN],
) -> Result<ServerKey, ProtoError> {
    let plain = crypto::open(&keys.identity, 0, &[], flight)?;
    let (key, signature) = plain.split_at(PUBLIC_LEN);
    let key = ServerKey::from_bytes(key.try_into().map_err(|_| ProtoError::Truncated)?);
    if !key.verifies(&to_sign(t), signature) {
        return Err(ProtoError::BadSignature);
    }
    Ok(key)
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
    let mut buf = vec![0u8; wire_len(len)?];
    r.read_exact(&mut buf)?;
    open_frame(&mut buf, key, counter)
}

/// The length of a frame, from the four bytes in front of it.
fn wire_len(len: [u8; 4]) -> Result<usize, ProtoError> {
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
    Ok(len)
}

fn open_frame(buf: &mut [u8], key: &LessSafeKey, counter: &mut u64) -> Result<Msg, ProtoError> {
    let plain = crypto::open(key, next_counter(counter)?, &[], buf)?;
    Msg::decode(plain)
}

impl Conn {
    /// Runs the client side of the handshake on a connected stream. The
    /// server must prove it holds the key `expect` names
    /// ([`ProtoError::ServerChanged`] if not); with `None` any key it proves
    /// it holds is taken, and [`Conn::server_key`] tells which.
    pub fn client(
        stream: TcpStream,
        secret: &str,
        expect: Option<&Fingerprint>,
    ) -> Result<Conn, ProtoError> {
        Conn::client_for(stream, secret, expect, Channel::Control)
    }

    /// Runs the server side of the handshake on an accepted stream, signing
    /// it with `identity`.
    pub fn server(
        stream: TcpStream,
        secret: &str,
        identity: &Identity,
    ) -> Result<Conn, ProtoError> {
        Conn::server_for(stream, secret, identity, Channel::Control)
    }

    /// [`Conn::client`] for a connection that carries `channel`.
    pub fn client_for(
        stream: TcpStream,
        secret: &str,
        expect: Option<&Fingerprint>,
        channel: Channel,
    ) -> Result<Conn, ProtoError> {
        Conn::client_with(stream, secret, expect, channel, crypto::has_aes())
    }

    /// [`Conn::client_for`] offering AES-GCM if `aes`.
    fn client_with(
        stream: TcpStream,
        secret: &str,
        expect: Option<&Fingerprint>,
        channel: Channel,
        aes: bool,
    ) -> Result<Conn, ProtoError> {
        let magic = channel.magic();
        if secret.is_empty() {
            return Err(ProtoError::EmptySecret);
        }
        let mut stream = stream;
        stream.set_nodelay(true)?;
        let client_random = hello_random(aes)?;
        let client_hello = hello_bytes(magic, &client_random);
        stream.write_all(&client_hello)?;

        let mut server_hello = [0u8; HELLO_LEN];
        stream.read_exact(&mut server_hello)?;
        let server_random = parse_hello(magic, &server_hello)?;

        let hellos = hellos(&client_hello, &server_hello);
        let (client_id, server_id) = channel.pake_ids();
        let ctx = PakeContext {
            client_id,
            server_id,
            transcript: &hellos,
        };
        let (pake, pake1) = PakeClient::start(secret, &ctx)?;
        stream.write_all(&pake1)?;

        let mut reply = [0u8; PAKE2_LEN + CONFIRM_LEN];
        stream.read_exact(&mut reply)?;
        let mut pake2 = [0u8; PAKE2_LEN];
        pake2.copy_from_slice(&reply[..PAKE2_LEN]);
        let server_confirm = &reply[PAKE2_LEN..];

        let shared = pake.finish(&pake2)?;
        let cipher = agreed(&client_random, &server_random);
        let keys = SessionKeys::derive(cipher, &shared, &client_random, &server_random);
        let t = transcript(&hellos, &pake1, &pake2);
        // Sent before the server's value is checked so that a server with
        // another secret reports the mismatch too. It gives nothing to check a
        // guessed secret against offline: its key comes out of the PAKE.
        stream.write_all(&keys.confirm(LABEL_CLIENT, &t))?;
        if !keys.verify_confirm(LABEL_SERVER, &t, server_confirm) {
            return Err(ProtoError::SecretMismatch);
        }
        let mut flight = [0u8; IDENTITY_LEN];
        stream.read_exact(&mut flight)?;
        let server_key = read_identity_flight(&keys, &t, &mut flight)?;
        let binding = keys.confirm(BIND_LABEL, &t);
        let got = server_key.fingerprint();
        if let Some(&expected) = expect
            && got != expected
        {
            return Err(ProtoError::ServerChanged { expected, got });
        }
        let mut conn = Conn::new(
            stream,
            keys.tcp_s2c,
            keys.tcp_c2s,
            keys.udp_c2s,
            keys.udp_s2c,
            (keys.input_c2s, keys.input_s2c),
            cipher,
        )?;
        conn.server_key = Some(server_key);
        conn.binding = binding;
        conn.takes_proof = server_random[PROOF_AT..][..PROOF_MARK.len()] == PROOF_MARK;
        Ok(conn)
    }

    /// [`Conn::server`] for a connection that carries `channel`; a client
    /// that opened another kind gets [`ProtoError::BadMagic`].
    pub fn server_for(
        stream: TcpStream,
        secret: &str,
        identity: &Identity,
        channel: Channel,
    ) -> Result<Conn, ProtoError> {
        Conn::server_with(stream, secret, channel, crypto::has_aes(), |keys, t| {
            identity_flight(keys, identity, t)
        })
    }

    /// [`Conn::server_for`] taking AES-GCM when the client offers it if `aes`,
    /// with `last` making the last flight from the session keys and the
    /// transcript.
    fn server_with(
        stream: TcpStream,
        secret: &str,
        channel: Channel,
        aes: bool,
        last: impl FnOnce(&SessionKeys, &[u8]) -> Result<Vec<u8>, ProtoError>,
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
        let mut server_random = hello_random(aes && marked(&client_hello))?;
        if channel == Channel::Control {
            server_random[PROOF_AT..][..PROOF_MARK.len()].copy_from_slice(&PROOF_MARK);
        }
        let server_hello = hello_bytes(magic, &server_random);
        // Sent before the version is checked so that a client of another
        // version can tell the user which one this server speaks.
        stream.write_all(&server_hello)?;
        let client_random = parse_hello(magic, &client_hello)?;

        let hellos = hellos(&client_hello, &server_hello);
        let (client_id, server_id) = channel.pake_ids();
        let ctx = PakeContext {
            client_id,
            server_id,
            transcript: &hellos,
        };
        let mut pake1 = [0u8; PAKE1_LEN];
        stream.read_exact(&mut pake1)?;
        let (shared, pake2) = crypto::pake_answer(secret, &ctx, &pake1)?;
        let cipher = agreed(&client_random, &server_random);
        let keys = SessionKeys::derive(cipher, &shared, &client_random, &server_random);
        let t = transcript(&hellos, &pake1, &pake2);
        let mut out = [0u8; PAKE2_LEN + CONFIRM_LEN];
        out[..PAKE2_LEN].copy_from_slice(&pake2);
        out[PAKE2_LEN..].copy_from_slice(&keys.confirm(LABEL_SERVER, &t));
        stream.write_all(&out)?;

        let mut client_confirm = [0u8; CONFIRM_LEN];
        stream.read_exact(&mut client_confirm)?;
        if !keys.verify_confirm(LABEL_CLIENT, &t, &client_confirm) {
            return Err(ProtoError::SecretMismatch);
        }
        // Only to a client that proved it holds the secret: no one else
        // learns which key this server has.
        stream.write_all(&last(&keys, &t)?)?;
        let binding = keys.confirm(BIND_LABEL, &t);
        let mut conn = Conn::new(
            stream,
            keys.tcp_c2s,
            keys.tcp_s2c,
            keys.udp_s2c,
            keys.udp_c2s,
            (keys.input_s2c, keys.input_c2s),
            cipher,
        )?;
        conn.binding = binding;
        Ok(conn)
    }

    fn new(
        stream: TcpStream,
        rx: LessSafeKey,
        tx: LessSafeKey,
        udp_tx: LessSafeKey,
        udp_rx: LessSafeKey,
        (input_tx, input_rx): (LessSafeKey, LessSafeKey),
        cipher: Cipher,
    ) -> Result<Conn, ProtoError> {
        let read_half = stream.try_clone_private()?;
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
            input_tx: MotionKey::new(input_tx),
            input_rx: MotionKey::new(input_rx),
            cipher,
            server_key: None,
            binding: [0; CONFIRM_LEN],
            takes_proof: false,
        })
    }

    /// A value both ends of this connection have and nobody else: made of
    /// its handshake with the session's keys. What is signed with it
    /// ([`Conn::helper_proof`]) is good for this connection alone.
    pub fn binding(&self) -> [u8; BINDING_LEN] {
        self.binding
    }

    /// The client's side: whether the server takes an input helper's proof,
    /// `HelperNote::Own` and `HelperNote::Leaves`, and answers with
    /// `HelperNote::Proven`. One from before 0.5.0 does not know them.
    pub fn takes_helper_proof(&self) -> bool {
        self.takes_proof
    }

    /// What the input helper of client `name` sends right after its `Hello`
    /// to a server that takes it: proof that it holds the key `helper`, which
    /// the programs of the client's user cannot read.
    pub fn helper_proof(&self, helper: &Identity, name: &str) -> Msg {
        let proof = helper.prove_helper(&self.binding, name);
        Msg::Helper(crate::HelperNote::Proof {
            key: proof.key,
            sig: proof.sig,
        })
    }

    /// What this connection is encrypted with, its motion datagrams too.
    pub fn cipher(&self) -> Cipher {
        self.cipher
    }

    /// The client's side: the key the server proved it holds. `None` on the
    /// server's side.
    pub fn server_key(&self) -> Option<ServerKey> {
        self.server_key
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

    /// Another handle of the socket this connection goes through, to shut it
    /// down from elsewhere. It is copied from the handle the handshake went
    /// through: on Windows a copy made right after `connect` now and then
    /// comes out not connected (`WSAENOTCONN` on every call), and a shutdown
    /// through it never reaches the peer.
    pub fn try_clone_socket(&self) -> io::Result<TcpStream> {
        self.writer.stream.try_clone_private()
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

    /// The server's side of the control messages in datagrams (see
    /// [`crate::input`]): what sends them on `socket`, from the local address
    /// `from`, and where a client says that it takes them, in datagrams of
    /// [`Conn::input_rx_key`].
    pub fn input_sender(&self, socket: UdpSocket, from: IpAddr) -> (InputSender, Arc<InputPeer>) {
        let nobody = SocketAddr::new(from, 0);
        let mut way = MotionSender::new(socket, nobody, self.input_tx.clone());
        way.set_source(from);
        let peer: Arc<InputPeer> = Arc::default();
        let sender = InputSender::new(way, self.input_tx.clone(), peer.clone());
        (sender, peer)
    }

    /// Key for what the client says of the control messages in datagrams.
    pub fn input_rx_key(&self) -> MotionKey {
        self.input_rx.clone()
    }

    /// Splits into halves that can be moved to separate threads.
    pub fn split(self) -> (ConnReader, ConnWriter) {
        (self.reader, self.writer)
    }

    /// [`Conn::split`] on the client, with `Welcome` read and nothing after
    /// it: the reading half also takes the control messages that come to
    /// `socket` in datagrams of the server, at `server` (see
    /// [`crate::input`]).
    pub fn split_with_input(
        self,
        socket: UdpSocket,
        server: SocketAddr,
    ) -> io::Result<(InputReader, ConnWriter)> {
        let sender = MotionSender::new(socket.try_clone_private()?, server, self.input_tx);
        let reader = InputReader::new(self.reader, socket, self.input_rx, sender)?;
        Ok((reader, self.writer))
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

    /// The length of the frame `read` starts with, what is behind its four
    /// bytes of length; `None` while these are not all there.
    pub(crate) fn frame_len(read: &[u8]) -> Result<Option<usize>, ProtoError> {
        read.first_chunk().map(|len| wire_len(*len)).transpose()
    }

    /// Opens the next frame, all of `frame`, as [`ConnReader::recv`] does.
    pub(crate) fn open(&mut self, frame: &mut [u8]) -> Result<Msg, ProtoError> {
        let r = open_frame(frame, &self.key, &mut self.counter);
        if matches!(r, Err(ProtoError::Decrypt)) {
            let _ = self.stream.get_ref().stream.shutdown(Shutdown::Both);
        }
        r
    }

    /// Whether [`ConnReader::read_some`] has bytes without the socket.
    pub(crate) fn has_read(&self) -> bool {
        !self.stream.buffer().is_empty()
    }

    /// Reads what there is, once.
    pub(crate) fn read_some(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }

    pub(crate) fn socket(&self) -> &TcpStream {
        &self.stream.get_ref().stream
    }

    /// Sets the read timeout of the socket handle this half reads from (see
    /// [`Conn::set_read_timeout`]). A `recv` that times out leaves the channel
    /// unusable.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), ProtoError> {
        self.stream.get_ref().stream.set_read_timeout(timeout)?;
        Ok(())
    }

    /// The socket this half reads from (Windows): a read blocked in it is
    /// cancelled through this very handle (`CancelIoEx`), as a shutdown
    /// from another handle does not end it there.
    #[cfg(windows)]
    pub fn raw_socket(&self) -> std::os::windows::io::RawSocket {
        use std::os::windows::io::AsRawSocket;
        self.stream.get_ref().stream.as_raw_socket()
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

    /// What this half sent that is still on its way (see [`sock::backlog`]).
    pub fn backlog(&self) -> io::Result<sock::Backlog> {
        sock::backlog(&self.stream)
    }

    /// Shuts the socket down in both directions, which also wakes a blocked `recv`.
    pub fn shutdown(&self) -> Result<(), ProtoError> {
        Ok(self.stream.shutdown(Shutdown::Both)?)
    }
}

/// The two halves of a control channel that writes to `write` and reads from
/// `read`, for a test that stands between the two.
#[cfg(test)]
pub(crate) fn halves(read: TcpStream, write: TcpStream) -> (ConnReader, ConnWriter) {
    let key = || crypto::aead_key(Cipher::ChaCha20Poly1305, &[7; 32]);
    let reader = ConnReader {
        stream: BufReader::new(Heard {
            stream: read,
            last: LastHeard::new(),
        }),
        key: key(),
        counter: 0,
    };
    let writer = ConnWriter {
        stream: write,
        key: key(),
        counter: 0,
    };
    (reader, writer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motion::{MotionDrop, MotionFilter};
    use ring::{hkdf, hmac};
    use std::io::Cursor;
    use std::net::TcpListener;

    fn key() -> LessSafeKey {
        crypto::aead_key(Cipher::ChaCha20Poly1305, &[7; 32])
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

    const SECS5: Option<Duration> = Some(Duration::from_secs(5));

    /// The handshake flights in order: whether the client sends it, and its length.
    const FLIGHTS: [(bool, usize); 6] = [
        (true, HELLO_LEN),
        (false, HELLO_LEN),
        (true, PAKE1_LEN),
        (false, PAKE2_LEN + CONFIRM_LEN),
        (true, CONFIRM_LEN),
        (false, IDENTITY_LEN),
    ];

    type Ends = (Result<Conn, ProtoError>, Result<Conn, ProtoError>);

    fn identity() -> Arc<Identity> {
        Arc::new(Identity::generate().unwrap())
    }

    fn pair(client_secret: &'static str, server_secret: &'static str, channel: Channel) -> Ends {
        pair_as(client_secret, server_secret, channel, identity(), None)
    }

    /// A handshake with a server that holds `id`, the client expecting `expect`.
    fn pair_as(
        client_secret: &'static str,
        server_secret: &'static str,
        channel: Channel,
        id: Arc<Identity>,
        expect: Option<Fingerprint>,
    ) -> Ends {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            s.set_read_timeout(SECS5).unwrap();
            Conn::server_for(s, server_secret, &id, channel)
        });
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(SECS5).unwrap();
        let client = Conn::client_for(s, client_secret, expect.as_ref(), channel);
        (client, server.join().unwrap())
    }

    /// Runs a handshake through a relay that records each flight and lets
    /// `tamper` change it (given the flights already passed) before passing it on.
    fn relay(
        client_secret: &'static str,
        server_secret: &'static str,
        channels: (Channel, Channel),
        tamper: impl Fn(&[Vec<u8>], &mut Vec<u8>),
    ) -> (Ends, Vec<Vec<u8>>) {
        let to_server = TcpListener::bind("127.0.0.1:0").unwrap();
        let to_relay = TcpListener::bind("127.0.0.1:0").unwrap();
        let (server_addr, relay_addr) = (
            to_server.local_addr().unwrap(),
            to_relay.local_addr().unwrap(),
        );
        let server = thread::spawn(move || {
            let (s, _) = to_server.accept().unwrap();
            s.set_read_timeout(SECS5).unwrap();
            Conn::server_for(s, server_secret, &identity(), channels.1)
        });
        let client = thread::spawn(move || {
            let s = TcpStream::connect(relay_addr).unwrap();
            s.set_read_timeout(SECS5).unwrap();
            Conn::client_for(s, client_secret, None, channels.0)
        });
        let (mut cs, _) = to_relay.accept().unwrap();
        let mut ss = TcpStream::connect(server_addr).unwrap();
        cs.set_read_timeout(SECS5).unwrap();
        ss.set_read_timeout(SECS5).unwrap();
        let mut flights = Vec::new();
        for (from_client, len) in FLIGHTS {
            let (src, dst) = if from_client {
                (&mut cs, &mut ss)
            } else {
                (&mut ss, &mut cs)
            };
            let mut buf = vec![0u8; len];
            if src.read_exact(&mut buf).is_err() {
                break;
            }
            tamper(&flights, &mut buf);
            let _ = dst.write_all(&buf);
            flights.push(buf);
        }
        drop((cs, ss));
        ((client.join().unwrap(), server.join().unwrap()), flights)
    }

    fn untouched(_: &[Vec<u8>], _: &mut Vec<u8>) {}

    fn both_mismatch((client, server): &Ends) -> bool {
        matches!(client, Err(ProtoError::SecretMismatch))
            && matches!(server, Err(ProtoError::SecretMismatch))
    }

    fn arr<const N: usize>(b: &[u8]) -> [u8; N] {
        b.try_into().unwrap()
    }

    #[test]
    fn handshake_round_trip_on_both_channels() {
        for channel in [Channel::Control, Channel::Files] {
            let (client, server) = pair("pw", "pw", channel);
            let (mut client, mut server) = (client.unwrap(), server.unwrap());
            client.send(&Msg::Ping { t_us: 1 }).unwrap();
            assert_eq!(server.recv().unwrap(), Msg::Ping { t_us: 1 });
            server.send(&Msg::Leave).unwrap();
            assert_eq!(client.recv().unwrap(), Msg::Leave);
        }
    }

    #[test]
    fn a_helpers_proof_is_of_one_connection_and_told_only_to_a_server_that_takes_it() {
        use crate::{HelperNote, HelperProof};
        let helper = Identity::generate().unwrap();
        let (client, server) = pair("pw", "pw", Channel::Control);
        let (mut client, mut server) = (client.unwrap(), server.unwrap());
        assert!(client.takes_helper_proof());
        assert_eq!(client.binding(), server.binding());
        assert_ne!(client.binding(), [0; BINDING_LEN]);
        client.send(&client.helper_proof(&helper, "Desk")).unwrap();
        let Msg::Helper(HelperNote::Proof { key, sig }) = server.recv().unwrap() else {
            panic!("no proof");
        };
        let proof = HelperProof { key, sig };
        assert_eq!(
            proof.proves(&server.binding(), "Desk"),
            Some(helper.fingerprint())
        );
        // Sent again on another connection of the same secret, it proves
        // nothing there: that is what a program of the user could do.
        let (other, other_server) = pair("pw", "pw", Channel::Control);
        let (other, other_server) = (other.unwrap(), other_server.unwrap());
        assert_ne!(other.binding(), client.binding());
        assert_eq!(proof.proves(&other_server.binding(), "Desk"), None);
        // A file channel is not asked for one.
        let (files, _) = pair("pw", "pw", Channel::Files);
        assert!(!files.unwrap().takes_helper_proof());
    }

    #[test]
    fn a_server_from_before_the_proof_is_not_told_of_it() {
        // Its hello's random is all random.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let id = Identity::generate().unwrap();
            let mut conn = Conn::server(stream, "pw", &id).unwrap();
            conn.takes_proof = false;
            conn
        });
        let client = Conn::client(TcpStream::connect(addr).unwrap(), "pw", None).unwrap();
        let _server = server.join().unwrap();
        assert!(client.takes_helper_proof(), "this one's does say so");
        let mut random = crypto::random().unwrap();
        random[RANDOM_LEN - AES_MARK.len()..].copy_from_slice(&AES_MARK);
        assert_ne!(random[PROOF_AT..][..PROOF_MARK.len()], PROOF_MARK);
        assert_eq!(hello_random(true).unwrap()[PROOF_AT..].len(), 16);
    }

    #[test]
    fn udp_motion_keys_match_by_direction() {
        let (client, server) = pair("pw", "pw", Channel::Control);
        let (client, server) = (client.unwrap(), server.unwrap());
        let packet = server.udp_tx_key().seal(0, 1, 2, 3);
        let m = MotionFilter::new(client.udp_rx_key())
            .open(&packet)
            .unwrap();
        assert_eq!((m.x, m.y), (2, 3));
        let packet = client.udp_tx_key().seal(0, 1, 4, 5);
        let m = MotionFilter::new(server.udp_rx_key())
            .open(&packet)
            .unwrap();
        assert_eq!((m.x, m.y), (4, 5));
        // A side cannot open what it sent itself.
        assert_eq!(
            MotionFilter::new(client.udp_rx_key()).open(&packet),
            Err(MotionDrop::BadTag)
        );
    }

    #[test]
    fn wrong_secret_fails_on_both_sides_alike() {
        for (c, s) in [("secret-a", "secret-b"), ("secret-b", "secret-a")] {
            let (ends, flights) = relay(c, s, (Channel::Control, Channel::Control), untouched);
            assert!(both_mismatch(&ends));
            // Every flight up to the confirms went, at its usual length:
            // neither side stops early or tells whose secret is the odd one
            // out. The server's key goes to no one who failed.
            let lens: Vec<usize> = flights.iter().map(Vec::len).collect();
            assert_eq!(lens, FLIGHTS.map(|f| f.1)[..FLIGHTS.len() - 1]);
        }
    }

    /// Records a good handshake's flights.
    fn recorded() -> Vec<Vec<u8>> {
        let ((client, server), flights) =
            relay("pw", "pw", (Channel::Control, Channel::Control), untouched);
        assert!(client.is_ok() && server.is_ok());
        assert_eq!(flights.len(), FLIGHTS.len());
        flights
    }

    #[test]
    fn replayed_flights_fail() {
        let old = recorded();

        // The client's flights sent again to a server that knows the secret.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            s.set_read_timeout(SECS5).unwrap();
            Conn::server(s, "pw", &identity())
        });
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(SECS5).unwrap();
        let mut reply = [0u8; HELLO_LEN + PAKE2_LEN + CONFIRM_LEN];
        s.write_all(&old[0]).unwrap();
        s.read_exact(&mut reply[..HELLO_LEN]).unwrap();
        s.write_all(&old[2]).unwrap();
        s.read_exact(&mut reply[HELLO_LEN..]).unwrap();
        s.write_all(&old[4]).unwrap();
        assert!(matches!(
            server.join().unwrap(),
            Err(ProtoError::SecretMismatch)
        ));

        // The server's flights sent again to a client that knows the secret.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fake = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(SECS5).unwrap();
            let mut buf = [0u8; HELLO_LEN + PAKE1_LEN];
            s.read_exact(&mut buf[..HELLO_LEN]).unwrap();
            s.write_all(&old[1]).unwrap();
            s.read_exact(&mut buf[HELLO_LEN..]).unwrap();
            s.write_all(&old[3]).unwrap();
            let mut confirm = [0u8; CONFIRM_LEN];
            let _ = s.read_exact(&mut confirm);
        });
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(SECS5).unwrap();
        assert!(matches!(
            Conn::client(s, "pw", None),
            Err(ProtoError::SecretMismatch)
        ));
        fake.join().unwrap();
    }

    #[test]
    fn reflected_messages_fail() {
        // The server's own confirm handed back to it as the client's. The
        // client then waits for the server's key, which does not come.
        let (ends, _) = relay(
            "pw",
            "pw",
            (Channel::Control, Channel::Control),
            |prev, buf| {
                if prev.len() == 4 {
                    buf.copy_from_slice(&prev[3][PAKE2_LEN..]);
                }
            },
        );
        assert!(matches!(ends.0, Err(ProtoError::Io(_))));
        assert!(matches!(ends.1, Err(ProtoError::SecretMismatch)));

        // The client's own PAKE point handed back to it as the server's.
        let (ends, _) = relay(
            "pw",
            "pw",
            (Channel::Control, Channel::Control),
            |prev, buf| {
                if prev.len() == 3 {
                    buf[..PAKE2_LEN].copy_from_slice(&prev[2][PAKE1_LEN - PAKE2_LEN..]);
                }
            },
        );
        assert!(both_mismatch(&ends));

        // The client's hello handed back to it as the server's.
        let (ends, _) = relay(
            "pw",
            "pw",
            (Channel::Control, Channel::Control),
            |prev, buf| {
                if prev.len() == 1 {
                    buf.copy_from_slice(&prev[0]);
                }
            },
        );
        assert!(both_mismatch(&ends));
    }

    #[test]
    fn a_file_channel_relabelled_as_control_fails() {
        // Each side sees the magic it expects, but they ran on different channels.
        let (ends, _) = relay(
            "pw",
            "pw",
            (Channel::Files, Channel::Control),
            |prev, buf| match prev.len() {
                0 => buf[..4].copy_from_slice(&MAGIC),
                1 => buf[..4].copy_from_slice(&FILES_MAGIC),
                _ => {}
            },
        );
        assert!(both_mismatch(&ends));
    }

    /// What protocol version 4 did: keys straight from the secret, so a
    /// recorded server confirm could be checked against each guess offline.
    fn v4_offline_check(guess: &str, hellos: &[u8], server_confirm: &[u8]) -> bool {
        let mut salt = [0u8; RANDOM_LEN * 2];
        salt[..RANDOM_LEN].copy_from_slice(&hellos[6..HELLO_LEN]);
        salt[RANDOM_LEN..].copy_from_slice(&hellos[HELLO_LEN + 6..]);
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(guess.as_bytes());
        let key: hmac::Key = prk
            .expand(&[b"floe v1 confirm"], hmac::HMAC_SHA256)
            .unwrap()
            .into();
        let mut data = LABEL_SERVER.to_vec();
        data.extend_from_slice(hellos);
        hmac::verify(&key, &data, server_confirm).is_ok()
    }

    #[test]
    fn a_recorded_handshake_gives_no_offline_check() {
        let flights = recorded();
        let (client_hello, server_hello) = (&flights[0], &flights[1]);
        let pake1: [u8; PAKE1_LEN] = arr(&flights[2]);
        let pake2: [u8; PAKE2_LEN] = arr(&flights[3][..PAKE2_LEN]);
        let (server_confirm, client_confirm) = (&flights[3][PAKE2_LEN..], &flights[4]);

        // The hellos carry no secret: magic, version and a random.
        let mut version = b"FLOE".to_vec();
        version.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
        assert_eq!(client_hello[..6], version[..]);
        assert_eq!(server_hello[..6], version[..]);

        // An attacker who recorded this and holds the right secret as a guess
        // still cannot recreate a value to compare: everything below uses
        // only the recording and the guess, and none of it matches.
        let guess = "pw";
        let hellos = hellos(&arr(client_hello), &arr(server_hello));
        let t = transcript(&hellos, &pake1, &pake2);
        let randoms = (arr(&hellos[6..HELLO_LEN]), arr(&hellos[HELLO_LEN + 6..]));
        assert!(!v4_offline_check(guess, &hellos, server_confirm));

        let ctx = PakeContext {
            client_id: "FLOE client",
            server_id: "FLOE server",
            transcript: &hellos,
        };
        // Answering the recorded pake1 as the server would.
        let (shared, _) = crypto::pake_answer(guess, &ctx, &pake1).unwrap();
        let cipher = agreed(&randoms.0, &randoms.1);
        let keys = SessionKeys::derive(cipher, &shared, &randoms.0, &randoms.1);
        assert!(!keys.verify_confirm(LABEL_SERVER, &t, server_confirm));
        assert!(!keys.verify_confirm(LABEL_CLIENT, &t, client_confirm));
        // Finishing the recorded pake2 as the client would.
        let (pake, _) = PakeClient::start(guess, &ctx).unwrap();
        let shared = pake.finish(&pake2).unwrap();
        let keys = SessionKeys::derive(cipher, &shared, &randoms.0, &randoms.1);
        assert!(!keys.verify_confirm(LABEL_SERVER, &t, server_confirm));
        assert!(!keys.verify_confirm(LABEL_CLIENT, &t, client_confirm));
        // The points are valid group elements under any guess, so their
        // encoding rules no secret out either.
        for wrong in ["pw2", "x"] {
            assert!(crypto::pake_answer(wrong, &ctx, &pake1).is_ok());
            let (pake, _) = PakeClient::start(wrong, &ctx).unwrap();
            assert!(pake.finish(&pake2).is_ok());
        }
    }

    /// A connection whose sides have the AES instructions as told.
    fn pair_with(channel: Channel, client_aes: bool, server_aes: bool) -> (Conn, Conn) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            s.set_read_timeout(SECS5).unwrap();
            let id = identity();
            Conn::server_with(s, "pw", channel, server_aes, |keys, t| {
                identity_flight(keys, &id, t)
            })
        });
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(SECS5).unwrap();
        let client = Conn::client_with(s, "pw", None, channel, client_aes).unwrap();
        (client, server.join().unwrap().unwrap())
    }

    #[test]
    fn aes_is_used_only_where_both_sides_have_it() {
        for channel in [Channel::Control, Channel::Files] {
            for (c, s) in [(true, true), (true, false), (false, true), (false, false)] {
                let (mut client, mut server) = pair_with(channel, c, s);
                let want = if c && s {
                    Cipher::Aes256Gcm
                } else {
                    Cipher::ChaCha20Poly1305
                };
                assert_eq!((client.cipher(), server.cipher()), (want, want));
                client.send(&Msg::Leave).unwrap();
                assert_eq!(server.recv().unwrap(), Msg::Leave);
                server.send(&Msg::Enter { x: 1, y: 2 }).unwrap();
                assert_eq!(client.recv().unwrap(), Msg::Enter { x: 1, y: 2 });

                let to_client = UdpSocket::bind("127.0.0.1:0").unwrap();
                to_client.set_read_timeout(SECS5).unwrap();
                let addr = to_client.local_addr().unwrap();
                let from_server = UdpSocket::bind("127.0.0.1:0").unwrap();
                let mut tx = server.motion_sender(from_server, addr);
                let mut rx = client.motion_receiver(to_client);
                tx.send(7, 9).unwrap();
                let (got, _) = rx.recv().unwrap();
                assert_eq!((got.x, got.y), (7, 9));
            }
        }
    }

    #[test]
    fn a_mark_changed_on_the_way_fails() {
        let end = HELLO_LEN - AES_MARK.len();
        // Taken out of either hello, to have the weaker choice made, and put
        // in the server's though the client gave none.
        for (flight, mark) in [(0, [0u8; 8]), (1, [0; 8]), (0, AES_MARK), (1, AES_MARK)] {
            let changed = std::cell::Cell::new(false);
            let (ends, _) = relay(
                "pw",
                "pw",
                (Channel::Control, Channel::Control),
                |prev, buf| {
                    if prev.len() == flight && buf[end..] != mark {
                        buf[end..].copy_from_slice(&mark);
                        changed.set(true);
                    }
                },
            );
            if changed.get() {
                assert!(both_mismatch(&ends), "flight {flight}");
            }
        }
    }

    #[test]
    fn the_client_takes_only_the_server_it_expects() {
        let id = identity();
        let fp = id.fingerprint();
        for channel in [Channel::Control, Channel::Files] {
            let (client, server) = pair_as("pw", "pw", channel, id.clone(), Some(fp));
            assert_eq!(client.unwrap().server_key().unwrap().fingerprint(), fp);
            assert!(server.unwrap().server_key().is_none());
        }
        // Expecting none, it takes the key and says which.
        let (client, _) = pair_as("pw", "pw", Channel::Control, id.clone(), None);
        assert_eq!(client.unwrap().server_key().unwrap().fingerprint(), fp);

        // Another computer that holds the same secret, with a key of its own,
        // answers in the server's place.
        let impostor = identity();
        let (client, _) = pair_as("pw", "pw", Channel::Control, impostor.clone(), Some(fp));
        match client {
            Err(ProtoError::ServerChanged { expected, got }) => {
                assert_eq!((expected, got), (fp, impostor.fingerprint()));
            }
            other => panic!("{:?}", other.map(|_| ())),
        }
    }

    /// A server handshake whose last flight carries `key` and `signature`
    /// in place of its own.
    fn forged(key: ServerKey, signature: [u8; SIGNATURE_LEN], expect: Fingerprint) -> ProtoError {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            s.set_read_timeout(SECS5).unwrap();
            Conn::server_with(s, "pw", Channel::Control, true, |keys, _| {
                let mut out = key.bytes().to_vec();
                out.extend_from_slice(&signature);
                crypto::seal(&keys.identity, 0, &[], &mut out, 0)?;
                Ok(out)
            })
        });
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(SECS5).unwrap();
        let client = Conn::client(s, "pw", Some(&expect));
        assert!(server.join().unwrap().is_ok());
        client.err().unwrap()
    }

    #[test]
    fn a_peer_with_the_secret_cannot_use_the_servers_key() {
        let server = identity();
        let fp = server.fingerprint();
        // A signature the server made in another connection (as one relayed
        // from it would be): it covers that connection's PAKE points.
        let other = server.sign(&to_sign(b"another connection's transcript"));
        assert!(matches!(
            forged(server.key(), other, fp),
            ProtoError::BadSignature
        ));
        assert!(matches!(
            forged(server.key(), [0u8; SIGNATURE_LEN], fp),
            ProtoError::BadSignature
        ));
        // Its own signature under the server's key does not check out either.
        let impostor = identity();
        let own = impostor.sign(&to_sign(b"x"));
        assert!(matches!(
            forged(server.key(), own, fp),
            ProtoError::BadSignature
        ));
    }

    #[test]
    fn a_changed_last_flight_fails() {
        let (ends, flights) = relay(
            "pw",
            "pw",
            (Channel::Control, Channel::Control),
            |prev, buf| {
                if prev.len() == 5 {
                    buf[0] ^= 1;
                }
            },
        );
        assert_eq!(flights.len(), FLIGHTS.len());
        assert!(matches!(ends.0, Err(ProtoError::Decrypt)));
        // The server is done by then; the client goes away.
        assert!(ends.1.is_ok());
    }

    #[test]
    fn exhausted_counter_is_an_error() {
        let mut c = u64::MAX;
        assert!(matches!(
            write_frame(&mut Vec::new(), &key(), &mut c, &Msg::Bye),
            Err(ProtoError::NonceExhausted)
        ));
    }

    #[test]
    fn the_silence_since_bytes_came_is_never_more_than_it_was() {
        let heard = LastHeard::new();
        // Late in a millisecond after `base`: the most a whole millisecond
        // would take off when the bytes came.
        while heard.base.elapsed().subsec_micros() % 1000 < 900 {}
        let came = Instant::now();
        heard.touch();
        let silent = heard.since();
        let real = came.elapsed();
        assert!(silent <= real, "{silent:?} > {real:?}");
    }
}
