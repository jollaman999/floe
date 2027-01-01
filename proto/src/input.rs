//! The control messages of the server in datagrams beside the control
//! channel, so that a click does not wait for TCP to send a lost segment
//! again, a fifth of a second and more.
//!
//! Every message still goes over TCP. Both sides count them alike
//! ([`is_numbered`]), so the number of one needs no room there. A client that
//! takes the datagrams says so, and where to, in datagrams of its own under
//! this channel's key: no other Floe has it, and a server that does not know
//! it drops them unread. From then on the server puts each message that is
//! short enough ([`InputSender`]) into a datagram too, with those before it
//! the client did not say it has, and sends it again until the client does.
//!
//! The client ([`InputReader`]) takes each message once, from whichever
//! channel brings it first, and only in the order of their numbers. One that
//! goes over TCP alone (a long one) holds up those after it until TCP brings
//! it. So what comes out is what TCP alone would have brought, only sooner.
//!
//! Server to client: `index:u64 | encrypted(first:u64 | entries) | tag`, each
//! entry `len:u16 | message`, numbered from `first` on; an empty one goes over
//! TCP only. A ping or pong ([`InputSender::aside`]) has no number: it goes
//! alone, in place of the message `first`, and on after those before that.
//! `index` counts the datagrams and is the nonce. Client to server: a
//! [`crate::MOTION_PACKET_LEN`] datagram, its two words the number of the
//! first message the client does not have, and above [`NUMBER_BITS`] what it
//! asks ([`InputAcks::ask`]).

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::conn::{ConnReader, LastHeard};
use crate::crypto::{self, TAG_LEN};
use crate::error::ProtoError;
use crate::motion::{Motion, MotionKey, MotionSender};
use crate::msg::{HelperNote, Msg};
use crate::sock;

const INDEX_LEN: usize = 8;
const FIRST_LEN: usize = 8;
const ENTRY_LEN: usize = 2;
/// The longest datagram, which fits in one packet on any network.
const PACKET_MAX: usize = 1200;
/// The longest message that goes in one.
pub(crate) const MSG_MAX: usize = PACKET_MAX - INDEX_LEN - FIRST_LEN - ENTRY_LEN - TAG_LEN;

/// What the client did not say it has goes again this long after the last
/// message, each time. The first is later than the answer on a wired network
/// or a good wireless one; the later ones are for a network gone for a
/// moment. After the last, TCP is left to it.
const RESEND_AFTER: [Duration; 11] = [
    Duration::from_millis(3),
    Duration::from_millis(10),
    Duration::from_millis(20),
    Duration::from_millis(35),
    Duration::from_millis(60),
    Duration::from_millis(100),
    Duration::from_millis(150),
    Duration::from_millis(200),
    Duration::from_millis(300),
    Duration::from_millis(500),
    Duration::from_secs(1),
];

/// Where the client answers sooner, the first goes this long after the
/// message at the earliest, or once its answer is overdue ([`Trip`]): a click
/// whose datagram was lost is then still less than a millisecond late. Not
/// for a message this soon after another, as a wheel turns: the next one's
/// datagram takes it along ([`ALONG`]).
const RESEND_SOON: Duration = Duration::from_micros(800);
const RUN: Duration = Duration::from_millis(2);

/// The most messages kept to send again, and how long: past the last
/// re-send, TCP is ahead.
const KEPT_MOST: usize = 256;
const KEPT_FOR: Duration = Duration::from_secs(2);

/// The most messages before a new one its own datagram takes along: a wheel
/// turns a thousand times a second, and a network gone meanwhile would get
/// all of them with each turn. The re-sends take all.
const ALONG: usize = 16;

/// How far ahead of the next message the client keeps one.
const AHEAD_MOST: u64 = 2 * KEPT_MOST as u64;

/// The most datagrams read before the messages in them go on.
const AT_ONCE: usize = 64;

/// The most pings and pongs kept that wait for messages before them.
const ASIDE_MOST: usize = 16;

/// The bits of the client's datagram that hold the number.
const NUMBER_BITS: u32 = 48;

/// How much is read off the control channel at once.
const READ_LEN: usize = 16 * 1024;

/// Whether `msg` has a number: its place among the others matters. Both sides
/// have to agree, so this is part of the protocol: what a kind says here can
/// not change once released.
pub fn is_numbered(msg: &Msg) -> bool {
    !matches!(
        msg,
        Msg::Ping { .. } | Msg::Pong { .. } | Msg::ClipAck { .. }
    )
}

/// Whether `msg` is worth a datagram of its own. The others only fill their
/// place in that of a later message.
fn is_urgent(msg: &Msg) -> bool {
    !matches!(
        msg,
        Msg::ClipOffer { .. }
            | Msg::ClipPart { .. }
            | Msg::ClipClear { .. }
            | Msg::ClipRequest { .. }
            | Msg::DragExits { .. }
            | Msg::Helper(HelperNote::Rate { .. })
    )
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where a client takes the datagrams, once it said so, and the number of
/// the first message it does not have, with when it first said that.
#[derive(Debug, Default)]
pub struct InputPeer(Mutex<Option<(SocketAddr, u64, Instant)>>);

impl InputPeer {
    /// The client's datagram `m` came from `from`; whether that is new, and
    /// what it asks ([`InputAcks::ask`]).
    pub fn heard(&self, from: SocketAddr, m: &Motion) -> (bool, Option<u16>) {
        let word = u64::from(m.x as u32) << 32 | u64::from(m.y as u32);
        let has = word & ((1 << NUMBER_BITS) - 1);
        let asks = (word >> NUMBER_BITS) as u16;
        let mut p = lock(&self.0);
        let since = p.filter(|(_, had, _)| *had == has).map(|(.., at)| at);
        let was = p.replace((from, has, since.unwrap_or_else(Instant::now)));
        (
            was.is_none_or(|(at, ..)| at != from),
            (asks != 0).then_some(asks),
        )
    }
}

/// How long the client's answers take, as TCP keeps it: the mean, and how far
/// they are off it.
#[derive(Clone, Copy)]
struct Trip(Duration, Duration);

impl Trip {
    /// With an answer that took `d`.
    fn with(trip: Option<Trip>, d: Duration) -> Trip {
        trip.map_or(Trip(d, d / 2), |Trip(mean, off)| {
            Trip((mean * 7 + d) / 8, (off * 3 + mean.abs_diff(d)) / 4)
        })
    }

    /// After which an answer is overdue.
    fn most(self) -> Duration {
        self.0 + 4 * self.1
    }
}

/// A message sent, as the re-sends need it.
struct Kept {
    number: u64,
    at: Instant,
    /// It went in a datagram at once, and the client answers.
    sent: bool,
    /// It went again since: which of them an answer is to is not known.
    again: bool,
    /// `None`: it goes over TCP only.
    bytes: Option<Vec<u8>>,
}

/// The server's side of the datagrams of one connection.
pub struct InputSender {
    way: MotionSender,
    key: MotionKey,
    peer: Arc<InputPeer>,
    /// The number of the next message.
    next: u64,
    /// The number of the next datagram.
    index: u64,
    /// Those the client did not say it has, oldest first.
    kept: VecDeque<Kept>,
    /// When the last message that is urgent went, which of [`RESEND_AFTER`]
    /// comes next and when.
    again: Option<(Instant, usize, Instant)>,
    /// When the last one went that was sent at once.
    last: Option<Instant>,
    trip: Option<Trip>,
    /// The last message answered had gone again.
    doubt: bool,
    buf: Vec<u8>,
}

impl InputSender {
    pub(crate) fn new(way: MotionSender, key: MotionKey, peer: Arc<InputPeer>) -> InputSender {
        InputSender {
            way,
            key,
            peer,
            next: 0,
            index: 0,
            kept: VecDeque::new(),
            again: None,
            last: None,
            trip: None,
            doubt: false,
            buf: Vec::with_capacity(PACKET_MAX),
        }
    }

    /// The socket the datagrams go out on, to see whether one would wait.
    pub fn socket(&self) -> &UdpSocket {
        self.way.socket()
    }

    /// `msg` goes to the control channel, at `now` or once those queued for
    /// it before are written: sends it to a client that takes the datagrams.
    /// Every message after `Welcome` that [`is_numbered`] has to go through
    /// here, in the order they are written to the channel. Before the
    /// channel, whose write takes as long as the datagram's and longer: the
    /// click does not wait for it. Should the write fail, the session is
    /// over, and the client lets go of what a datagram had it press. Without
    /// `room` in the socket's buffer it goes with [`InputSender::resend`],
    /// due at once, so that the caller does not wait.
    pub fn goes(&mut self, msg: &Msg, now: Instant, room: bool) {
        if !is_numbered(msg) {
            return;
        }
        let number = self.next;
        self.next += 1;
        let Some(to) = self.has() else {
            return;
        };
        while self.kept.len() == KEPT_MOST
            || self
                .kept
                .front()
                .is_some_and(|k| now.saturating_duration_since(k.at) > KEPT_FOR)
        {
            self.kept.pop_front();
        }
        // The clipboard may be large, and is not to be copied for this.
        let long = matches!(msg, Msg::ClipOffer { .. } | Msg::ClipPart { .. });
        let bytes = (!long)
            .then(|| msg.encode().ok())
            .flatten()
            .filter(|b| b.len() <= MSG_MAX);
        let sends = bytes.is_some() && is_urgent(msg);
        self.kept.push_back(Kept {
            number,
            at: now,
            sent: sends,
            again: false,
            bytes,
        });
        if !sends {
            return;
        }
        let run = (self.last.replace(now)).is_some_and(|at| now < at + RUN);
        let first = if room {
            self.pack(to, self.kept.len().saturating_sub(ALONG + 1), true);
            now + self.first(run)
        } else {
            now
        };
        // One due sooner stays: messages that keep coming do not put it off.
        let due = self.again.map_or(first, |(.., due)| due.min(first));
        self.again = Some((now, 0, due));
    }

    /// Sends `msg`, a ping or a pong, in a datagram of its own beside the
    /// control channel, which is held up. It is as good there: it goes on
    /// after every message before it. A ping also tells a client that hears
    /// nothing else of the server that it is there: the cursor, with its
    /// keys, may be on another one, or with this one's input helper.
    pub fn aside(&mut self, msg: &Msg) {
        let Some(to) = self.has() else {
            return;
        };
        let Ok(bytes) = msg.encode() else {
            return;
        };
        self.start(self.next);
        self.buf
            .extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        self.buf.extend_from_slice(&bytes);
        self.post(to);
    }

    /// When to call [`InputSender::resend`], if at all.
    pub fn due(&self) -> Option<Instant> {
        self.again.map(|(.., due)| due)
    }

    /// Sends what the client does not have again, if that is due at `now`.
    pub fn resend(&mut self, now: Instant) {
        let Some((from, n, due)) = self.again else {
            return;
        };
        if now < due {
            return;
        }
        let to = self.has();
        let Some(to) = to.filter(|_| self.kept.iter().any(|k| k.bytes.is_some())) else {
            self.again = None;
            return;
        };
        let mut at = 0;
        while at < self.kept.len() {
            at = self.pack(to, at, false);
        }
        for k in &mut self.kept {
            k.again = true;
        }
        self.again = (n..RESEND_AFTER.len())
            .map(|n| (from, n, from + RESEND_AFTER[n]))
            .find(|&(.., due)| due > now);
    }

    /// How long after a message what the client does not have goes again
    /// first; `run`: it came right after another.
    fn first(&self, run: bool) -> Duration {
        let trip = self.trip.filter(|_| !run);
        trip.map_or(RESEND_AFTER[0], |t| {
            t.most().clamp(RESEND_SOON, RESEND_AFTER[0])
        })
    }

    /// Where the client takes the datagrams, with those it has forgotten.
    fn has(&mut self) -> Option<SocketAddr> {
        let (to, has, since) = (*lock(&self.peer.0))?;
        while let Some(k) = self.kept.pop_front_if(|k| k.number < has) {
            if k.number + 1 == has && k.sent {
                // One that went again was lost, and tells nothing of how long
                // an answer takes. Two in a row were not: they take longer
                // now than was thought.
                if !k.again || self.doubt {
                    let took = since.saturating_duration_since(k.at);
                    self.trip = Some(Trip::with(self.trip, took.min(RESEND_AFTER[1])));
                }
                self.doubt = k.again;
            }
        }
        if self.kept.is_empty() {
            self.again = None;
        }
        Some(to)
    }

    /// Sends one datagram with the messages kept from the `at`th on that fit,
    /// or with the `newest` that do; returns where the next one starts.
    fn pack(&mut self, to: SocketAddr, mut at: usize, newest: bool) -> usize {
        let len = |k: &Kept| ENTRY_LEN + k.bytes.as_ref().map_or(0, Vec::len);
        let room = MSG_MAX + ENTRY_LEN;
        if newest {
            let mut used = 0;
            let fit = |k: &&Kept| {
                used += len(k);
                used <= room
            };
            let n = self.kept.range(at..).rev().take_while(fit).count();
            at = self.kept.len() - n;
        }
        // What goes over TCP only says nothing in front.
        while self.kept.get(at).is_some_and(|k| k.bytes.is_none()) {
            at += 1;
        }
        let Some(first) = self.kept.get(at) else {
            return at;
        };
        self.start(first.number);
        let mut used = 0;
        for k in self.kept.range(at..) {
            used += len(k);
            if used > room {
                break;
            }
            let bytes = k.bytes.as_deref().unwrap_or_default();
            self.buf
                .extend_from_slice(&(bytes.len() as u16).to_be_bytes());
            self.buf.extend_from_slice(bytes);
            at += 1;
        }
        self.post(to);
        at
    }

    /// Starts a datagram whose first message is `number`.
    fn start(&mut self, number: u64) {
        self.buf.clear();
        self.buf.extend_from_slice(&self.index.to_be_bytes());
        self.buf.extend_from_slice(&number.to_be_bytes());
    }

    /// Sends the datagram in `buf`.
    fn post(&mut self, to: SocketAddr) {
        let header = self.index.to_be_bytes();
        let sealed = crypto::seal(
            self.key.aead(),
            self.index,
            &header,
            &mut self.buf,
            INDEX_LEN,
        );
        self.index += 1;
        if sealed.is_ok() {
            self.way.set_peer(to);
            // One that fails is as good as one that is lost.
            let _ = self.way.send_packet(&self.buf);
        }
    }
}

/// The datagrams taken so far, so that none is taken twice: any that is newer
/// than all, or among the 64 before the newest and not seen.
#[derive(Default)]
struct Window {
    /// One more than the newest.
    end: u64,
    /// Bit `n`: number `end - 1 - n` was taken.
    seen: u64,
}

impl Window {
    fn is_new(&self, index: u64) -> bool {
        match self.end.checked_sub(index) {
            None | Some(0) => index < u64::MAX,
            Some(back) => back <= 64 && self.seen >> (back - 1) & 1 == 0,
        }
    }

    /// Takes `index`, which is new.
    fn take(&mut self, index: u64) {
        if index >= self.end {
            let by = index + 1 - self.end;
            self.seen = u32::try_from(by)
                .ok()
                .and_then(|by| self.seen.checked_shl(by))
                .unwrap_or(0);
            self.end = index + 1;
        }
        self.seen |= 1 << (self.end - 1 - index);
    }
}

/// The client's word to the server that it takes the datagrams, and how far
/// it has the messages.
pub struct InputAcks {
    sender: Mutex<MotionSender>,
    /// The number of the first message not here yet.
    next: AtomicU64,
    /// See [`InputAcks::ask`].
    asks: AtomicU16,
    closing: AtomicBool,
    /// When the server was last heard in datagrams, these or the motion's.
    heard: LastHeard,
}

impl InputAcks {
    /// The server was heard in a datagram that is not one of these.
    pub fn heard(&self) {
        self.heard.touch();
    }

    /// Has the server answer with the pong `n`, as it does a ping over TCP:
    /// asked in each datagram from the next on, so that one lost does not
    /// matter, until this is 0.
    pub fn ask(&self, n: u16) {
        self.asks.store(n, Ordering::Release);
    }

    /// Sends it: as an answer, and with each keepalive.
    pub fn send(&self) -> io::Result<()> {
        let next = self.next.load(Ordering::Acquire) & ((1 << NUMBER_BITS) - 1);
        let word = u64::from(self.asks.load(Ordering::Acquire)) << NUMBER_BITS | next;
        lock(&self.sender).send((word >> 32) as i32, word as i32)?;
        Ok(())
    }

    /// Ends the wait of [`InputReader::recv`], with the control channel shut
    /// down: on Windows a shutdown through another handle may not.
    pub fn close(&self) {
        self.closing.store(true, Ordering::Release);
        let sender = lock(&self.sender);
        let socket = sender.socket();
        if let Ok(at) = socket.local_addr() {
            let own = if at.is_ipv6() {
                Ipv6Addr::LOCALHOST.into()
            } else {
                Ipv4Addr::LOCALHOST.into()
            };
            let _ = socket.send_to(&[], SocketAddr::new(own, at.port()));
        }
    }
}

/// How much longer to wait for a control channel that brought nothing for
/// `quiet`: `timeout` in all, or `most` while the last datagram came no
/// longer than `timeout` ago (`aside`).
fn left(timeout: Duration, most: Duration, quiet: Duration, aside: Duration) -> Duration {
    let held_up = most
        .saturating_sub(quiet)
        .min(timeout.saturating_sub(aside));
    timeout.saturating_sub(quiet).max(held_up)
}

/// The client's receiving half of the control channel, with the datagrams
/// beside it.
pub struct InputReader {
    reader: ConnReader,
    socket: UdpSocket,
    key: MotionKey,
    window: Window,
    /// Messages the datagrams brought, by number: those after one that is
    /// not here yet, and those to go on next.
    ahead: BTreeMap<u64, Msg>,
    /// The pings and pongs they brought, each with the number of the first
    /// message it may go on before.
    asides: VecDeque<(u64, Msg)>,
    /// The number of the message to go on next.
    next: u64,
    /// The number of the next message TCP brings.
    over_tcp: u64,
    acks: Arc<InputAcks>,
    /// Datagrams came that were not answered.
    unanswered: bool,
    /// Bytes off the control channel; those before `at` are done with.
    bytes: Vec<u8>,
    at: usize,
    timeout: Option<Duration>,
    most: Duration,
    /// Since when a message of the control channel is waited for.
    since: Option<Instant>,
}

impl InputReader {
    pub(crate) fn new(
        reader: ConnReader,
        socket: UdpSocket,
        key: MotionKey,
        sender: MotionSender,
    ) -> io::Result<InputReader> {
        socket.set_nonblocking(true)?;
        Ok(InputReader {
            reader,
            socket,
            key,
            window: Window::default(),
            ahead: BTreeMap::new(),
            asides: VecDeque::new(),
            next: 0,
            over_tcp: 0,
            acks: Arc::new(InputAcks {
                sender: Mutex::new(sender),
                next: AtomicU64::new(0),
                asks: AtomicU16::new(0),
                closing: AtomicBool::new(false),
                heard: LastHeard::new(),
            }),
            unanswered: false,
            bytes: Vec::new(),
            at: 0,
            timeout: None,
            most: Duration::ZERO,
            since: None,
        })
    }

    pub fn acks(&self) -> Arc<InputAcks> {
        self.acks.clone()
    }

    /// The longest [`InputReader::recv`] waits for the control channel to
    /// bring anything; `most` while the server is still heard in datagrams:
    /// it is there then, and TCP sends again what was lost ever later.
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>, most: Duration) {
        self.timeout = timeout;
        self.most = most;
    }

    /// How much longer to wait for the control channel, waited for `since`.
    fn left(&self, since: Instant) -> Option<Duration> {
        let (quiet, aside) = (since.elapsed(), self.acks.heard.since());
        self.timeout.map(|t| left(t, self.most, quiet, aside))
    }

    /// See [`ConnReader::raw_socket`].
    #[cfg(windows)]
    pub fn raw_socket(&self) -> std::os::windows::io::RawSocket {
        self.reader.raw_socket()
    }

    /// Blocks for the next message, like [`ConnReader::recv`].
    pub fn recv(&mut self) -> Result<Msg, ProtoError> {
        loop {
            if let Some(m) = self.ahead.remove(&self.next) {
                self.go_on_after(self.next);
                return Ok(m);
            }
            if let Some(at) = self.asides.iter().position(|a| a.0 <= self.next)
                && let Some((_, m)) = self.asides.remove(at)
            {
                return Ok(m);
            }
            if std::mem::take(&mut self.unanswered) {
                // One lost has the server send again, and is answered then.
                let _ = self.acks.send();
            }
            if let Some(m) = self.frame()? {
                self.since = None;
                if !is_numbered(&m) {
                    return Ok(m);
                }
                let number = self.over_tcp;
                self.over_tcp += 1;
                if number < self.next {
                    continue;
                }
                self.go_on_after(number);
                return Ok(m);
            }
            self.wait()?;
        }
    }

    /// The message `number` goes on.
    fn go_on_after(&mut self, number: u64) {
        self.next = number + 1;
        while let Some(e) = self.ahead.first_entry()
            && *e.key() < self.next
        {
            e.remove();
        }
        self.acks.next.store(self.next, Ordering::Release);
    }

    /// The next whole message among the bytes read.
    fn frame(&mut self) -> Result<Option<Msg>, ProtoError> {
        let read = &mut self.bytes[self.at..];
        let Some(len) = ConnReader::frame_len(read)? else {
            return Ok(None);
        };
        let Some(frame) = read.get_mut(4..4 + len) else {
            return Ok(None);
        };
        self.at += 4 + len;
        self.reader.open(frame).map(Some)
    }

    /// Waits until either channel brings something, and reads it.
    fn wait(&mut self) -> Result<(), ProtoError> {
        let since = *self.since.get_or_insert_with(Instant::now);
        let left = self.left(since);
        let (control, datagrams) = if self.reader.has_read() {
            (true, false)
        } else {
            sock::wait_either(self.reader.socket(), &self.socket, left)?
        };
        if control {
            self.bytes.drain(..self.at);
            self.at = 0;
            let had = self.bytes.len();
            self.bytes.resize(had + READ_LEN, 0);
            let read = self.reader.read_some(&mut self.bytes[had..]);
            self.bytes.truncate(had + *read.as_ref().unwrap_or(&0));
            match read {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
                Ok(_) => self.since = None,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        } else if self.acks.closing.load(Ordering::Acquire) {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        } else {
            // Only now: while TCP brings something, nothing it has yet to
            // bring is held up, and what it brought goes on at once.
            if datagrams {
                self.take_waiting();
            }
            let silent = self.left(since).is_some_and(|left| left.is_zero());
            let more =
                self.ahead.contains_key(&self.next) || self.asides.iter().any(|a| a.0 <= self.next);
            if silent && !more {
                return Err(io::Error::from(io::ErrorKind::TimedOut).into());
            }
        }
        Ok(())
    }

    /// Reads the datagrams that wait.
    fn take_waiting(&mut self) {
        let mut packet = [0; PACKET_MAX + 1];
        for _ in 0..AT_ONCE {
            match self.socket.recv(&mut packet) {
                Ok(n) => {
                    let _ = self.take(&mut packet[..n]);
                }
                // An answer of ours was refused, as the server was away.
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
                Err(_) => return,
            }
        }
    }

    /// Keeps the messages of one datagram that did not go on yet; `None` when
    /// it is not one of the server's, or was taken before.
    fn take(&mut self, packet: &mut [u8]) -> Option<()> {
        if packet.len() > PACKET_MAX {
            return None;
        }
        let (header, body) = packet.split_first_chunk_mut::<INDEX_LEN>()?;
        let index = u64::from_be_bytes(*header);
        if !self.window.is_new(index) {
            return None;
        }
        let plain = crypto::open(self.key.aead(), index, header, body).ok()?;
        self.window.take(index);
        self.acks.heard();
        self.unanswered = true;
        let (first, mut rest) = plain.split_first_chunk::<FIRST_LEN>()?;
        let mut number = u64::from_be_bytes(*first);
        while let Some((len, more)) = rest.split_first_chunk::<ENTRY_LEN>() {
            let len = usize::from(u16::from_be_bytes(*len));
            let (bytes, more) = more.split_at_checked(len)?;
            rest = more;
            let ahead = number.checked_sub(self.next);
            if let Some(aside @ (Msg::Ping { .. } | Msg::Pong { .. })) =
                (len > 0).then(|| Msg::decode(bytes).ok()).flatten()
            {
                if self.asides.len() == ASIDE_MOST {
                    self.asides.pop_front();
                }
                self.asides.push_back((number, aside));
                return Some(());
            }
            if len > 0 && ahead.is_some_and(|n| n < AHEAD_MOST) && !self.ahead.contains_key(&number)
            {
                let msg = Msg::decode(bytes).ok().filter(is_numbered)?;
                self.ahead.insert(number, msg);
            }
            number = number.checked_add(1)?;
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    use super::*;
    use crate::conn::{self, ConnWriter};
    use crate::crypto::Cipher;
    use crate::motion::MotionFilter;
    use crate::msg::BUTTON_LEFT;
    use crate::trail::Spot;

    const MS: Duration = Duration::from_millis(1);

    fn key(n: u8) -> MotionKey {
        MotionKey::new(crypto::aead_key(Cipher::ChaCha20Poly1305, &[n; 32]))
    }

    /// The keys of the two directions.
    const S2C: u8 = 1;
    const C2S: u8 = 2;

    fn tcp_pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        a.set_nodelay(true).unwrap();
        (a, l.accept().unwrap().0)
    }

    /// A server's and a client's side with the test between them: whatever
    /// one sends comes to the test, which passes it on or not.
    struct Between {
        inputs: InputSender,
        writer: ConnWriter,
        /// What the server hears the client say.
        peer: Arc<InputPeer>,
        filter: MotionFilter,
        reader: InputReader,
        /// Both sides' datagrams come here.
        udp: UdpSocket,
        client: SocketAddr,
        server: SocketAddr,
        from_server: TcpStream,
        to_client: TcpStream,
    }

    fn between() -> Between {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_nonblocking(true).unwrap();
        let here = udp.local_addr().unwrap();
        let (write, from_server) = tcp_pair();
        from_server.set_nonblocking(true).unwrap();
        let (to_client, read) = tcp_pair();
        let (reader, writer) = conn::halves(read, write);
        let at = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer: Arc<InputPeer> = Arc::default();
        let socket = at();
        let client = socket.local_addr().unwrap();
        let sender = MotionSender::new(socket.try_clone().unwrap(), here, key(C2S));
        let mut reader = InputReader::new(reader, socket, key(S2C), sender).unwrap();
        reader.set_read_timeout(Some(Duration::ZERO), Duration::ZERO);
        let out = at();
        let server = out.local_addr().unwrap();
        Between {
            inputs: InputSender::new(
                MotionSender::new(out, here, key(S2C)),
                key(S2C),
                peer.clone(),
            ),
            writer,
            peer,
            filter: MotionFilter::new(key(C2S)),
            reader,
            udp,
            client,
            server,
            from_server,
            to_client,
        }
    }

    impl Between {
        fn send(&mut self, m: &Msg, now: Instant) {
            self.inputs.goes(m, now, true);
            self.writer.send(m).unwrap();
        }

        /// The datagrams that came here: the server's, and the client's.
        /// Not one of another test that still sends to a port it had.
        fn datagrams(&self) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
            let (mut server, mut client) = (Vec::new(), Vec::new());
            let mut buf = [0; 2048];
            while let Ok((n, from)) = self.udp.recv_from(&mut buf) {
                let side = if from == self.client {
                    &mut client
                } else if from == self.server {
                    &mut server
                } else {
                    continue;
                };
                side.push(buf[..n].to_vec());
            }
            (server, client)
        }

        /// Waits for `n` datagrams of the server.
        fn wait_for(&self, n: usize) -> Vec<Vec<u8>> {
            let until = Instant::now() + Duration::from_secs(5);
            let mut got = Vec::new();
            while got.len() < n {
                assert!(Instant::now() < until, "{} of {n} datagrams", got.len());
                got.extend(self.datagrams().0);
            }
            got
        }

        /// The client says how far it is, and the server hears it.
        fn says(&mut self) {
            self.reader.acks().send().unwrap();
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                assert!(Instant::now() < until, "the client said nothing");
                let said = self.datagrams().1;
                said.iter().for_each(|d| self.hear(d));
                if !said.is_empty() {
                    return;
                }
            }
        }

        fn hear(&mut self, datagram: &[u8]) {
            if let Ok(m) = self.filter.open(datagram) {
                self.peer.heard(self.udp.local_addr().unwrap(), &m);
            }
        }

        /// What the client takes of what is there.
        fn came(&mut self) -> Vec<Msg> {
            let mut out = Vec::new();
            loop {
                match self.reader.recv() {
                    Ok(m) => out.push(m),
                    Err(ProtoError::Io(e)) if e.kind() == io::ErrorKind::TimedOut => return out,
                    Err(e) => panic!("{e}"),
                }
            }
        }

        fn takes(&mut self, packet: &[u8]) -> bool {
            self.reader.take(&mut packet.to_vec()).is_some()
        }
    }

    #[test]
    fn a_server_heard_in_datagrams_is_waited_for_longer() {
        for (quiet, aside, want) in [
            (0, 0, 5),
            (3, 9, 2),
            (5, 9, 0),
            // Heard a second ago.
            (3, 1, 4),
            (5, 1, 3),
            (7, 1, 1),
            (8, 0, 0),
            (5, 4, 1),
        ] {
            let s = Duration::from_secs;
            assert_eq!(
                left(s(5), s(8), s(quiet), s(aside)),
                s(want),
                "{quiet} {aside}"
            );
        }
        // Heard all the time, with the control channel quiet.
        let mut b = between();
        b.reader.set_read_timeout(Some(5000 * MS), 5200 * MS);
        let t = Instant::now();
        b.reader.since = t.checked_sub(5000 * MS);
        b.reader.acks().heard();
        let e = b.reader.recv().unwrap_err();
        assert!(matches!(e, ProtoError::Io(e) if e.kind() == io::ErrorKind::TimedOut));
        assert!(t.elapsed() >= 150 * MS, "{:?}", t.elapsed());
    }

    fn press(code: u32, down: bool) -> Msg {
        Msg::Key { code, down }
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }

        fn chance(&mut self, per_cent: u64) -> bool {
            self.below(100) < per_cent
        }
    }

    /// Datagrams of the server's own key with anything in them: what is kept
    /// of them stays bounded, and the input goes on after them.
    #[test]
    fn a_datagram_of_anything_keeps_the_input_going() {
        let mut b = between();
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let whole = press(30, true).encode().unwrap();
        for index in 0..50_000u64 {
            let header = index.to_be_bytes();
            let mut buf = header.to_vec();
            let first = match rng.below(8) {
                0 => u64::MAX - rng.below(3),
                1 => rng.below(u64::MAX),
                _ => rng.below(3 * AHEAD_MOST),
            };
            buf.extend_from_slice(&first.to_be_bytes());
            for _ in 0..rng.below(6) {
                let len = if rng.chance(20) {
                    rng.below(1 << 16)
                } else {
                    whole.len() as u64
                };
                buf.extend_from_slice(&(len as u16).to_be_bytes());
                buf.extend_from_slice(&whole);
            }
            if rng.chance(30) {
                buf.truncate(INDEX_LEN + rng.below((buf.len() - INDEX_LEN) as u64) as usize);
            }
            crypto::seal(key(S2C).aead(), index, &header, &mut buf, INDEX_LEN).unwrap();
            b.takes(&buf);
            assert!(b.reader.ahead.len() as u64 <= AHEAD_MOST);
        }
        assert!(b.reader.ahead.len() > 100, "nothing was kept");
        b.came();
        assert!(!b.reader.ahead.contains_key(&b.reader.next));
    }

    /// The `n`th message of a session, of every kind the input depends on.
    fn nth(rng: &mut Rng, n: u32) -> Msg {
        let trail = |n: u64| {
            let spot = |i| Spot {
                x: (i * 37) as i32 % 4000,
                y: n as i32,
                frac: (i as u8, 3),
            };
            (0..n).map(spot).collect()
        };
        match rng.below(20) {
            0 => Msg::Enter { x: n as i32, y: 2 },
            1 => Msg::Leave,
            2 => Msg::DragFiles {
                transfer_id: n.into(),
                // At times too long for a datagram.
                names: vec!["a".repeat(rng.below(3000) as usize)],
            },
            3 => Msg::Turn {
                mine: n.is_multiple_of(2),
            },
            4 => Msg::Helper(HelperNote::Rate { hz: n, live: true }),
            5 => Msg::Helper(HelperNote::HoldsKey {
                code: n,
                down: true,
            }),
            6 => Msg::ClipPart {
                seq: n,
                offset: 0,
                total: 1 << 20,
                data: vec![n as u8; rng.below(20_000) as usize],
            },
            7 => Msg::ClipOffer {
                seq: n,
                formats: vec![("text/plain".into(), n.to_be_bytes().to_vec())],
            },
            8 => Msg::DragCancel {
                transfer_id: n.into(),
            },
            9 | 10 => Msg::Wheel {
                dx: 0,
                dy: n as i32,
            },
            11..=14 => Msg::ButtonAt {
                button: 1,
                down: n.is_multiple_of(2),
                count: (n % 128) as u8,
                at: Spot::default(),
                before: 1000 + u64::from(n),
                trail: trail(rng.below(256)),
            },
            _ => press(n, n.is_multiple_of(2)),
        }
    }

    /// How a network treats one run of [`run_over`].
    #[derive(Clone, Copy, Debug)]
    struct Net {
        loss: u64,
        twice: u64,
        /// Datagrams come up to this many ms late, so in another order.
        late: u64,
        /// Gone for the first of this many ms, every so many.
        gone: (u64, u64),
        /// Of the channels: the control channel, and the datagrams, work.
        datagrams: bool,
    }

    /// Sends `count` messages through `net`, a millisecond at a time without
    /// waiting for one, and checks that they come out as they went in.
    /// Returns how many the datagrams had brought before the control channel,
    /// each millisecond, in all.
    fn run_over(seed: u64, count: u32, net: Net) -> usize {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut b = between();
        let t0 = Instant::now();
        let (mut sent, mut came): (Vec<Msg>, Vec<Msg>) = Default::default();
        // Bytes of the control channel, and when they get there: a lost
        // segment holds up all behind it for TCP's timer.
        let mut segments: VecDeque<(u64, Vec<u8>)> = VecDeque::new();
        let mut held_until = 0;
        let mut on_way: Vec<(u64, bool, Vec<u8>)> = Vec::new();
        let mut indexes = Vec::new();
        let (mut first, mut buf) = (0, vec![0; 1 << 16]);
        b.says();
        let mut ms = 0;
        let numbered = |came: &[Msg]| came.iter().filter(|m| is_numbered(m)).count();
        // The system may hand the last bytes over a moment after they were
        // sent, on macOS above all.
        let mut until = None;
        while (sent.len() as u32) < count
            || !segments.is_empty()
            || numbered(&came) < sent.len()
                && Instant::now()
                    < *until.get_or_insert_with(|| Instant::now() + Duration::from_secs(10))
        {
            ms += 1;
            let now = t0 + MS * ms as u32;
            let gone = net.gone.1 > 0 && ms % net.gone.1 < net.gone.0;
            // In bursts, as a click or a shortcut comes.
            let burst = if rng.chance(20) { rng.below(4) } else { 0 };
            for _ in 0..burst {
                if (sent.len() as u32) < count {
                    let m = nth(&mut rng, sent.len() as u32);
                    b.send(&m, now);
                    // As it goes over the wire: a trail may be cut.
                    sent.push(Msg::decode(&m.encode().unwrap()).unwrap());
                }
                if rng.chance(30) {
                    b.send(&Msg::Ping { t_us: ms }, now);
                }
            }
            b.inputs.resend(now);
            let read = match b.from_server.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
                Err(e) => panic!("{e}"),
            };
            // Cut anywhere, in the middle of a frame too.
            for part in buf[..read].chunks(100 + rng.below(1348) as usize) {
                if gone || rng.chance(net.loss) {
                    held_until = held_until.max(ms + 200);
                }
                segments.push_back((held_until.max(ms), part.to_vec()));
            }
            let (server, client) = b.datagrams();
            for d in &server {
                indexes.push(u64::from_be_bytes(d[..8].try_into().unwrap()));
            }
            let server = server.into_iter().map(|d| (true, d));
            for (to_client, d) in server.chain(client.into_iter().map(|d| (false, d))) {
                for _ in 0..1 + u64::from(rng.chance(net.twice)) {
                    if net.datagrams && !gone && !rng.chance(net.loss) {
                        let at = ms + rng.below(net.late + 1);
                        on_way.push((at, to_client, d.clone()));
                    }
                }
            }
            let mut i = 0;
            while i < on_way.len() {
                if on_way[i].0 > ms {
                    i += 1;
                    continue;
                }
                let (_, to_client, d) = on_way.swap_remove(i);
                if to_client {
                    b.udp.send_to(&d, b.client).unwrap();
                } else {
                    b.hear(&d);
                }
            }
            came.extend(b.came());
            // Not by when they came: the control channel may be late here.
            first += (b.reader.next - b.reader.over_tcp) as usize;
            while segments.front().is_some_and(|(at, _)| *at <= ms) {
                let (_, bytes) = segments.pop_front().unwrap();
                b.to_client.write_all(&bytes).unwrap();
            }
            came.extend(b.came());
        }
        // Nothing more comes, whatever is still on its way.
        for (_, _, d) in on_way.iter().filter(|w| w.1) {
            b.takes(d);
        }
        came.extend(b.came());
        came.retain(is_numbered);
        assert_eq!(came.len(), sent.len(), "seed {seed}, {net:?}");
        for (i, (c, s)) in came.iter().zip(&sent).enumerate() {
            assert_eq!(c, s, "message {i}, seed {seed}, {net:?}");
        }
        let twice = indexes.windows(2).find(|w| w[0] >= w[1]);
        assert_eq!(twice, None, "a nonce was used twice, seed {seed}, {net:?}");
        first
    }

    #[test]
    fn the_messages_come_out_as_they_went_in_whatever_the_network_does() {
        let runs: u64 = std::env::var("FLOE_INPUT_RUNS")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(24);
        let mut first = 0;
        for seed in 0..runs {
            let net = Net {
                loss: [0, 1, 5, 20, 50][seed as usize % 5],
                twice: [0, 10, 40][seed as usize % 3],
                late: [0, 2, 30][seed as usize / 3 % 3],
                gone: [(0, 0), (30, 500), (80, 1000), (200, 2000)][seed as usize / 2 % 4],
                datagrams: seed % 11 != 10,
            };
            let n = run_over(seed + 1, 200, net);
            assert!(net.datagrams || n == 0);
            first += n;
        }
        assert!(first > 0, "no datagram was of any use");
    }

    #[test]
    fn a_press_whose_segment_was_lost_goes_on_with_its_datagram_and_only_once() {
        let mut b = between();
        let now = Instant::now();
        b.says();
        b.send(&press(30, true), now);
        let packet = b.wait_for(1).remove(0);
        assert!(b.takes(&packet));
        assert_eq!(b.came(), [press(30, true)]);
        // TCP brings it late.
        let mut late = [0; 4096];
        let n = b.from_server.read(&mut late).unwrap();
        b.to_client.write_all(&late[..n]).unwrap();
        thread::sleep(20 * MS);
        assert_eq!(b.came(), []);
        // The client said that it has it: nothing goes again.
        b.says();
        b.inputs.resend(now + RESEND_AFTER[0]);
        assert_eq!(b.inputs.due(), None);
        thread::sleep(5 * MS);
        assert!(b.datagrams().0.is_empty());
    }

    #[test]
    fn a_press_waits_for_what_goes_over_tcp_only() {
        let long = Msg::DragFiles {
            transfer_id: 1,
            names: vec!["a".repeat(MSG_MAX)],
        };
        let clip = Msg::ClipOffer {
            seq: 1,
            formats: vec![("text/plain".into(), b"x".to_vec())],
        };
        for before in [long, clip] {
            let mut b = between();
            b.says();
            b.send(&before, Instant::now());
            b.send(&press(30, true), Instant::now());
            for d in b.wait_for(1) {
                assert!(b.takes(&d));
            }
            assert_eq!(b.came(), []);
            let mut held = [0; 4096];
            let until = Instant::now() + Duration::from_secs(5);
            let mut came = Vec::new();
            while came.len() < 2 && Instant::now() < until {
                if let Ok(n) = b.from_server.read(&mut held) {
                    b.to_client.write_all(&held[..n]).unwrap();
                }
                came.extend(b.came());
            }
            assert_eq!(came, [before, press(30, true)]);
        }
    }

    /// One of a fast stroke was longer than a datagram takes, and waited for
    /// TCP. Both bring the same: the newest positions that fit.
    #[test]
    fn a_button_after_a_fast_stroke_goes_in_a_datagram() {
        // 40 pixels each way and a fraction: three bytes each.
        let at = |i: i32| Spot {
            x: i * 40,
            y: i % 2 * 40,
            frac: (i as u8, 7),
        };
        let trail: Vec<Spot> = (0..256).map(at).collect();
        let button = |trail| Msg::ButtonAt {
            button: BUTTON_LEFT,
            down: false,
            count: 2,
            at: at(256),
            before: 256,
            trail,
        };
        let mut b = between();
        b.says();
        b.send(&button(trail.clone()), Instant::now());
        let packet = b.wait_for(1).remove(0);
        assert!(packet.len() <= PACKET_MAX);
        assert!(b.takes(&packet));
        let came = b.came();
        let [Msg::ButtonAt { trail: kept, .. }] = &came[..] else {
            panic!("{came:?}");
        };
        assert!(kept.len() > 180, "only {} positions", kept.len());
        assert_eq!(kept[..], trail[trail.len() - kept.len()..]);
        let over_tcp = button(trail).encode().unwrap();
        assert_eq!(Msg::decode(&over_tcp).unwrap(), came[0]);
    }

    #[test]
    fn only_new_datagrams_of_the_server_are_taken() {
        let mut b = between();
        let now = Instant::now();
        b.says();
        b.send(&press(30, true), now);
        let packet = b.wait_for(1).remove(0);
        for i in 0..packet.len() {
            let mut bad = packet.clone();
            bad[i] ^= 1;
            assert!(!b.takes(&bad), "byte {i} changed");
        }
        for n in 0..packet.len() {
            assert!(!b.takes(&packet[..n]), "cut to {n}");
        }
        assert!(!b.takes(&[0; PACKET_MAX + 1]));
        // Nor what is sealed with another key: the motion's, or the one the
        // client itself seals with.
        for other in [C2S, 3] {
            let mut p = 9u64.to_be_bytes().to_vec();
            p.extend_from_slice(&packet[8..packet.len() - TAG_LEN]);
            crypto::seal(key(other).aead(), 9, &9u64.to_be_bytes(), &mut p, 8).unwrap();
            assert!(!b.takes(&p));
        }
        assert!(!b.reader.unanswered, "one of them would be answered");
        assert_eq!(b.came(), []);

        assert!(b.takes(&packet));
        assert_eq!(b.came(), [press(30, true)]);
        // Again, at once and after others, up to far past the window.
        assert!(!b.takes(&packet));
        for i in 0..200 {
            b.send(&press(31, i % 2 == 0), now + MS * i);
            for d in b.wait_for(1) {
                assert!(b.takes(&d));
                assert!(!b.takes(&d));
            }
            assert_eq!(b.came(), [press(31, i % 2 == 0)]);
            assert!(!b.takes(&packet));
            b.says();
        }
        assert_eq!(b.came(), []);
    }

    #[test]
    fn the_window_takes_each_number_once() {
        let mut w = Window::default();
        for i in [0, 3, 1, 70, 7, 69, 200, 137, 1 << 40] {
            assert!(w.is_new(i), "{i}");
            w.take(i);
            assert!(!w.is_new(i), "{i} again");
        }
        for old in [0, 2, 3, 199, 200, (1 << 40) - 64] {
            assert!(!w.is_new(old), "{old}");
        }
        assert!(w.is_new((1 << 40) - 63));
        assert!(!w.is_new(u64::MAX));
    }

    #[test]
    fn a_server_gone_wild_does_not_fill_the_memory() {
        let mut b = between();
        let mut sent = 0;
        for far in [0, AHEAD_MOST, u64::MAX - 2 * AHEAD_MOST] {
            for i in 1..AHEAD_MOST + 10 {
                let header = u64::to_be_bytes(sent);
                let mut p = header.to_vec();
                p.extend_from_slice(&(far + i).to_be_bytes());
                let m = press(1, true).encode().unwrap();
                p.extend_from_slice(&(m.len() as u16).to_be_bytes());
                p.extend_from_slice(&m);
                crypto::seal(key(S2C).aead(), sent, &header, &mut p, 8).unwrap();
                b.takes(&p);
                sent += 1;
            }
        }
        assert_eq!(b.reader.ahead.len() as u64, AHEAD_MOST - 1);
        assert_eq!(b.came(), []);
    }

    #[test]
    fn nothing_goes_to_a_client_that_did_not_say_it_takes_it() {
        let mut b = between();
        let now = Instant::now();
        b.send(&press(30, true), now);
        assert_eq!(b.inputs.due(), None);
        // What it says under another key does not count.
        let forged = key(S2C).seal(0, 0, 0, 0);
        b.hear(&forged);
        b.send(&press(30, false), now);
        thread::sleep(5 * MS);
        assert!(b.datagrams().0.is_empty());
        // From then on, with the number the message has.
        b.says();
        b.send(&press(31, true), now);
        assert!(b.takes(&b.wait_for(1)[0].clone()));
        assert_eq!(b.came(), []);
        assert_eq!(b.reader.ahead.keys().copied().collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn a_message_goes_again_until_the_last_re_send_and_no_wake_follows() {
        let mut b = between();
        let t0 = Instant::now();
        b.says();
        b.send(&Msg::Helper(HelperNote::Rate { hz: 1, live: true }), t0);
        b.send(&Msg::Ping { t_us: 1 }, t0);
        assert_eq!(b.inputs.due(), None, "not worth one of its own");
        b.send(&press(30, true), t0);
        for after in RESEND_AFTER {
            let due = b.inputs.due().unwrap();
            assert_eq!(due, t0 + after);
            b.inputs.resend(due - MS);
            assert_eq!(b.inputs.due(), Some(due));
            b.inputs.resend(due);
        }
        assert_eq!(b.inputs.due(), None);
        b.wait_for(1 + RESEND_AFTER.len());
        // Messages that keep coming do not put the re-sends off.
        for i in 0..100 {
            b.send(&press(31, i % 2 == 0), t0 + MS * i);
            let due = b.inputs.due().unwrap();
            assert!(due <= t0 + MS * i + RESEND_AFTER[0]);
            b.inputs.resend(t0 + MS * i);
        }
    }

    /// [`first_after_each`], with all answered `took` after they went.
    fn first_after(took: Duration, apart: Duration) -> (Duration, usize) {
        first_after_each(20, |_| took, apart)
    }

    /// Sends `n` presses, each answered `took` after it, and one more that is
    /// not: when that goes again, and how often one went again before.
    fn first_after_each(
        n: u64,
        took: impl Fn(u64) -> Duration,
        apart: Duration,
    ) -> (Duration, usize) {
        let mut b = between();
        b.says();
        let here = b.udp.local_addr().unwrap();
        let mut t = Instant::now();
        let (mut has, mut heard) = (0, VecDeque::new());
        let mut again = 0;
        for i in 0..n {
            b.send(&press(30, i % 2 == 0), t);
            heard.push_back((i + 1, t + took(i)));
            let next = t + apart;
            while let Some(at) = b.inputs.due().filter(|at| *at < next) {
                while let Some((n, at)) = heard.pop_front_if(|h| h.1 <= at) {
                    has = n;
                    *lock(&b.peer.0) = Some((here, has, at));
                }
                let sent = b.inputs.index;
                b.inputs.resend(at);
                again += (b.inputs.index - sent) as usize;
            }
            while let Some((n, at)) = heard.pop_front_if(|h| h.1 <= next) {
                has = n;
                *lock(&b.peer.0) = Some((here, has, at));
            }
            t = next;
        }
        assert!(has > 0);
        b.send(&press(30, true), t);
        (b.inputs.due().unwrap() - t, again)
    }

    #[test]
    fn a_press_goes_again_once_its_answer_is_overdue_and_not_before() {
        let us = Duration::from_micros;
        // Before the client was heard to answer that soon, as ever.
        let mut b = between();
        b.says();
        let t = Instant::now();
        b.send(&press(30, true), t);
        assert_eq!(b.inputs.due(), Some(t + RESEND_AFTER[0]));
        // A wired network: less than a millisecond, and nothing twice.
        assert_eq!(first_after(us(200), 20 * MS), (RESEND_SOON, 0));
        // A slower one: later than its answers, and nothing twice.
        let (first, again) = first_after(us(1200), 20 * MS);
        assert!(us(1200) < first && first <= RESEND_AFTER[0], "{first:?}");
        assert_eq!(again, 0);
        // One slower than the first re-send ever was: not more than then.
        assert_eq!(first_after(5 * MS, 20 * MS), (RESEND_AFTER[0], 20));
        // One in ten lost, and answered once it went again: still as soon.
        let lost = |i| if i % 10 == 5 { us(1000) } else { us(200) };
        assert_eq!(first_after_each(100, lost, 20 * MS), (RESEND_SOON, 10));
        // Answers that take longer from some time on: a few go twice, then
        // none.
        let slower = |i| if i < 20 { us(200) } else { us(1500) };
        let (first, again) = first_after_each(100, slower, 20 * MS);
        assert!(us(1500) < first && first <= RESEND_AFTER[0], "{first:?}");
        assert!((1..10).contains(&again), "{again}");
        // A wheel that turns: the next one's datagram has it.
        let (first, again) = first_after(us(200), MS);
        assert_eq!((first, again), (RESEND_AFTER[0], 0));
    }

    #[test]
    fn a_wait_ends_with_the_timeout_and_when_closed() {
        let mut b = between();
        b.reader.set_read_timeout(Some(50 * MS), Duration::ZERO);
        let t0 = Instant::now();
        let e = b.reader.recv().unwrap_err();
        assert!(matches!(e, ProtoError::Io(e) if e.kind() == io::ErrorKind::TimedOut));
        assert!(t0.elapsed() >= 49 * MS);
        b.reader.set_read_timeout(None, Duration::ZERO);
        let acks = b.reader.acks();
        let closer = thread::spawn(move || {
            thread::sleep(50 * MS);
            acks.close();
        });
        let e = b.reader.recv().unwrap_err();
        assert!(matches!(e, ProtoError::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof));
        closer.join().unwrap();
    }

    #[test]
    fn a_ping_or_pong_goes_on_in_a_datagram_after_the_messages_before_it() {
        let mut b = between();
        let ping = Msg::Ping { t_us: 5 };
        b.inputs.aside(&ping);
        thread::sleep(20 * MS);
        assert!(b.datagrams().0.is_empty(), "before the client takes them");
        b.says();
        b.inputs.aside(&ping);
        let first = b.wait_for(1).remove(0);
        b.send(&press(30, true), Instant::now());
        let key = b.wait_for(1).remove(0);
        let pong = Msg::Pong { t_us: 6 };
        b.inputs.aside(&pong);
        let second = b.wait_for(1).remove(0);

        thread::sleep(50 * MS);
        let quiet = b.reader.acks.heard.since();
        // The pong came before the key it is behind.
        assert!(b.reader.take(&mut second.clone()).is_some());
        assert!(b.reader.acks.heard.since() < quiet);
        assert!(b.reader.unanswered);
        assert!(b.reader.take(&mut second.clone()).is_none(), "taken once");
        let timed_out = |r: Result<Msg, ProtoError>| {
            assert!(matches!(r, Err(ProtoError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
        };
        timed_out(b.reader.recv());
        assert!(b.reader.take(&mut first.clone()).is_some());
        assert_eq!(b.reader.recv().unwrap(), ping);
        assert!(b.reader.take(&mut key.clone()).is_some());
        assert_eq!(b.reader.recv().unwrap(), press(30, true));
        assert_eq!(b.reader.recv().unwrap(), pong);
        timed_out(b.reader.recv());
    }

    #[test]
    fn what_the_client_asks_goes_with_each_of_its_datagrams_until_taken_back() {
        let mut b = between();
        let acks = b.reader.acks();
        acks.next.store(7, Ordering::Release);
        let mut heard = |asks| {
            acks.ask(asks);
            acks.send().unwrap();
            loop {
                if let [d] = &b.datagrams().1[..] {
                    let m = b.filter.open(d).unwrap();
                    let (_, asks) = b.peer.heard(b.client, &m);
                    return (asks, lock(&b.peer.0).unwrap().1);
                }
            }
        };
        assert_eq!(heard(0), (None, 7));
        assert_eq!(heard(u16::MAX), (Some(u16::MAX), 7));
        assert_eq!(heard(1), (Some(1), 7));
        assert_eq!(heard(0), (None, 7));
    }

    #[test]
    fn datagrams_of_others_do_not_keep_a_silent_connection() {
        let mut b = between();
        b.reader.set_read_timeout(Some(100 * MS), Duration::ZERO);
        let to = b.reader.socket.local_addr().unwrap();
        let over = Arc::new(AtomicBool::new(false));
        let noise = [(); 6].map(|()| {
            let over = over.clone();
            thread::spawn(move || {
                let from = UdpSocket::bind("127.0.0.1:0").unwrap();
                let t0 = Instant::now();
                while !over.load(Ordering::Acquire) && t0.elapsed() < 3000 * MS {
                    let _ = from.send_to(&[1; 64], to);
                }
            })
        });
        let t0 = Instant::now();
        let e = b.reader.recv().unwrap_err();
        let took = t0.elapsed();
        over.store(true, Ordering::Release);
        for n in noise {
            n.join().unwrap();
        }
        assert!(matches!(e, ProtoError::Io(e) if e.kind() == io::ErrorKind::TimedOut));
        assert!(took < 2000 * MS, "{took:?}");
    }
}
