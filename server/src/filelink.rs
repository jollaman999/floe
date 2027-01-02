//! The server port carries two kinds of connection (`proto::Channel`): the
//! control channel of a session, and the file channel the client opens next
//! to it for copying files. [`listen`] tells them apart and hands control
//! connections to the session loop. A file channel first names the session it
//! belongs to (the client sends back the `Welcome` its control channel got),
//! then goes to that client's place in a [`FileShare`].
//!
//! A client's copy for the clipboard goes on to the other clients as it
//! comes in, as a copy of their own for the clipboard, whether or not the
//! server has a clipboard to put it on too ([`Relays`]), and never back to
//! the client it came from.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::{Duration, Instant};

use clip::Formats;
use clip::files::again::{self, CameIn, Last};
use clip::files::stream::Feed;
use clip::files::{Entry, Files, Finished, LinkPace, Paste, Reason, dir_name, remove_dir};
use proto::sock::PrivateClone;
use proto::{Channel, Conn, Identity, Msg, PROTOCOL_VERSION, ProtoError};

/// Longest wait for the first bytes, and for the handshake of a file channel.
const FIRST_BYTES_TIMEOUT: Duration = Duration::from_secs(5);
/// Most connections at a time that have not finished their handshake, in all
/// and from one address (an IPv6 one by its /64, which one computer is
/// often given whole). More are closed as they come, so connections that
/// never finish cannot use up the threads and descriptors of the process.
const MAX_PENDING: usize = 32;
const MAX_PENDING_PER_IP: usize = 8;
/// Of [`MAX_PENDING`], how many only addresses that finished a handshake
/// before may take: others filling the rest cannot keep clients out.
const KEPT_FOR_KNOWN: usize = 8;
/// Most addresses remembered as having finished a handshake; the one heard
/// of longest ago goes first.
const MAX_KNOWN: usize = 64;
/// Longest a connection may take from accept to the end of its handshake. Each
/// read has a timeout of its own, which a peer sending a byte now and then
/// never trips.
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(10);
/// Pause before accepting again after accept failed, for example when the
/// process ran out of descriptors: those in use come free again.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A control connection for the session loop, still in its handshake.
pub(crate) struct Accepted {
    pub(crate) stream: TcpStream,
    pub(crate) addr: SocketAddr,
    /// Finish it once the handshake is done.
    pub(crate) ticket: Ticket,
}

/// Where a connection comes from, as connections are counted: an IPv4
/// address (also one written as IPv6), or the /64 of an IPv6 one.
fn source(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6((u128::from(v6) & !u128::from(u64::MAX)).into()),
        },
    }
}

/// A connection in its handshake, as [`Pending`] keeps it.
struct Waiting {
    id: u64,
    /// See [`source`].
    src: IpAddr,
    phase: SharedPhase,
}

/// Connections that have not finished their handshake, and the sources
/// ([`source`]) that finished one before.
#[derive(Default)]
struct Pending {
    /// Oldest first.
    waiting: Vec<Waiting>,
    /// How many there were so far.
    made: u64,
    /// Oldest first.
    known: Vec<IpAddr>,
}

impl Pending {
    /// Counts one more from `ip`, with what ends its handshake, and returns
    /// what to [`Pending::release`] it by; `None` when that makes too many
    /// from there, or no other gives way.
    fn admit(&mut self, ip: IpAddr, phase: SharedPhase) -> Option<u64> {
        let src = source(ip);
        if self.count(src) >= MAX_PENDING_PER_IP {
            return None;
        }
        let most = if self.known.contains(&src) {
            MAX_PENDING
        } else {
            MAX_PENDING - KEPT_FOR_KNOWN
        };
        if self.waiting.len() >= most && !self.give_way() {
            return None;
        }
        self.made += 1;
        let id = self.made;
        self.waiting.push(Waiting { id, src, phase });
        Some(id)
    }

    fn count(&self, src: IpAddr) -> usize {
        self.waiting.iter().filter(|w| w.src == src).count()
    }

    /// Ends the oldest handshake from the source with the most of them, of
    /// those that never finished one: a few that send nothing do not keep
    /// out a client the server does not know, as none is known to one just
    /// started. `false` when there is none.
    fn give_way(&mut self) -> bool {
        let mut oldest: Option<(usize, usize)> = None;
        for (i, w) in self.waiting.iter().enumerate() {
            let n = self.count(w.src);
            if !self.known.contains(&w.src) && oldest.is_none_or(|(_, most)| n > most) {
                oldest = Some((i, n));
            }
        }
        let Some((i, _)) = oldest else {
            return false;
        };
        let (phase, changed) = &*self.waiting.remove(i).phase;
        let mut phase = lock(phase);
        if *phase == Phase::Handshake {
            *phase = Phase::Expired;
            changed.notify_all();
        }
        true
    }

    fn release(&mut self, id: u64) {
        self.waiting.retain(|w| w.id != id);
    }

    /// Remembers that a connection from `ip` finished its handshake.
    fn knows(&mut self, ip: IpAddr) {
        let src = source(ip);
        self.known.retain(|k| *k != src);
        if self.known.len() >= MAX_KNOWN {
            self.known.remove(0);
        }
        self.known.push(src);
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Handshake,
    Done,
    /// The deadline passed, or it gave way to another connection: the socket
    /// is shut down.
    Expired,
}

type SharedPhase = Arc<(Mutex<Phase>, Condvar)>;

/// A connection in its handshake: it counts as pending, and a thread of its
/// own shuts its socket down when [`HANDSHAKE_DEADLINE`] passes or it has to
/// give way to another, until [`Ticket::finish`] or drop.
pub(crate) struct Ticket {
    pending: Arc<Mutex<Pending>>,
    id: u64,
    ip: IpAddr,
    phase: SharedPhase,
}

impl Ticket {
    /// `None` when too many connections are pending already, or the deadline
    /// cannot be kept (no thread or descriptor for it).
    fn issue(pending: &Arc<Mutex<Pending>>, stream: &TcpStream, ip: IpAddr) -> Option<Ticket> {
        let phase = SharedPhase::default();
        let id = lock(pending).admit(ip, phase.clone())?;
        // From here on, dropping it releases the count.
        let ticket = Ticket {
            pending: pending.clone(),
            id,
            ip,
            phase,
        };
        let socket = stream.try_clone_private().ok()?;
        let phase = ticket.phase.clone();
        let end = Instant::now() + HANDSHAKE_DEADLINE;
        thread::Builder::new()
            .name("handshake deadline".into())
            .spawn(move || {
                let (m, cv) = &*phase;
                let mut p = lock(m);
                while *p == Phase::Handshake {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        *p = Phase::Expired;
                        break;
                    }
                    p = cv
                        .wait_timeout(p, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                if *p == Phase::Expired {
                    let _ = socket.shutdown(Shutdown::Both);
                }
            })
            .ok()?;
        Some(ticket)
    }

    /// A ticket for a connection the caller accepted itself, with no deadline.
    #[cfg(test)]
    pub(crate) fn untracked(ip: IpAddr) -> Ticket {
        let pending = Arc::new(Mutex::new(Pending::default()));
        let phase = SharedPhase::default();
        let id = lock(&pending).admit(ip, phase.clone()).unwrap();
        Ticket {
            pending,
            id,
            ip,
            phase,
        }
    }

    /// Ends the handshake: the connection no longer counts as pending, and its
    /// deadline is off, and its address has room kept for it from then on.
    /// `false` when the deadline passed first or it gave way to another, so
    /// the socket is shut down.
    pub(crate) fn finish(self) -> bool {
        let done = self.end();
        if done {
            lock(&self.pending).knows(self.ip);
        }
        done
    }

    fn end(&self) -> bool {
        let (m, cv) = &*self.phase;
        let mut p = lock(m);
        if *p == Phase::Handshake {
            *p = Phase::Done;
            cv.notify_all();
        }
        *p != Phase::Expired
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.end();
        lock(&self.pending).release(self.id);
    }
}

#[cfg(test)]
thread_local! {
    /// What [`incoming_root`] gives on this thread in tests, in place of the
    /// user's folder: tests run at once must not share one. `None` turns
    /// file copy off.
    pub(crate) static TEST_ROOT: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// The folder received files go into, with old received copies removed;
/// `None` turns file copy off.
pub(crate) fn incoming_root() -> Option<PathBuf> {
    #[cfg(not(test))]
    let root = clip::files::incoming_root();
    #[cfg(test)]
    let root = TEST_ROOT.with_borrow(Clone::clone);
    match root {
        Some(root) => {
            clip::files::clean_stale(&root, clip::files::STALE_AFTER);
            #[cfg(not(test))]
            clip::files::clean_stale_later(&root);
            log!("received files go to {}", root.display());
            Some(root)
        }
        None => {
            log!("no folder for received files; file copy is off");
            None
        }
    }
}

/// Accepts on `listener` from a thread of its own: control connections come
/// out of the returned receiver, and `on_files` gets each file channel after
/// its handshake, with the session it named and a clone of its stream.
pub(crate) fn listen<F>(
    listener: TcpListener,
    secret: String,
    identity: Arc<Identity>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    on_files: F,
) -> Receiver<Accepted>
where
    F: Fn(u64, Conn, TcpStream) + Send + Sync + 'static,
{
    let (tx, rx) = mpsc::channel();
    let on_files = Arc::new(on_files);
    let secret: Arc<str> = secret.into();
    let pending = Arc::new(Mutex::new(Pending::default()));
    thread::spawn(move || {
        // Whether the last connection or accept was turned away, so a run of
        // them is logged once.
        let (mut refusing, mut failing) = (false, false);
        loop {
            let accepted = listener.accept();
            // Woken to end: the listener goes with this thread.
            if stop.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let (stream, addr) = match accepted {
                Ok(a) => a,
                Err(e) => {
                    if !failing {
                        log!("accepting a connection failed: {e}; trying again");
                    }
                    failing = true;
                    thread::sleep(ACCEPT_RETRY);
                    continue;
                }
            };
            failing = false;
            let Some(ticket) = Ticket::issue(&pending, &stream, addr.ip()) else {
                if !refusing {
                    log!(
                        "too many connections are in their handshake; closing new ones from {addr}"
                    );
                }
                refusing = true;
                continue;
            };
            refusing = false;
            let (tx, on_files, secret, identity) = (
                tx.clone(),
                on_files.clone(),
                secret.clone(),
                identity.clone(),
            );
            let spawned = thread::Builder::new()
                .name("handshake".into())
                .spawn(move || match Channel::peek(&stream, FIRST_BYTES_TIMEOUT) {
                    Ok(Some(Channel::Control)) => {
                        let _ = stream.set_read_timeout(None);
                        let _ = tx.send(Accepted {
                            stream,
                            addr,
                            ticket,
                        });
                    }
                    Ok(Some(Channel::Files)) => match file_channel(stream, &secret, &identity) {
                        Ok((session, conn, socket)) => {
                            if ticket.finish() {
                                log!("file channel from {addr} for session {session}");
                                on_files(session, conn, socket);
                            } else {
                                log!("file channel from {addr} took too long; closed");
                            }
                        }
                        Err(e) => log!("file channel from {addr} failed: {e}"),
                    },
                    Ok(None) => log!("connection from {addr} is not a Floe client; closed"),
                    Err(e) => log!("connection from {addr} sent nothing: {e}"),
                });
            // The connection went with the closure.
            if let Err(e) = spawned {
                log!("no thread for the connection from {addr}: {e}; closed");
            }
        }
    });
    rx
}

/// Runs the handshake of a file channel and reads the session it names.
fn file_channel(
    stream: TcpStream,
    secret: &str,
    identity: &Identity,
) -> Result<(u64, Conn, TcpStream), ProtoError> {
    let socket = stream.try_clone_private()?;
    stream.set_read_timeout(Some(FIRST_BYTES_TIMEOUT))?;
    let mut conn = Conn::server_for(stream, secret, identity, Channel::Files)?;
    let session = session_of(conn.recv()?)?;
    conn.set_read_timeout(None)?;
    socket.set_read_timeout(None)?;
    Ok((session, conn, socket))
}

/// The session the first message on a file channel names.
pub(crate) fn session_of(first: Msg) -> Result<u64, ProtoError> {
    match first {
        Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id,
            ..
        } => Ok(session_id),
        _ => Err(ProtoError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the file channel did not name its session",
        ))),
    }
}

/// What a client sends after copying files is told, by [`FileShare::watch`],
/// with the session of that client.
pub(crate) type Watcher = Arc<dyn Fn(u64, &Finished) -> bool + Send + Sync>;
/// Where a copy received from a client goes, by [`FileShare::deliver_to`].
pub(crate) type Deliver = Arc<dyn Fn(Formats) + Send + Sync>;

#[derive(Default)]
struct Peers {
    /// The file copy of each client with a file channel, by session.
    files: HashMap<u64, Arc<Files>>,
    /// What those clients are called, in lower case.
    names: HashMap<u64, String>,
    watcher: Option<Watcher>,
    left: Left,
}

/// What the clients that went left unfinished, by their name, until
/// something newer is copied. Apart from the [`FileShare`], which goes with
/// the last client.
#[derive(Clone, Default)]
pub(crate) struct Left(Arc<Mutex<Unfinished>>);

#[derive(Default)]
struct Unfinished {
    cuts: HashMap<String, Cut>,
    lost: Option<Lost>,
    /// The clipboard a client offered last, and its number there: for those
    /// that connect, on a server with no clipboard to hold it.
    offer: Option<(u32, Arc<Formats>)>,
}

impl Left {
    /// Something newer was copied: none of it goes again. What of the
    /// clients' came in stays known, for them not to send it again.
    pub(crate) fn clear(&self) {
        let mut left = lock(&self.0);
        let before = std::mem::take(&mut *left);
        let in_here = |(name, c): (&String, &Cut)| {
            let cut = Cut {
                at: c.at,
                unsent: None,
                coming: false,
                came_in: Some(c.came_in?),
            };
            Some((name.clone(), cut))
        };
        left.cuts = before.cuts.iter().filter_map(in_here).collect();
        drop(left);
        drop(before);
    }

    /// Keeps `offer`, the newest, or that there is none to keep.
    pub(crate) fn keep(&self, offer: Option<(u32, Arc<Formats>)>) {
        lock(&self.0).offer = offer;
    }

    pub(crate) fn kept(&self) -> Option<(u32, Arc<Formats>)> {
        lock(&self.0).offer.clone()
    }

    /// Whether a client that is away is to get a copy passed on.
    fn waits(&self) -> bool {
        let left = lock(&self.0);
        let mut unsent = left.cuts.values().filter_map(|c| c.unsent.as_ref());
        unsent.any(|l| l.feed().is_some_and(|f| l.waits_for(f.id())))
            || left.lost.as_ref().is_some_and(Lost::recent)
    }
}

/// A client's copy that was passed on as the connection of that client was
/// lost: it sends the copy again as it comes back ([`again`]), as one of
/// another id, and those it went to may be away then, as when the server's own
/// network was gone.
struct Lost {
    /// The id it came in as.
    id: u64,
    /// The client it came from.
    from: String,
    entries: Arc<[Entry]>,
    /// The clients it was on its way to.
    to: Vec<String>,
    at: Instant,
}

impl Lost {
    fn recent(&self) -> bool {
        self.at.elapsed() < again::KEPT
    }

    /// Whether the copy of `entries` from the client `from` is this one.
    fn is(&self, from: Option<&String>, entries: &[Entry]) -> bool {
        let same = |(a, b): (&Entry, &Entry)| (&a.name, a.size, a.dir) == (&b.name, b.size, b.dir);
        self.recent()
            && Some(&self.from) == from
            && self.entries.len() == entries.len()
            && self.entries.iter().zip(entries).all(same)
    }
}

/// What a client left unfinished as its connection ended.
struct Cut {
    at: Instant,
    /// The copy that was on its way to it.
    unsent: Option<Last>,
    /// One of its own was coming in, which is newer than what the clipboard
    /// here holds.
    coming: bool,
    /// The one of its own that came in last: it may not have heard so.
    came_in: Option<CameIn>,
}

impl Peers {
    /// Tells each client's file copy whether a copy for the clipboard has
    /// somewhere to go here: the clipboard, or without one the other
    /// clients, one of them away maybe ([`Left::waits`]). With neither it
    /// is refused as it is offered (see [`Files::set_clipboard`]).
    fn takes_copies(&self, clipboard: bool) {
        let others = self.files.len() > 1 || self.left.waits();
        for f in self.files.values() {
            f.set_clipboard(clipboard || others);
        }
    }

    fn of(&self, session: u64) -> Option<Arc<Files>> {
        self.files.get(&session).cloned()
    }
}

/// Most ends kept of copies passed on whose ids are not known yet (see
/// [`Passing::coming`]).
const ENDED_KEPT: usize = 64;

/// The copies clients make for the clipboard, passed on to the other
/// clients as copies of their own for the clipboard, whether or not there
/// is a clipboard here to put them on too: each goes on as it comes in,
/// read from where it lands here ([`Files::send_fed`]), and the last bytes
/// of its files, and its end, only once it is in and its SHA-256 checked.
/// One that does not come in is called off where it goes; one that every
/// other client refused is called off where it comes in when there is no
/// clipboard here to take it. Its folder is kept while it is sent (its
/// [`Feed`] holds it: a drag from its client coming in removes the copies
/// before it), and without a clipboard removed once every one of them
/// ended. A newer copy, or a client's newer clipboard offer, calls the
/// ones before off.
#[derive(Default)]
struct Relays {
    /// By the id the copy comes in as.
    copies: HashMap<u64, Relayed>,
    /// How many copies are being passed on whose new ids are not in
    /// `copies` yet.
    starting: usize,
    /// While some are, the copies sent that ended (session, id), oldest
    /// first: one that ended before its id was put in `copies`.
    ended: VecDeque<(u64, u64)>,
}

struct Relayed {
    /// The session of the client it comes from, and what that is called.
    from: u64,
    name: Option<String>,
    /// Still coming in from it.
    coming: bool,
    /// The copies it goes on as are all queued: `going` holds those not
    /// ended.
    passed: bool,
    /// The sessions it is to go on to, as it came.
    to: Vec<u64>,
    /// Its client is gone: [`Lost`] was told then.
    lost: bool,
    /// The copies it goes on as, by the session they go to.
    going: Vec<(u64, u64)>,
    /// Called off: what is sent of it from now on is called off too.
    off: bool,
    /// Came in with no clipboard here: its folder is removed once it went.
    owned: bool,
    /// How it comes in, for the copies it goes on as to read; holds its
    /// folder.
    feed: Arc<Feed>,
}

/// What [`Passing::settle`] does with a copy.
enum Settled {
    Nothing,
    /// It came in, or did not, and every copy of it ended.
    Forget(Relayed),
    /// Every copy of it ended while it comes in from this session, and
    /// nothing here takes it.
    CallOff(u64),
}

/// What the watcher of a client's file copy needs to pass its copies on
/// ([`Relays`]).
#[derive(Clone)]
struct Passing {
    root: PathBuf,
    peers: Weak<Mutex<Peers>>,
    deliver: Arc<Mutex<Option<Deliver>>>,
    relays: Arc<Mutex<Relays>>,
}

impl Passing {
    /// The watcher of the copies of the client of `from`: `hub` first, if
    /// any, then passing them on.
    fn watcher(&self, from: u64, hub: Option<Watcher>) -> clip::files::Watcher {
        let me = self.clone();
        Box::new(move |f| {
            let took = hub.as_ref().is_some_and(|w| w(from, f));
            me.heard(from, f, took)
        })
    }

    /// What the watcher of `from`'s copies does with `f`, which the hub's
    /// took (a drag's) when `took`; returns whether it is taken.
    fn heard(&self, from: u64, f: &Finished, took: bool) -> bool {
        match f {
            Finished::Receiving { id, entries, .. } if !took => self.coming(from, *id, entries),
            Finished::Received { id, .. } if !took => return self.received(from, *id),
            Finished::ReceiveFailed { id, why } => self.not_coming(from, *id, why),
            Finished::Sent { id } | Finished::SendFailed { id, .. } => self.ended(from, *id),
            _ => {}
        }
        took
    }

    /// Copy `id` of `entries` for the clipboard is coming in from `from`,
    /// or more of it came: when there is another client, it goes on to
    /// each as it comes. The copies passed on before are called off.
    fn coming(&self, from: u64, id: u64, entries: &Arc<[Entry]>) {
        if let Some(c) = lock(&self.relays).copies.get(&id) {
            c.feed.progress();
            return;
        }
        let Some(peers) = self.peers.upgrade() else {
            return;
        };
        let source = lock(&peers).of(from);
        // A drag's whose offer says so, before the hub knows of the drag.
        if source.is_some_and(|f| f.coming_drag(id)) {
            return;
        }
        let feed = Feed::new(id, self.root.join(dir_name(id)), entries.clone());
        let (name, targets, waited_for) = {
            let p = lock(&peers);
            let targets: Vec<(u64, Arc<Files>)> = p
                .files
                .iter()
                .filter(|(s, _)| **s != from)
                .map(|(s, f)| (*s, f.clone()))
                .collect();
            let name = p.names.get(&from).cloned();
            // Newer than what the clients that went left; not when this one
            // went meanwhile: then it is what it left.
            let mut waited_for = false;
            if p.files.contains_key(&from) {
                let mut left = lock(&p.left.0);
                let before = std::mem::take(&mut *left);
                let lost = before.lost.filter(|l| l.is(name.as_ref(), entries));
                let there = |n: &String| targets.iter().any(|(s, _)| p.names.get(s) == Some(n));
                for to in lost.into_iter().flat_map(|l| l.to) {
                    if there(&to) {
                        continue;
                    }
                    waited_for = true;
                    let cut = Cut {
                        at: Instant::now(),
                        unsent: Some(Last::waiting(feed.clone())),
                        coming: false,
                        came_in: None,
                    };
                    left.cuts.insert(to, cut);
                }
            }
            p.takes_copies(lock(&self.deliver).is_some());
            (name, targets, waited_for)
        };
        if targets.is_empty() && !waited_for {
            // Nobody to pass it on to. Refused without a clipboard (see
            // `Peers::takes_copies`), but while a client that is away waited
            // for another copy, which this one is newer than.
            if lock(&self.deliver).is_none() {
                log!("copy {id:016x} of session {from}: nobody takes it; called off");
                call_off(&peers, vec![(id, Some(from), Vec::new())]);
            }
            return;
        }
        let older = {
            let mut r = lock(&self.relays);
            if r.copies.contains_key(&id) {
                return;
            }
            let older = off(&mut r);
            r.copies.insert(
                id,
                Relayed {
                    from,
                    name,
                    coming: true,
                    passed: false,
                    to: targets.iter().map(|(s, _)| *s).collect(),
                    lost: false,
                    going: Vec::new(),
                    off: false,
                    owned: false,
                    feed: feed.clone(),
                },
            );
            r.starting += 1;
            older
        };
        call_off(&peers, older);
        // Sent outside the locks: sending calls off the copy sent to the
        // same client before, which this watcher hears at once.
        let mut going = Vec::new();
        for (s, f) in targets {
            if let Some(out) = f.send_fed(feed.clone()) {
                log!(
                    "copy {id:016x} of session {from} coming in: passing it on to session {s} as copy {out:016x} as it comes"
                );
                going.push((s, out));
            }
        }
        let called_off = {
            let mut r = lock(&self.relays);
            let r = &mut *r;
            r.starting -= 1;
            going.retain(|g| match r.ended.iter().position(|e| e == g) {
                Some(i) => {
                    r.ended.remove(i);
                    false
                }
                None => true,
            });
            if r.starting == 0 {
                r.ended.clear();
            }
            match r.copies.get_mut(&id) {
                Some(c) => {
                    let called_off = if c.off { going.clone() } else { Vec::new() };
                    c.going.extend(going);
                    c.passed = true;
                    called_off
                }
                // Forgotten meanwhile: what went goes too.
                None => going,
            }
        };
        if !called_off.is_empty() {
            call_off(&peers, vec![(id, None, called_off)]);
        }
        self.settle(id);
    }

    /// The client of `to` has a file channel again: the copy passed on that
    /// was cut off with the one before goes again, from its start.
    fn again(&self, to: u64, f: &Files) {
        let Some(feed) = f.feed_again() else {
            return;
        };
        let id = feed.id();
        lock(&self.relays).starting += 1;
        let out = f.send_again();
        let called_off = {
            let mut r = lock(&self.relays);
            let r = &mut *r;
            r.starting -= 1;
            let ended = r
                .ended
                .iter()
                .position(|e| Some(*e) == out.map(|out| (to, out)));
            if let Some(i) = ended {
                r.ended.remove(i);
            }
            if r.starting == 0 {
                r.ended.clear();
            }
            match out.filter(|_| ended.is_none()) {
                Some(out) => {
                    // Forgotten when it is in, and nothing of it was going.
                    let c = r.copies.entry(id).or_insert_with(|| Relayed {
                        from: 0,
                        name: None,
                        coming: false,
                        passed: true,
                        to: Vec::new(),
                        lost: false,
                        going: Vec::new(),
                        off: false,
                        owned: false,
                        feed,
                    });
                    c.going.push((to, out));
                    c.off.then_some((to, out))
                }
                None => None,
            }
        };
        if let Some(going) = called_off
            && let Some(peers) = self.peers.upgrade()
        {
            call_off(&peers, vec![(id, None, vec![going])]);
        }
        self.settle(id);
    }

    /// The client of `session` is gone: what was coming in from it and goes
    /// on was cut off with it, see [`Lost`]. The threads of its file channel
    /// may tell so only after it is back and sends that again.
    fn gone(&self, p: &Peers, session: u64) {
        let mut r = lock(&self.relays);
        for (id, c) in &mut r.copies {
            if c.from == session && c.coming && !c.off {
                c.lost = true;
                if let Some(name) = c.name.clone() {
                    Passing::lost(p, *id, name, c);
                }
            }
        }
    }

    /// Copy `id`, `c`, from the client `from` was cut off with the connection
    /// of that client: see [`Lost`].
    fn lost(p: &Peers, id: u64, from: String, c: &Relayed) {
        let mut left = lock(&p.left.0);
        let waits = p.files.iter().filter(|(_, f)| f.waits_for(id));
        let waits = waits.map(|(s, _)| s);
        let queued = c.to.iter().filter(|_| !c.passed);
        let there = c.going.iter().map(|(s, _)| s).chain(queued).chain(waits);
        let mut to: Vec<String> = there.filter_map(|s| p.names.get(s).cloned()).collect();
        for (name, cut) in &mut left.cuts {
            if cut.unsent.take_if(|l| l.waits_for(id)).is_some() {
                to.push(name.clone());
            }
        }
        if let Some(before) = left.lost.take_if(|l| l.id == id) {
            to.extend(before.to);
        }
        to.sort_unstable();
        to.dedup();
        if !to.is_empty() {
            left.lost = Some(Lost {
                id,
                from,
                entries: c.feed.entries().into(),
                to,
                at: Instant::now(),
            });
        }
    }

    /// Copy `id` from `from` did not come in: called off where it went on.
    fn not_coming(&self, from: u64, id: u64, why: &str) {
        let cut_off = Reason::of(why) == Reason::ConnectionLost;
        let peers = self.peers.upgrade();
        let (going, feed) = {
            let p = peers.as_deref().map(lock);
            let mut r = lock(&self.relays);
            let Some(c) = r.copies.get_mut(&id).filter(|c| c.from == from && c.coming) else {
                return;
            };
            c.coming = false;
            let name = c.name.take().filter(|_| !c.off);
            if let Some(p) = &p {
                // Told as its client went, and taken up or given up since.
                let told = c.lost && lock(&p.left.0).lost.as_ref().is_none_or(|l| l.id != id);
                if !cut_off {
                    lock(&p.left.0).lost.take_if(|l| l.id == id);
                } else if let Some(name) = name
                    && !told
                {
                    Passing::lost(p, id, name, c);
                }
            }
            (c.going.clone(), c.feed.clone())
        };
        log!("copy {id:016x} of session {from} did not come in ({why}): not passed on");
        // Called off before the feed fails, so that each stops as called
        // off rather than as a copy whose files could not be read.
        if let Some(peers) = peers {
            call_off(&peers, vec![(id, None, going)]);
        }
        feed.fail(why);
        self.settle(id);
    }

    /// Copy `id` from `from` is in and checked: what goes on of it gets
    /// its end. Taken (true), so that it goes nowhere here, when there is
    /// no clipboard here.
    fn received(&self, from: u64, id: u64) -> bool {
        let taken = lock(&self.deliver).is_none();
        {
            let mut r = lock(&self.relays);
            let Some(c) = r.copies.get_mut(&id).filter(|c| c.from == from && c.coming) else {
                return false;
            };
            c.coming = false;
            c.owned = taken;
            c.feed.done();
        }
        if let Some(peers) = self.peers.upgrade() {
            lock(&lock(&peers).left.0).lost.take_if(|l| l.id == id);
        }
        log!("copy {id:016x} of session {from} in: its end goes on to the other clients");
        self.settle(id);
        taken
    }

    /// Copy `id` sent to the client of `to` ended, sent whole or not.
    fn ended(&self, to: u64, id: u64) {
        let copy = {
            let mut r = lock(&self.relays);
            let hit = r.copies.iter_mut().find_map(|(copy, c)| {
                let i = c.going.iter().position(|g| *g == (to, id))?;
                c.going.remove(i);
                Some(*copy)
            });
            match hit {
                Some(copy) => copy,
                None => {
                    if r.starting > 0 {
                        if r.ended.len() >= ENDED_KEPT {
                            r.ended.pop_front();
                        }
                        r.ended.push_back((to, id));
                    }
                    return;
                }
            }
        };
        self.settle(copy);
    }

    /// Whether a client copy `id` was going on to gets it once it is back.
    fn waited_for(&self, id: u64) -> bool {
        self.peers.upgrade().is_some_and(|peers| {
            let p = lock(&peers);
            let left = lock(&p.left.0);
            let mut unsent = left.cuts.values().filter_map(|c| c.unsent.as_ref());
            unsent.any(|l| l.waits_for(id)) || p.files.values().any(|f| f.waits_for(id))
        })
    }

    /// Lets go of the folder of copy `id`, which came in and went on, once
    /// it does not go again anywhere: soon, unless it was cut off somewhere.
    fn let_go_later(&self, id: u64) {
        let dir = self.root.join(dir_name(id));
        if !again::holds(&dir) {
            return;
        }
        let peers = self.peers.clone();
        let spawned = thread::Builder::new()
            .name("files-kept".into())
            .spawn(move || {
                thread::sleep(again::UNHEARD);
                if let Some(peers) = peers.upgrade() {
                    let all: Vec<Arc<Files>> = lock(&peers).files.values().cloned().collect();
                    all.iter().for_each(|f| f.got_there(id));
                }
                if again::holds(&dir) {
                    thread::sleep(again::KEPT.saturating_sub(again::UNHEARD));
                    again::let_go(&dir);
                }
            });
        if spawned.is_err() {
            again::let_go(&self.root.join(dir_name(id)));
        }
    }

    /// Forgets copy `id` once it came in, or did not, and every copy of it
    /// ended, removing its folder when it is the relay's; calls it off
    /// where it comes in when every copy of it ended before and there is
    /// no clipboard here to take it, nor a client away that waits for it.
    fn settle(&self, id: u64) {
        let taken = lock(&self.deliver).is_some() || self.waited_for(id);
        let next = {
            let mut r = lock(&self.relays);
            match r.copies.get(&id) {
                Some(c) if !c.passed || !c.going.is_empty() => Settled::Nothing,
                Some(c) if c.coming && taken => Settled::Nothing,
                Some(c) if c.coming => Settled::CallOff(c.from),
                Some(_) => r
                    .copies
                    .remove(&id)
                    .map_or(Settled::Nothing, Settled::Forget),
                None => Settled::Nothing,
            }
        };
        match next {
            Settled::Nothing => {}
            Settled::CallOff(from) => {
                log!(
                    "copy {id:016x} of session {from}: no other client takes it, and there is no clipboard here; called off"
                );
                if let Some(peers) = self.peers.upgrade() {
                    call_off(&peers, vec![(id, Some(from), Vec::new())]);
                }
            }
            Settled::Forget(c) => {
                log!("copy {id:016x} of session {}: passing it on ended", c.from);
                if c.owned {
                    removed(self.root.join(dir_name(id)), c);
                }
                self.let_go_later(id);
            }
        }
    }
}

/// Marks every copy in `r` called off; returns what to call off of each:
/// its id, the session it is coming in from, and the copies it went on as.
fn off(r: &mut Relays) -> Vec<(u64, Option<u64>, Vec<(u64, u64)>)> {
    r.copies
        .iter_mut()
        .map(|(id, c)| {
            c.off = true;
            (*id, c.coming.then_some(c.from), c.going.clone())
        })
        .collect()
}

/// Calls off the copies `which` lists (see [`off`]) where they come in and
/// where they go. Their ends tell [`Passing`].
fn call_off(peers: &Mutex<Peers>, which: Vec<(u64, Option<u64>, Vec<(u64, u64)>)>) {
    let mut off = Vec::new();
    {
        let p = lock(peers);
        for (id, coming, going) in which {
            if let Some(f) = coming.and_then(|s| p.of(s)) {
                off.push((f, id, true));
            }
            for (s, out) in going {
                if let Some(f) = p.of(s) {
                    off.push((f, out, false));
                }
            }
        }
    }
    for (f, id, coming) in off {
        if coming {
            f.cancel_copy(id);
        } else {
            f.cancel_sending(id);
        }
    }
}

/// Lets go of the folder `dir` of copy `c` passed on, and removes it, on a
/// thread of its own: the watcher must not wait for a large one.
fn removed(dir: PathBuf, c: Relayed) {
    drop(c.feed);
    let slot = Arc::new(Mutex::new(Some(dir)));
    let theirs = slot.clone();
    let spawned = thread::Builder::new()
        .name("files-rm".into())
        .spawn(move || {
            if let Some(d) = lock(&theirs).take() {
                remove_dir(&d);
            }
        });
    if spawned.is_err()
        && let Some(d) = lock(&slot).take()
    {
        remove_dir(&d);
    }
}

/// The file channels [`FileShare::quit_all`] closes: nothing is sent, and it
/// ends once all are closed.
pub(crate) struct Quitting(mpsc::Receiver<()>);

impl Quitting {
    /// Waits at most `most` for all of them to close; whether they did.
    pub(crate) fn wait(&self, most: Duration) -> bool {
        self.0.recv_timeout(most) == Err(mpsc::RecvTimeoutError::Disconnected)
    }
}

/// File copy with every client, each over its own file channel. Received
/// copies all go into folders under one root.
pub(crate) struct FileShare {
    root: PathBuf,
    peers: Arc<Mutex<Peers>>,
    deliver: Arc<Mutex<Option<Deliver>>>,
    /// The clipboard, when it takes copies before they are in.
    paste: Mutex<Option<Arc<dyn Paste>>>,
    relays: Arc<Mutex<Relays>>,
    /// The `seq` of the next clipboard change the clients hear of from
    /// here, a copy sent to them among them (see `Files::with_changes`).
    changes: Arc<AtomicU32>,
    /// The copies sent to the clients are paced ([`FileShare::pace`]).
    paced: AtomicBool,
    /// The pace of the copies to all the clients together, as they leave
    /// through the same link.
    link: Arc<LinkPace>,
}

impl FileShare {
    pub(crate) fn new(root: PathBuf) -> FileShare {
        FileShare {
            root,
            peers: Arc::default(),
            deliver: Arc::default(),
            paste: Mutex::default(),
            relays: Arc::default(),
            changes: Arc::default(),
            paced: AtomicBool::new(false),
            link: Arc::default(),
        }
    }

    /// Numbers the copies sent to the clients with `changes`, in place of
    /// a count of its own: the server's clipboard changes and the offers
    /// the hub passes on take theirs from it too.
    pub(crate) fn numbered(mut self, changes: Arc<AtomicU32>) -> FileShare {
        self.changes = changes;
        self
    }

    /// Takes what the clients of a share before this one left unfinished.
    pub(crate) fn leaving(self, left: Left) -> FileShare {
        lock(&self.peers).left = left;
        self
    }

    pub(crate) fn left(&self) -> Left {
        lock(&self.peers).left.clone()
    }

    fn passing(&self) -> Passing {
        Passing {
            root: self.root.clone(),
            peers: Arc::downgrade(&self.peers),
            deliver: self.deliver.clone(),
            relays: self.relays.clone(),
        }
    }

    /// Received copies go to `deliver` (the clipboard) from now on; with
    /// `None` there is no clipboard, and copies for it only go on to the
    /// other clients ([`Relays`]), or are refused as they are offered when
    /// there is none (see [`Files::set_clipboard`]).
    pub(crate) fn deliver_to(&self, deliver: Option<Deliver>) {
        let p = lock(&self.peers);
        p.takes_copies(deliver.is_some());
        *lock(&self.deliver) = deliver;
    }

    /// Received copies go on `paste` as they start coming in, from now on
    /// (see `clip::files::paste`); with `None` once they are in.
    pub(crate) fn paste_to(&self, paste: Option<Arc<dyn Paste>>) {
        let p = lock(&self.peers);
        for f in p.files.values() {
            f.paste_to(paste.clone());
        }
        *lock(&self.paste) = paste;
    }

    /// Paces the copies sent to every client while `paced` (see
    /// `Files::set_paced`): for while the cursor is on a client, as they
    /// all leave through the same link.
    pub(crate) fn pace(&self, paced: bool) {
        let p = lock(&self.peers);
        self.paced.store(paced, Ordering::Release);
        for f in p.files.values() {
            f.set_paced(paced);
        }
    }

    /// Calls `watcher` with every copy that ends, with any client, and the
    /// session of that client.
    pub(crate) fn watch(&self, watcher: Option<Watcher>) {
        let passing = self.passing();
        let mut p = lock(&self.peers);
        for (s, f) in &p.files {
            f.watch(passing.watcher(*s, watcher.clone()));
        }
        p.watcher = watcher;
    }

    /// Copies files with the client of `session` over `conn`, a file channel
    /// whose stream `socket` is a clone of, from now on; closes its one
    /// before.
    pub(crate) fn attach(&self, session: u64, conn: Conn, socket: TcpStream) {
        let f = {
            let passing = self.passing();
            let mut p = lock(&self.peers);
            let watcher = p.watcher.clone();
            let deliver = self.deliver.clone();
            let f = p
                .files
                .entry(session)
                .or_insert_with(|| {
                    let f = Files::with_changes(
                        self.root.clone(),
                        Box::new(move |formats| {
                            let d = lock(&deliver).clone();
                            match d {
                                Some(d) => d(formats),
                                None => log!("received files not put anywhere: no clipboard"),
                            }
                        }),
                        self.changes.clone(),
                    );
                    f.watch(passing.watcher(session, watcher));
                    f.paste_to(lock(&self.paste).clone());
                    f.set_paced(self.paced.load(Ordering::Acquire));
                    f.pace_with(self.link.clone());
                    Arc::new(f)
                })
                .clone();
            p.takes_copies(lock(&self.deliver).is_some());
            f
        };
        if let Err(e) = f.attach(conn, socket) {
            log!("file channel of session {session}: {e}");
        }
    }

    /// The client of `session`, called `name`, has a file channel: what was
    /// on its way to it as its connection before was lost goes again.
    pub(crate) fn back(&self, session: u64, name: &str) {
        let (f, unsent, came_in) = {
            let mut p = lock(&self.peers);
            let name = name.to_lowercase();
            p.names.insert(session, name.clone());
            let mut left = lock(&p.left.0);
            let cut = left.cuts.get_mut(&name);
            let (unsent, came_in) = cut.map_or((None, None), |c| (c.unsent.take(), c.came_in));
            (p.of(session), unsent, came_in)
        };
        let Some(f) = f else {
            return;
        };
        if let Some(copy) = came_in {
            f.say_in(copy);
        }
        if let Some(last) = unsent {
            f.take_up(last);
        }
        if f.feed_again().is_none() {
            return f.send_again_soon();
        }
        let (passing, f) = (self.passing(), Arc::downgrade(&f));
        let spawned = thread::Builder::new()
            .name("files-resend".into())
            .spawn(move || {
                thread::sleep(again::SETTLES);
                if let Some(f) = f.upgrade() {
                    passing.again(session, &f);
                }
            });
        if let Err(e) = spawned {
            log!("the copy cut off does not go again: {e}");
        }
    }

    /// Whether the client called `name` was sending a copy for the clipboard
    /// as its connection was lost, and nothing was copied since: it holds
    /// something newer than the clipboard here.
    pub(crate) fn was_sending(&self, name: &str) -> bool {
        let p = lock(&self.peers);
        let left = lock(&p.left.0);
        let cut = left.cuts.get(&name.to_lowercase());
        cut.is_some_and(|c| c.coming && c.at.elapsed() < again::KEPT)
    }

    /// [`FileShare::forget`] of the client called `name`, which may come
    /// back: see [`FileShare::back`].
    pub(crate) fn gone(&self, session: u64, name: &str) {
        let p = lock(&self.peers);
        self.passing().gone(&p, session);
        if let Some(f) = p.of(session) {
            let mut left = lock(&p.left.0);
            let name = name.to_lowercase();
            let before = left
                .cuts
                .remove(&name)
                .filter(|c| c.at.elapsed() < again::KEPT);
            let before = before.map(|c| (c.unsent, c.coming, c.came_in));
            let before = before.unwrap_or_default();
            let cut = Cut {
                at: Instant::now(),
                unsent: f.unsent().or(before.0),
                coming: f.clip_coming().unwrap_or(before.1),
                came_in: f.came_in().or(before.2),
            };
            if cut.unsent.is_some() || cut.coming || cut.came_in.is_some() {
                left.cuts.retain(|_, c| c.at.elapsed() < again::KEPT);
                left.cuts.insert(name, cut);
            }
        }
        // With the lock held since: a copy of it that starts just now finds
        // it here with nothing noted, or gone.
        self.forget_in(p, session);
    }

    /// Something newer was copied: what the clients that went left does not
    /// go again.
    fn newer(&self) {
        self.left().clear();
    }

    /// Closes the file channel of the client of `session`, calling off its
    /// copies, without waiting for it to close ([`close_aside`]).
    #[cfg(test)]
    pub(crate) fn forget(&self, session: u64) {
        self.forget_in(lock(&self.peers), session);
    }

    fn forget_in(&self, mut p: MutexGuard<'_, Peers>, session: u64) {
        let gone = p.files.remove(&session);
        p.names.remove(&session);
        p.takes_copies(lock(&self.deliver).is_some());
        drop(p);
        close_aside(gone.into_iter().collect());
    }

    /// Closes every file channel as the program ends: the copies on their
    /// way are told as dropped for that (see `Files::quit`). Each on a
    /// thread of its own, as closing one waits for its threads, which may be
    /// held up; [`Quitting`] tells when all are closed.
    pub(crate) fn quit_all(&self) -> Quitting {
        let (closing, closed) = mpsc::channel();
        for f in self.all() {
            let closing = closing.clone();
            let spawned = thread::Builder::new()
                .name("files-quit".into())
                .spawn(move || {
                    f.quit();
                    drop(closing);
                });
            if let Err(e) = spawned {
                log!("no thread to close a file channel on: {e}");
            }
        }
        Quitting(closed)
    }

    /// [`Files::sending`] of copy `id` to the client of `session`. Takes no
    /// reference to a file copy, as [`FileShare::any_attached`].
    pub(crate) fn sending(&self, session: u64, id: u64) -> Option<u64> {
        let p = lock(&self.peers);
        p.files.get(&session).and_then(|f| f.sending(id))
    }

    /// Closes every file channel.
    pub(crate) fn close_all(&self) {
        let all: Vec<Arc<Files>> = lock(&self.peers).files.drain().map(|(_, f)| f).collect();
        drop(all);
    }

    /// [`FileShare::close_all`] without waiting for the channels to close
    /// ([`close_aside`]).
    pub(crate) fn close_all_aside(&self) {
        close_aside(lock(&self.peers).files.drain().map(|(_, f)| f).collect());
    }

    /// The file copy with the client of `session`, if it has a channel.
    pub(crate) fn of(&self, session: u64) -> Option<Arc<Files>> {
        lock(&self.peers).files.get(&session).cloned()
    }

    fn all(&self) -> Vec<Arc<Files>> {
        lock(&self.peers).files.values().cloned().collect()
    }

    /// Whether any client has a file channel. Takes no reference to a
    /// file copy: one taken here may be the last, and closing it would
    /// wait for its channel's threads (the caller may be a hook).
    pub(crate) fn any_attached(&self) -> bool {
        lock(&self.peers).files.values().any(|f| f.attached())
    }

    /// Sends files copied here to every client, and calls off the copies for
    /// the clipboard coming in from them, which are older, but those a paste
    /// reads; a drag's goes on.
    pub(crate) fn send_to_all(&self, paths: Vec<std::path::PathBuf>) {
        self.newer();
        let all = self.all();
        for f in &all {
            f.cancel_incoming();
        }
        if all.is_empty() {
            log!("files copied, but no client has a file channel; not sent");
            clip::files_not_shared(&paths);
            clip::files::report(&clip::files::Notice::NotSent {
                why: clip::files::Reason::NoChannel,
            });
        }
        for f in all {
            f.send(paths.clone());
        }
    }

    /// A newer clipboard change here, numbered `seq`: calls off copies for
    /// the clipboard on their way, both ways, but those a paste reads
    /// (going out, the client calls off those it offered when it hears of
    /// the change); a drag's goes on.
    pub(crate) fn cancel_all(&self, seq: u32) {
        self.newer();
        for f in self.all() {
            f.cancel_outgoing(seq);
            f.cancel_incoming();
        }
    }

    /// The client of `session` offered its clipboard change `seq`
    /// (`ClipOffer`): false when files it copied after it came first, and
    /// the offer is to be dropped. Else calls off the copies for the
    /// clipboard coming in from it that it offered before the change, and
    /// those coming in from the other clients, but those a paste reads; a
    /// drag's goes on.
    pub(crate) fn clip_from(&self, session: u64, seq: u32) -> bool {
        let all: Vec<(u64, Arc<Files>)> = lock(&self.peers)
            .files
            .iter()
            .map(|(s, f)| (*s, f.clone()))
            .collect();
        if let Some((_, f)) = all.iter().find(|(s, _)| *s == session)
            && !f.peer_change(seq)
        {
            return false;
        }
        self.newer();
        for (s, f) in &all {
            if *s != session {
                f.cancel_incoming();
            }
        }
        true
    }

    /// Calls off copy `id` wherever it is being sent.
    pub(crate) fn cancel_sending(&self, id: u64) {
        for f in self.all() {
            f.cancel_sending(id);
        }
    }

    /// A client offered a newer clipboard: calls off the copies passed on
    /// from one client to the others ([`Relays`]), where they come in and
    /// where they go.
    pub(crate) fn cancel_relays(&self) {
        let which = off(&mut lock(&self.relays));
        call_off(&self.peers, which);
    }
}

impl Drop for FileShare {
    fn drop(&mut self) {
        self.close_all();
    }
}

/// Closes the file channels of `files` on a thread of their own, as the
/// last references to them go: closing one waits for its threads, which
/// may be listing a large folder or waiting on the clipboard, and the
/// hub, which lets go of them, is not to wait.
fn close_aside(files: Vec<Arc<Files>>) {
    if files.is_empty() {
        return;
    }
    let spawned = thread::Builder::new()
        .name("files-close".into())
        .spawn(move || drop(files));
    if let Err(e) = spawned {
        log!("no thread to close file channels on: {e}; closed as they were let go of");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::atomic::AtomicU64;

    fn test_identity() -> Arc<Identity> {
        Arc::new(Identity::generate().unwrap())
    }

    /// What a client sends first on a file channel for session `id`.
    fn named(id: u64) -> Msg {
        Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id: id,
            app: proto::APP_VERSION.into(),
        }
    }

    #[test]
    fn a_file_channel_without_the_pairing_secret_never_reaches_the_file_copy() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (files_tx, files_rx) = mpsc::channel();
        let files_tx = Mutex::new(files_tx);
        let _incoming = listen(
            listener,
            "pw".into(),
            test_identity(),
            Arc::default(),
            move |s, _, _| {
                let _ = files_tx.lock().unwrap().send(s);
            },
        );
        // The handshake (CPace over the secret) fails on both ends, so no
        // offer can follow.
        let s = TcpStream::connect(addr).unwrap();
        let mut raw = s.try_clone().unwrap();
        // Set now: macOS refuses it once the server closed the connection.
        raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let e = Conn::client_for(s, "not-the-secret", None, Channel::Files).err();
        println!("client with another secret: {e:?}");
        assert!(matches!(e, Some(ProtoError::SecretMismatch)), "{e:?}");
        // Bytes sent anyway after the failed handshake go nowhere.
        let _ = io::Write::write_all(&mut raw, &[0u8; 64]);
        let mut buf = [0u8; 16];
        let r = io::Read::read(&mut raw, &mut buf);
        let closed = match &r {
            Ok(0) => true,
            Ok(_) => false,
            Err(e) => !matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
        };
        assert!(closed, "the server closed the connection: {r:?}");
        assert!(
            files_rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "no file channel was handed to the file copy"
        );
    }

    #[test]
    fn a_file_channel_that_does_not_name_its_session_is_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (files_tx, files_rx) = mpsc::channel();
        let files_tx = Mutex::new(files_tx);
        let _incoming = listen(
            listener,
            "pw".into(),
            test_identity(),
            Arc::default(),
            move |s, _, _| {
                let _ = files_tx.lock().unwrap().send(s);
            },
        );
        let s = TcpStream::connect(addr).unwrap();
        let mut c = Conn::client_for(s, "pw", None, Channel::Files).unwrap();
        c.send(&Msg::Bye).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert!(c.recv().is_err(), "closed");
        assert!(files_rx.recv_timeout(Duration::from_millis(100)).is_err());
    }

    #[test]
    fn control_and_file_channels_are_told_apart() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (files_tx, files_rx) = mpsc::channel();
        let files_tx = Mutex::new(files_tx);
        let incoming = listen(
            listener,
            "pw".into(),
            test_identity(),
            Arc::default(),
            move |session, conn, socket| {
                let _ = files_tx.lock().unwrap().send((session, conn, socket));
            },
        );

        let file = thread::spawn(move || {
            let s = TcpStream::connect(addr).unwrap();
            let mut c = Conn::client_for(s, "pw", None, Channel::Files).unwrap();
            c.send(&named(7)).unwrap();
            c.send(&proto::Msg::Bye).unwrap();
            c
        });
        let (session, mut conn, _socket) = files_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(session, 7);
        assert_eq!(conn.recv().unwrap(), proto::Msg::Bye);
        let _client = file.join().unwrap();

        let control = thread::spawn(move || {
            let s = TcpStream::connect(addr).unwrap();
            Conn::client(s, "pw", None).map(|_| ())
        });
        let stream = incoming
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .stream;
        let server = Conn::server(stream, "pw", &Identity::generate().unwrap()).unwrap();
        control.join().unwrap().unwrap();
        assert!(server.peer_addr().is_ok());

        let mut junk = TcpStream::connect(addr).unwrap();
        io::Write::write_all(&mut junk, b"GET / HTTP/1.0\r\n\r\n").unwrap();
        drop(junk);
        assert!(incoming.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(files_rx.recv_timeout(Duration::from_millis(10)).is_err());
    }

    #[test]
    fn a_file_channel_stays_open_while_nothing_is_sent() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (files_tx, files_rx) = mpsc::channel();
        let files_tx = Mutex::new(files_tx);
        let _incoming = listen(
            listener,
            "pw".into(),
            test_identity(),
            Arc::default(),
            move |session, conn, socket| {
                let _ = files_tx.lock().unwrap().send((session, conn, socket));
            },
        );
        let file = thread::spawn(move || {
            let s = TcpStream::connect(addr).unwrap();
            let mut c = Conn::client_for(s, "pw", None, Channel::Files).unwrap();
            c.send(&named(1)).unwrap();
            // Longer than every timeout used while the channel was set up,
            // with the server already waiting to read.
            thread::sleep(FIRST_BYTES_TIMEOUT + Duration::from_secs(1));
            c.send(&proto::Msg::Bye).unwrap();
            c
        });
        let (_, conn, _socket) = files_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (mut reader, _writer) = conn.split();
        assert_eq!(reader.recv().unwrap(), proto::Msg::Bye);
        let _client = file.join().unwrap();
    }

    /// [`Pending::admit`] for tests that end no handshake.
    fn admit(p: &mut Pending, ip: IpAddr) -> Option<u64> {
        p.admit(ip, SharedPhase::default())
    }

    #[test]
    fn pending_connections_are_capped_in_all_and_per_address() {
        const MOST: usize = MAX_PENDING - KEPT_FOR_KNOWN;
        let mut p = Pending::default();
        let ip = |n: u8| IpAddr::from([192, 0, 2, n]);
        let first = admit(&mut p, ip(1)).unwrap();
        for _ in 1..MAX_PENDING_PER_IP {
            assert!(admit(&mut p, ip(1)).is_some());
        }
        assert!(admit(&mut p, ip(1)).is_none());
        p.release(first);
        assert!(admit(&mut p, ip(1)).is_some());
        for n in 0..100 {
            assert!(admit(&mut p, ip(10 + n)).is_some());
            assert!(p.waiting.len() <= MOST);
        }
        assert_eq!(p.waiting.len(), MOST);
        // One that gave way is not counted off again as it ends.
        p.release(first);
        assert_eq!(p.waiting.len(), MOST);
    }

    #[test]
    fn a_few_addresses_do_not_keep_a_client_out_of_a_server_just_started() {
        let mut p = Pending::default();
        let phases: Vec<_> = (0..MAX_PENDING - KEPT_FOR_KNOWN)
            .map(|n| {
                let phase = SharedPhase::default();
                let from = IpAddr::from([192, 0, 2, 1 + (n / MAX_PENDING_PER_IP) as u8]);
                p.admit(from, phase.clone()).unwrap();
                phase
            })
            .collect();
        let expired = || {
            let ended = phases.iter().map(|p| *lock(&p.0) == Phase::Expired);
            ended.collect::<Vec<_>>()
        };
        assert!(!expired().contains(&true));
        let client = SharedPhase::default();
        let at = IpAddr::from([198, 51, 100, 5]);
        assert!(p.admit(at, client.clone()).is_some());
        // The oldest gave way, and those that come next get the room of the
        // ones there are many of, not the client's.
        assert!(expired()[0] && !expired()[1..].contains(&true));
        for n in 1..=6 {
            assert!(admit(&mut p, IpAddr::from([203, 0, 113, n])).is_some());
        }
        assert!(*lock(&client.0) == Phase::Handshake);
        assert_eq!(expired().iter().filter(|e| **e).count(), 7);
    }

    #[test]
    fn a_connection_that_gives_way_is_closed_and_does_not_finish() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut far = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (near, addr) = listener.accept().unwrap();
        let pending = Arc::new(Mutex::new(Pending::default()));
        let ticket = Ticket::issue(&pending, &near, addr.ip()).unwrap();
        assert!(lock(&pending).give_way());
        far.set_read_timeout(Some(HANDSHAKE_DEADLINE / 2)).unwrap();
        assert_eq!(io::Read::read(&mut far, &mut [0; 1]).unwrap(), 0);
        assert!(!ticket.finish());
        assert!(!lock(&pending).give_way(), "none left");
    }

    #[test]
    fn ipv6_addresses_count_by_their_64_and_known_ones_have_room() {
        let mut p = Pending::default();
        let v6 = |hi: u16, lo: u16| IpAddr::from([0x2001, 0xdb8, 0, hi, 0, 0, 0, lo]);
        // One computer with many addresses of its /64.
        let first = admit(&mut p, v6(1, 0)).unwrap();
        for lo in 1..MAX_PENDING_PER_IP as u16 {
            assert!(admit(&mut p, v6(1, lo)).is_some());
        }
        assert!(admit(&mut p, v6(1, 999)).is_none(), "the same /64");
        assert!(admit(&mut p, v6(2, 1)).is_some(), "another /64");
        p.release(first);
        assert!(admit(&mut p, v6(1, 42)).is_some());
        let mapped: IpAddr = "::ffff:192.0.2.1".parse().unwrap();
        assert_eq!(source(mapped), IpAddr::from([192, 0, 2, 1]));

        // Strangers fill all but the room kept for known clients, whose
        // connections give way to none of theirs.
        let client = IpAddr::from([198, 51, 100, 5]);
        let mut p = Pending::default();
        p.knows(client);
        for n in 0..100 {
            assert!(admit(&mut p, IpAddr::from([192, 0, 2, n])).is_some());
        }
        assert_eq!(p.waiting.len(), MAX_PENDING - KEPT_FOR_KNOWN);
        for _ in 0..KEPT_FOR_KNOWN {
            assert!(admit(&mut p, client).is_some());
        }
        assert!(admit(&mut p, client).is_none(), "its own limit");
        for n in 100..200 {
            assert!(admit(&mut p, IpAddr::from([192, 0, 2, n])).is_some());
        }
        assert_eq!(p.count(client), MAX_PENDING_PER_IP);
        assert_eq!(p.waiting.len(), MAX_PENDING);

        // The one heard of longest ago is forgotten first.
        let mut p = Pending::default();
        let seen = |n: u16| v6(n, 0);
        for n in 0..=MAX_KNOWN as u16 {
            p.knows(seen(n));
        }
        assert_eq!(p.known.len(), MAX_KNOWN);
        assert!(!p.known.contains(&seen(0)));
        assert!(p.known.contains(&seen(1)));
    }

    #[test]
    fn a_ninth_pending_connection_from_one_address_is_closed_at_once() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _incoming = listen(
            listener,
            "pw".into(),
            test_identity(),
            Arc::default(),
            |_, _, _| {},
        );
        // Connected, and saying nothing.
        let _idle: Vec<TcpStream> = (0..8).map(|_| TcpStream::connect(addr).unwrap()).collect();
        let mut ninth = TcpStream::connect(addr).unwrap();
        ninth
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let started = std::time::Instant::now();
        let r = io::Read::read(&mut ninth, &mut [0u8; 1]);
        let took = started.elapsed();
        assert!(
            matches!(&r, Ok(0))
                || r.as_ref().is_err_and(|e| matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                )),
            "the ninth connection is still open: {r:?} after {took:?}"
        );
        assert!(took < Duration::from_secs(1), "{took:?}");
    }

    /// What `ends` tells next, of a copy of which `came` bytes are there.
    /// However slow a busy computer is, it is waited for while more come:
    /// 10 s without any, or two minutes in all, are too long.
    fn next_while_it_comes<T>(ends: &Receiver<T>, came: impl Fn() -> u64) -> T {
        let since = Instant::now();
        let (mut had, mut grew) = (came(), since);
        loop {
            match ends.recv_timeout(Duration::from_millis(100)) {
                Ok(e) => return e,
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("nobody tells its end"),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            let now = came();
            if now > had {
                (had, grew) = (now, Instant::now());
            }
            let (still, all) = (grew.elapsed(), since.elapsed());
            assert!(
                still < Duration::from_secs(10) && all < Duration::from_secs(120),
                "no end after {all:?}: {had} bytes came, none for {still:?}"
            );
        }
    }

    #[test]
    fn a_newer_clipboard_change_calls_off_a_clipboard_copy_but_not_a_drag() {
        let dir = std::env::temp_dir().join(format!(
            "floe-filelink-test-cancel-all-{}-{:x}",
            std::process::id(),
            clip::files::copy_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.bin");
        std::fs::write(&big, vec![1u8; 64 << 20]).unwrap();
        for drag in [true, false] {
            let share = FileShare::new(dir.join(format!("in-{drag}")));
            let (tx, ended) = mpsc::channel();
            let tx = Mutex::new(tx);
            share.watch(Some(Arc::new(move |_, f: &Finished| {
                if matches!(f, Finished::Sent { .. } | Finished::SendFailed { .. }) {
                    let _ = lock(&tx).send(f.clone());
                }
                false
            })));
            // Nobody reads the far end yet, so the copy cannot be all sent
            // before the clipboard changes.
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let accept = thread::spawn(move || {
                let (s, _) = listener.accept().unwrap();
                Channel::peek(&s, Duration::from_secs(5)).unwrap();
                // As the server does: the wait of `peek` would close the
                // channel once the far end sent nothing for that long.
                s.set_read_timeout(None).unwrap();
                let socket = s.try_clone().unwrap();
                (
                    Conn::server_for(s, "pw", &Identity::generate().unwrap(), Channel::Files)
                        .unwrap(),
                    socket,
                )
            });
            let s = TcpStream::connect(addr).unwrap();
            let mut client = Conn::client_for(s, "pw", None, Channel::Files).unwrap();
            let (conn, socket) = accept.join().unwrap();
            share.attach(1, conn, socket);
            if drag {
                let id = clip::files::copy_id();
                assert!(share.of(1).unwrap().send_as(id, vec![big.clone()]));
            } else {
                share.send_to_all(vec![big.clone()]);
            }
            // Numbered after the copy, as the clipboard link does.
            share.cancel_all(1);
            // The far end reads it all; as the receiving side does, it
            // refuses the copies for the clipboard offered before a newer
            // clipboard change.
            let came = Arc::new(AtomicU64::new(0));
            let read = came.clone();
            let drain = thread::spawn(move || {
                let mut offered = Vec::new();
                while let Ok(m) = client.recv() {
                    match m {
                        Msg::FileChunk { data, .. } => {
                            read.fetch_add(data.len() as u64, Ordering::Relaxed);
                        }
                        Msg::FileOffer {
                            transfer_id,
                            drag: false,
                            files,
                            ..
                        } if !files.is_empty() => offered.push(transfer_id),
                        Msg::FileClipChange { .. } => {
                            for id in offered.drain(..) {
                                let _ = client.send(&Msg::FileOffer {
                                    transfer_id: id,
                                    drag: false,
                                    seq: 0,
                                    files: Vec::new(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            });
            let end = next_while_it_comes(&ended, || came.load(Ordering::Relaxed));
            share.close_all();
            drain.join().unwrap();
            if drag {
                assert!(matches!(end, Finished::Sent { .. }), "drag: {end:?}");
            } else {
                assert!(
                    matches!(end, Finished::SendFailed { .. }),
                    "clipboard: {end:?}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_clients_copy_is_refused_until_there_is_a_clipboard_to_put_it_on() {
        let dir = std::env::temp_dir().join(format!(
            "floe-filelink-test-no-clipboard-{}-{:x}",
            std::process::id(),
            clip::files::copy_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.bin");
        std::fs::write(&big, vec![2u8; 64 << 20]).unwrap();
        let wait = Duration::from_secs(20);
        let share = FileShare::new(dir.join("in"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            Channel::peek(&s, Duration::from_secs(5)).unwrap();
            s.set_read_timeout(None).unwrap();
            let socket = s.try_clone().unwrap();
            (
                Conn::server_for(s, "pw", &Identity::generate().unwrap(), Channel::Files).unwrap(),
                socket,
            )
        });
        let s = TcpStream::connect(addr).unwrap();
        let client_socket = s.try_clone().unwrap();
        let client_conn = Conn::client_for(s, "pw", None, Channel::Files).unwrap();
        let (conn, socket) = accept.join().unwrap();
        share.attach(1, conn, socket);
        let client = Files::new(dir.join("client-in"), Box::new(|_| {}));
        client.attach(client_conn, client_socket).unwrap();
        let (tx, ended) = mpsc::channel();
        let tx = Mutex::new(tx);
        client.watch(Box::new(move |f: &Finished| {
            if matches!(f, Finished::Sent { .. } | Finished::SendFailed { .. }) {
                let _ = lock(&tx).send(f.clone());
            }
            false
        }));

        // No clipboard: refused as soon as it is offered, long before 64 MiB
        // are through, and nothing of it is kept.
        let id = client.send(vec![big.clone()]).unwrap();
        let end = ended.recv_timeout(wait).unwrap();
        assert!(
            matches!(&end, Finished::SendFailed { id: i, .. } if *i == id),
            "{end:?}"
        );
        let in_dir = share.of(1).unwrap().dir_of(id);
        let deadline = Instant::now() + Duration::from_secs(5);
        while in_dir.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!in_dir.exists(), "its folder is gone");

        // A clipboard now: the same copy comes in and goes on it.
        let (tx, delivered) = mpsc::channel();
        let tx = Mutex::new(tx);
        share.deliver_to(Some(Arc::new(move |formats| {
            let _ = lock(&tx).send(formats);
        })));
        let id = client.send(vec![big.clone()]).unwrap();
        let there = share.of(1).unwrap().dir_of(id).join("big.bin");
        let came = || std::fs::metadata(&there).map_or(0, |m| m.len());
        assert_eq!(next_while_it_comes(&ended, came), Finished::Sent { id });
        let got = clip::files::files_of(&next_while_it_comes(&delivered, came)).unwrap();
        assert_eq!(got, vec![there]);

        drop(client);
        share.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Carries what comes from `from` to `to`, waiting `pause` after each
    /// piece, until either end closes; then closes both. Loses it once `lost`.
    fn carry(mut from: TcpStream, mut to: TcpStream, pause: Duration, lost: &AtomicBool) {
        let mut b = vec![0u8; 64 << 10];
        while let Ok(n) = io::Read::read(&mut from, &mut b)
            && n > 0
            && (lost.load(Ordering::Acquire) || io::Write::write_all(&mut to, &b[..n]).is_ok())
        {
            thread::sleep(pause);
        }
        let _ = from.shutdown(Shutdown::Both);
        let _ = to.shutdown(Shutdown::Both);
    }

    /// The client of session `session` of `share`, receiving into `dir`,
    /// over a link that waits `pause` after each piece it carries (none
    /// when zero): its file copy, and every copy of it that ends or comes.
    fn client(
        share: &FileShare,
        session: u64,
        dir: PathBuf,
        pause: Duration,
    ) -> (Files, mpsc::Receiver<Finished>) {
        client_losing(share, session, dir, pause, Default::default())
    }

    /// [`client`] over a link that loses what goes to the client, or to the
    /// server, once `lost` of that way says so.
    fn client_losing(
        share: &FileShare,
        session: u64,
        dir: PathBuf,
        pause: Duration,
        lost: Option<[Arc<AtomicBool>; 2]>,
    ) -> (Files, mpsc::Receiver<Finished>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            Channel::peek(&s, Duration::from_secs(5)).unwrap();
            s.set_read_timeout(None).unwrap();
            let socket = s.try_clone().unwrap();
            (
                Conn::server_for(s, "pw", &Identity::generate().unwrap(), Channel::Files).unwrap(),
                socket,
            )
        });
        let to = if pause.is_zero() && lost.is_none() {
            addr
        } else {
            let slow = TcpListener::bind("127.0.0.1:0").unwrap();
            let slow_addr = slow.local_addr().unwrap();
            thread::spawn(move || {
                let (near, _) = slow.accept().unwrap();
                let far = TcpStream::connect(addr).unwrap();
                let (n, f) = (near.try_clone().unwrap(), far.try_clone().unwrap());
                let [there, back] = lost.unwrap_or_default();
                thread::spawn(move || carry(n, f, pause, &back));
                carry(far, near, pause, &there);
            });
            slow_addr
        };
        let s = TcpStream::connect(to).unwrap();
        let socket = s.try_clone().unwrap();
        let conn = Conn::client_for(s, "pw", None, Channel::Files).unwrap();
        let (server_conn, server_socket) = accept.join().unwrap();
        share.attach(session, server_conn, server_socket);
        let files = Files::new(dir, Box::new(|_| {}));
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        files.watch(Box::new(move |f: &Finished| {
            let _ = lock(&tx).send(f.clone());
            false
        }));
        files.attach(conn, socket).unwrap();
        (files, rx)
    }

    const WAIT: Duration = Duration::from_secs(30);

    /// The next end in `end` other than progress, within [`WAIT`].
    fn next_end(end: &mpsc::Receiver<Finished>) -> Finished {
        loop {
            match end.recv_timeout(WAIT).unwrap() {
                Finished::Receiving { .. } => {}
                f => return f,
            }
        }
    }

    /// The id of the next copy coming in to `end`, within [`WAIT`].
    fn next_coming(end: &mpsc::Receiver<Finished>) -> u64 {
        match end.recv_timeout(WAIT).unwrap() {
            Finished::Receiving { id, .. } => id,
            f => panic!("{f:?}"),
        }
    }

    /// Waits up to [`WAIT`] for `f`.
    fn until(f: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        f()
    }

    #[test]
    fn the_copies_to_every_client_are_paced_while_the_cursor_is_on_one() {
        let scratch = Scratch::new("paced");
        let share = FileShare::new(scratch.0.join("in"));
        let (_a, _) = client(&share, 1, scratch.0.join("a"), Duration::ZERO);
        let paced = |s: u64| share.of(s).unwrap().paced();
        assert!(!paced(1));
        share.pace(true);
        // One that comes while the cursor is on a client is paced too.
        let (_b, _) = client(&share, 2, scratch.0.join("b"), Duration::ZERO);
        assert!(paced(1) && paced(2));
        share.pace(false);
        assert!(!paced(1) && !paced(2));
    }

    /// A folder in the temp folder, removed again when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let p = std::env::temp_dir().join(format!(
                "floe-filelink-test-{tag}-{}-{:x}",
                std::process::id(),
                clip::files::copy_id()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Scratch(p)
        }

        /// A new file `name` of `len` bytes from `seed`.
        fn file(&self, name: &str, len: usize, seed: u8) -> PathBuf {
            let p = self.0.join(name);
            let body: Vec<u8> = (0..len)
                .map(|i| ((i % 251) as u8).wrapping_add(seed))
                .collect();
            std::fs::write(&p, body).unwrap();
            p
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Whether the files at `a` and `b` hold the same bytes.
    fn same(a: &std::path::Path, b: &std::path::Path) -> bool {
        std::fs::read(a).unwrap() == std::fs::read(b).unwrap()
    }

    #[test]
    fn without_a_clipboard_a_clients_copy_goes_on_to_the_others_and_not_back() {
        let t = Scratch::new("relay");
        let big = t.file("big.bin", (3 << 20) + 17, 1);
        let folder = t.0.join("folder");
        std::fs::create_dir_all(folder.join("deep")).unwrap();
        std::fs::write(folder.join("deep").join("c.txt"), b"inside").unwrap();
        let share = FileShare::new(t.0.join("in"));
        let (a, a_end) = client(&share, 1, t.0.join("a"), Duration::ZERO);
        let (_b, b_end) = client(&share, 2, t.0.join("b"), Duration::ZERO);
        let (_c, c_end) = client(&share, 3, t.0.join("c"), Duration::ZERO);

        let id = a.send(vec![big.clone(), folder.clone()]).unwrap();
        for end in [&b_end, &c_end] {
            let (got, paths) = match next_end(end) {
                Finished::Received { id, paths } => (id, paths),
                f => panic!("{f:?}"),
            };
            assert_ne!(got, id, "a copy of its own");
            let name = |n: &str| paths.iter().find(|p| p.ends_with(n)).unwrap().clone();
            assert!(same(&name("big.bin"), &big));
            assert_eq!(
                std::fs::read(name("folder").join("deep").join("c.txt")).unwrap(),
                b"inside"
            );
        }
        assert_eq!(next_end(&a_end), Finished::Sent { id });
        assert!(
            a_end.recv_timeout(Duration::from_millis(500)).is_err(),
            "nothing came back to a"
        );
        let copy = share.of(1).unwrap().dir_of(id);
        assert!(until(|| !copy.exists()), "the server's copy goes");
        assert!(lock(&share.relays).copies.is_empty());
        share.close_all();
    }

    #[test]
    fn a_clients_copy_goes_on_while_it_comes_in_and_ends_once_checked() {
        let t = Scratch::new("relay-stream");
        let big = t.file("big.bin", 6 << 20, 6);
        let share = FileShare::new(t.0.join("in"));
        let (a, a_end) = client(&share, 1, t.0.join("a"), Duration::from_millis(10));
        let (b, b_end) = client(&share, 2, t.0.join("b"), Duration::ZERO);
        let coming = |id: u64| {
            lock(&share.relays)
                .copies
                .get(&id)
                .is_some_and(|c| c.coming)
        };

        let id = a.send(vec![big.clone()]).unwrap();
        let going = next_coming(&b_end);
        let part = b.dir_of(going).join("big.bin");
        assert!(until(|| std::fs::metadata(&part).is_ok_and(|m| m.len() > 0)));
        assert!(coming(id), "on b while it still comes in");
        let paths = match next_end(&b_end) {
            Finished::Received { id, paths } if id == going => paths,
            f => panic!("{f:?}"),
        };
        assert!(!coming(id), "b's end only once the server checked a's");
        assert!(same(&paths[0], &big));
        assert_eq!(next_end(&a_end), Finished::Sent { id });
        assert!(until(|| lock(&share.relays).copies.is_empty()));
        share.close_all();
    }

    #[test]
    fn a_copy_cut_off_with_its_client_goes_again_as_it_comes_back() {
        let dir = std::env::temp_dir().join(format!(
            "floe-filelink-test-back-{}-{:x}",
            std::process::id(),
            clip::files::copy_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.bin");
        std::fs::write(&big, vec![7u8; 48 << 20]).unwrap();
        let slow = Duration::from_millis(5);
        for (i, newer) in [false, true].into_iter().enumerate() {
            let i = i as u64 * 10;
            let share = FileShare::new(dir.join(format!("in-{newer}")));
            let (first, heard) = client(&share, i + 1, dir.join(format!("a-{newer}")), slow);
            share.back(i + 1, "Desk");
            share.send_to_all(vec![big.clone()]);
            next_coming(&heard);
            share.gone(i + 1, "Desk");
            drop(first);
            assert!(!share.was_sending("desk"), "it was receiving");
            if newer {
                share.cancel_all(1);
            }
            let (back, heard) = client(
                &share,
                i + 2,
                dir.join(format!("b-{newer}")),
                Duration::ZERO,
            );
            share.back(i + 2, "desk");
            if newer {
                let got = heard.recv_timeout(Duration::from_secs(2));
                assert!(got.is_err(), "{got:?}");
            } else {
                match next_end(&heard) {
                    Finished::Received { paths, .. } => assert!(same(&paths[0], &big)),
                    f => panic!("{f:?}"),
                }
            }
            drop(back);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whether `end` hears of a copy of `file` that came in whole, within
    /// [`WAIT`].
    fn comes_whole(end: &mpsc::Receiver<Finished>, file: &std::path::Path) -> bool {
        let deadline = Instant::now() + WAIT;
        while let Ok(f) = end.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            if let Finished::Received { paths, .. } = f {
                return same(&paths[0], file);
            }
        }
        false
    }

    #[test]
    fn a_large_copy_all_sent_that_a_client_did_not_get_goes_again_as_it_comes_back() {
        for of_a_client in [false, true] {
            let t = Scratch::new("all-sent");
            let big = t.file("big.bin", 65 << 20, 7);
            let share = FileShare::new(t.0.join("in"));
            share.deliver_to(Some(Arc::new(|_| {})));
            let (a, _a_end) = client(&share, 1, t.0.join("a"), Duration::ZERO);
            share.back(1, "a");
            let lost: [Arc<AtomicBool>; 2] = Default::default();
            let slow = Duration::from_millis(1);
            let (b, b_end) = client_losing(&share, 2, t.0.join("b"), slow, Some(lost.clone()));
            share.back(2, "b");
            let (tx, sent) = mpsc::channel();
            let tx = Mutex::new(tx);
            share.watch(Some(Arc::new(move |session, f| {
                if session == 2 && matches!(f, Finished::Sent { .. }) {
                    let _ = lock(&tx).send(());
                }
                false
            })));
            if of_a_client {
                a.send(vec![big.clone()]).unwrap();
            } else {
                share.send_to_all(vec![big.clone()]);
            }
            next_coming(&b_end);
            lost[0].store(true, Ordering::Release);
            sent.recv_timeout(WAIT).expect("all of it was sent to b");
            thread::sleep(again::UNHEARD + Duration::from_millis(500));
            share.gone(2, "b");
            drop(b);
            let (_b, b_end) = client(&share, 3, t.0.join("b2"), Duration::ZERO);
            share.back(3, "b");
            assert!(comes_whole(&b_end, &big), "of a client: {of_a_client}");
            share.close_all();
        }
    }

    #[test]
    fn a_copy_that_came_in_as_its_client_was_lost_does_not_come_again() {
        let t = Scratch::new("came-in");
        let small = t.file("small.bin", 2 << 20, 7);
        let share = FileShare::new(t.0.join("in"));
        let (tx, delivered) = mpsc::channel();
        let tx = Mutex::new(tx);
        share.deliver_to(Some(Arc::new(move |f| {
            let _ = lock(&tx).send(f);
        })));
        let lost: [Arc<AtomicBool>; 2] = Default::default();
        let (a, a_end) =
            client_losing(&share, 1, t.0.join("a"), Duration::ZERO, Some(lost.clone()));
        share.back(1, "a");
        // Both heard what the other says first: a copy came to a.
        share.send_to_all(vec![small.clone()]);
        assert!(comes_whole(&a_end, &small));
        lost[0].store(true, Ordering::Release);
        a.send(vec![small.clone()]).unwrap();
        delivered.recv_timeout(WAIT).unwrap();
        share.gone(1, "a");
        a.detach();
        let last = a.unsent().expect("a heard nothing of it");
        // Files copied here since are not to be replaced by it either.
        share.cancel_all(100);

        let (a, _a_end) = client(&share, 2, t.0.join("a2"), Duration::ZERO);
        a.take_up(last);
        share.back(2, "a");
        thread::sleep(again::SETTLES);
        assert_eq!(a.send_again(), None);
        share.close_all();
    }

    #[test]
    fn a_clients_copy_cut_off_where_it_goes_on_goes_again_as_that_client_comes_back() {
        let slow = Duration::from_millis(5);
        for clipboard in [true, false] {
            for (case, a_slow, b_slow) in [
                ("coming", slow, Duration::ZERO),
                ("in", Duration::ZERO, slow),
            ] {
                let t = Scratch::new("relay-back");
                let big = t.file("big.bin", 24 << 20, 5);
                let share = FileShare::new(t.0.join("in"));
                if clipboard {
                    share.deliver_to(Some(Arc::new(|_| {})));
                }
                let (a, a_end) = client(&share, 1, t.0.join("a"), a_slow);
                share.back(1, "A");
                let (b, b_end) = client(&share, 2, t.0.join("b"), b_slow);
                share.back(2, "B");
                let id = a.send(vec![big.clone()]).unwrap();
                next_coming(&b_end);
                if case == "in" {
                    assert_eq!(next_end(&a_end), Finished::Sent { id });
                }
                share.gone(2, "B");
                drop(b);
                let (_b, b_end) = client(&share, 3, t.0.join("b2"), Duration::ZERO);
                share.back(3, "b");
                assert!(comes_whole(&b_end, &big), "{case}, clipboard: {clipboard}");
                if case == "coming" {
                    assert_eq!(next_end(&a_end), Finished::Sent { id });
                }
                assert!(until(|| lock(&share.relays).copies.is_empty()));
                if !clipboard {
                    let copy = share.of(1).unwrap().dir_of(id);
                    assert!(until(|| !copy.exists()), "the server's copy goes");
                }
                share.close_all();
            }
        }
    }

    #[test]
    fn a_clients_copy_cut_off_with_both_goes_on_whichever_comes_back_first() {
        let slow = Duration::from_millis(5);
        for clipboard in [true, false] {
            for (first, last) in [("a", "b"), ("b", "a")] {
                for back in ["a", "b"] {
                    let t = Scratch::new("relay-both");
                    let big = t.file("big.bin", 24 << 20, 5);
                    let share = FileShare::new(t.0.join("in"));
                    if clipboard {
                        share.deliver_to(Some(Arc::new(|_| {})));
                    }
                    let (a, _a_end) = client(&share, 1, t.0.join("a"), slow);
                    share.back(1, "a");
                    let (b, b_end) = client(&share, 2, t.0.join("b"), Duration::ZERO);
                    share.back(2, "b");
                    a.send(vec![big.clone()]).unwrap();
                    next_coming(&b_end);
                    for gone in [first, last] {
                        share.gone(if gone == "a" { 1 } else { 2 }, gone);
                    }
                    drop((a, b));
                    let case =
                        format!("{first} went, then {last}; {back} came, clipboard: {clipboard}");
                    let a_back = || {
                        let a = client(&share, 3, t.0.join("a2"), Duration::ZERO);
                        share.back(3, "a");
                        // As its Floe does by itself.
                        let id = a.0.send(vec![big.clone()]).unwrap();
                        let in_here = share.of(3).unwrap().dir_of(id).join("big.bin");
                        (a, in_here)
                    };
                    let b_back = || {
                        let b = client(&share, 4, t.0.join("b2"), Duration::ZERO);
                        share.back(4, "b");
                        b
                    };
                    let (_a, b) = if back == "a" {
                        let a = a_back();
                        // It is in here before the other is back.
                        assert!(until(|| a.1.exists() && same(&a.1, &big)), "{case}");
                        (a, b_back())
                    } else {
                        let b = b_back();
                        (a_back(), b)
                    };
                    assert!(comes_whole(&b.1, &big), "{case}");
                    share.close_all();
                }
            }
        }
    }

    #[test]
    fn a_copy_cut_off_with_both_goes_on_though_its_end_is_told_after_its_client_is_back() {
        for clipboard in [true, false] {
            let t = Scratch::new("relay-late-end");
            let big = t.file("big.bin", 24 << 20, 5);
            let share = FileShare::new(t.0.join("in"));
            if clipboard {
                share.deliver_to(Some(Arc::new(|_| {})));
            }
            // The thread that tells of the end is held up.
            let (goes_on, held) = mpsc::channel::<()>();
            let held = Mutex::new(held);
            share.watch(Some(Arc::new(move |session, f: &Finished| {
                if session == 1 && matches!(f, Finished::ReceiveFailed { .. }) {
                    let _ = lock(&held).recv_timeout(WAIT);
                }
                false
            })));
            let (a, _a_end) = client(&share, 1, t.0.join("a"), Duration::from_millis(5));
            share.back(1, "a");
            let (b, b_end) = client(&share, 2, t.0.join("b"), Duration::ZERO);
            share.back(2, "b");
            a.send(vec![big.clone()]).unwrap();
            next_coming(&b_end);
            share.gone(1, "a");
            share.gone(2, "b");
            drop((a, b));
            let (a, _a_end) = client(&share, 3, t.0.join("a2"), Duration::ZERO);
            share.back(3, "a");
            let id = a.send(vec![big.clone()]).unwrap();
            let in_here = share.of(3).unwrap().dir_of(id).join("big.bin");
            assert!(
                until(|| in_here.exists() && same(&in_here, &big)),
                "clipboard: {clipboard}"
            );
            goes_on.send(()).unwrap();
            let (_b, b_end) = client(&share, 4, t.0.join("b2"), Duration::ZERO);
            share.back(4, "b");
            assert!(comes_whole(&b_end, &big), "clipboard: {clipboard}");
            assert!(until(|| lock(&share.relays).copies.is_empty()));
            assert!(lock(&share.left().0).lost.is_none(), "it does not go again");
            share.close_all();
        }
    }

    #[test]
    fn a_copy_nobody_takes_is_called_off_though_a_client_away_waited_for_another() {
        let t = Scratch::new("relay-nobody");
        let slow = Duration::from_millis(5);
        let share = FileShare::new(t.0.join("in"));
        let (a, a_end) = client(&share, 1, t.0.join("a"), slow);
        share.back(1, "a");
        let (b, b_end) = client(&share, 2, t.0.join("b"), Duration::ZERO);
        share.back(2, "b");
        a.send(vec![t.file("big.bin", 24 << 20, 5)]).unwrap();
        next_coming(&b_end);
        share.gone(2, "b");
        drop(b);
        let id = a.send(vec![t.file("other.bin", 24 << 20, 6)]).unwrap();
        let failed = |f: Finished| matches!(f, Finished::SendFailed { id: i, .. } if i == id);
        assert!(failed(next_end(&a_end)) || failed(next_end(&a_end)));
        let copy = share.of(1).unwrap().dir_of(id);
        assert!(until(|| !copy.exists()));
        share.close_all();
    }

    #[test]
    fn a_clients_copy_cut_off_where_it_goes_on_stays_off_after_a_newer_one() {
        for newer in [
            "a text here",
            "a text of a",
            "files of a",
            "called off by a",
        ] {
            let t = Scratch::new("relay-newer");
            let big = t.file("big.bin", 24 << 20, 5);
            let small = t.file("small.txt", 10, 6);
            let share = FileShare::new(t.0.join("in"));
            share.deliver_to(Some(Arc::new(|_| {})));
            let (a, a_end) = client(&share, 1, t.0.join("a"), Duration::from_millis(5));
            share.back(1, "a");
            let (b, b_end) = client(&share, 2, t.0.join("b"), Duration::ZERO);
            share.back(2, "b");
            let id = a.send(vec![big.clone()]).unwrap();
            next_coming(&b_end);
            share.gone(2, "b");
            drop(b);
            match newer {
                "a text here" => share.cancel_all(100),
                "a text of a" => assert!(share.clip_from(1, 100)),
                "files of a" => {
                    let id = a.send(vec![small.clone()]).unwrap();
                    let in_here = share.of(1).unwrap().dir_of(id).join("small.txt");
                    assert!(until(|| in_here.exists() && same(&in_here, &small)));
                }
                _ => {
                    a.cancel_sending(id);
                    assert!(matches!(next_end(&a_end), Finished::SendFailed { .. }));
                    assert!(until(|| lock(&share.relays).copies.is_empty()));
                }
            }
            let (_b, b_end) = client(&share, 3, t.0.join("b2"), Duration::ZERO);
            share.back(3, "b");
            let got = b_end.recv_timeout(Duration::from_millis(2500));
            assert!(got.is_err(), "{newer}: {got:?}");
            share.close_all();
        }
    }

    #[test]
    fn a_client_cut_off_while_it_sent_files_holds_something_newer() {
        let dir = std::env::temp_dir().join(format!(
            "floe-filelink-test-sending-{}-{:x}",
            std::process::id(),
            clip::files::copy_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.bin");
        std::fs::write(&big, vec![7u8; 48 << 20]).unwrap();
        let share = FileShare::new(dir.join("in"));
        share.deliver_to(Some(Arc::new(|_| {})));
        let (files, _heard) = client(&share, 1, dir.join("a"), Duration::from_millis(5));
        files.send(vec![big]).unwrap();
        assert!(until(|| share.of(1).unwrap().clip_coming() == Some(true)));
        share.gone(1, "Desk");
        assert!(share.was_sending("desk"));
        assert!(!share.was_sending("other"));
        // Gone again before it could send it once more.
        let (_again, _heard) = client(&share, 2, dir.join("b"), Duration::ZERO);
        share.gone(2, "desk");
        assert!(share.was_sending("desk"));
        // It sent it.
        let (again, _heard) = client(&share, 3, dir.join("c"), Duration::ZERO);
        std::fs::write(dir.join("small"), "small").unwrap();
        again.send(vec![dir.join("small")]).unwrap();
        assert!(until(|| share.of(3).unwrap().clip_coming() == Some(false)));
        share.gone(3, "desk");
        assert!(!share.was_sending("desk"));
        drop((files, again));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_copy_called_off_by_its_sender_is_called_off_where_it_goes_on() {
        let t = Scratch::new("relay-off");
        let big = t.file("big.bin", 32 << 20, 2);
        let share = FileShare::new(t.0.join("in"));
        let (a, a_end) = client(&share, 1, t.0.join("a"), Duration::from_millis(10));
        let (b, b_end) = client(&share, 2, t.0.join("b"), Duration::ZERO);

        let id = a.send(vec![big]).unwrap();
        let going = next_coming(&b_end);
        let part = b.dir_of(going).join("big.bin");
        assert!(until(|| std::fs::metadata(&part).is_ok_and(|m| m.len() > 0)));
        a.cancel_sending(id);
        assert!(matches!(next_end(&a_end), Finished::SendFailed { id: i, .. } if i == id));
        assert!(
            matches!(next_end(&b_end), Finished::ReceiveFailed { id, .. } if id == going),
            "called off on b"
        );
        assert!(until(|| lock(&share.relays).copies.is_empty()), "forgotten");
        let copy = share.of(1).unwrap().dir_of(id);
        assert!(until(|| !copy.exists()), "the server's copy goes");
        assert!(until(|| !b.dir_of(going).exists()), "b's goes");
        share.close_all();
    }

    #[test]
    fn without_a_clipboard_a_copy_the_others_refuse_is_called_off_where_it_comes_in() {
        let t = Scratch::new("relay-refused");
        let big = t.file("big.bin", 32 << 20, 7);
        let share = FileShare::new(t.0.join("in"));
        let (a, a_end) = client(&share, 1, t.0.join("a"), Duration::from_millis(10));
        let (b, b_end) = client(&share, 2, t.0.join("b"), Duration::ZERO);

        let id = a.send(vec![big]).unwrap();
        let going = next_coming(&b_end);
        b.cancel_copy(going);
        assert!(matches!(next_end(&b_end), Finished::ReceiveFailed { id, .. } if id == going));
        assert!(
            matches!(next_end(&a_end), Finished::SendFailed { id: i, .. } if i == id),
            "called off on a"
        );
        assert!(until(|| lock(&share.relays).copies.is_empty()), "forgotten");
        let copy = share.of(1).unwrap().dir_of(id);
        assert!(until(|| !copy.exists()), "the server's copy goes");
        share.close_all();
    }

    #[test]
    fn a_drags_copy_is_not_passed_on_before_the_hub_knows_of_the_drag() {
        let t = Scratch::new("relay-drag");
        let small = t.file("small.txt", 100, 9);
        let share = FileShare::new(t.0.join("in"));
        let (a, _a_end) = client(&share, 1, t.0.join("a"), Duration::ZERO);
        let (_b, b_end) = client(&share, 2, t.0.join("b"), Duration::ZERO);

        let drag = clip::files::copy_id();
        assert!(a.send_as(drag, vec![small.clone()]));
        let landed = share.of(1).unwrap().dir_of(drag).join("small.txt");
        assert!(
            until(|| landed.exists() && same(&landed, &small)),
            "it came in"
        );
        assert!(
            b_end.recv_timeout(Duration::from_millis(500)).is_err(),
            "b heard nothing of it"
        );
        assert!(lock(&share.relays).copies.is_empty());
        share.close_all();
    }

    #[test]
    fn with_a_clipboard_a_clients_copy_goes_on_it_and_on_to_the_others_and_not_back() {
        let t = Scratch::new("relay-clip");
        let big = t.file("big.bin", (2 << 20) + 5, 8);
        let share = FileShare::new(t.0.join("in"));
        let (tx, delivered) = mpsc::channel();
        let tx = Mutex::new(tx);
        share.deliver_to(Some(Arc::new(move |formats| {
            let _ = lock(&tx).send(formats);
        })));
        let (a, a_end) = client(&share, 1, t.0.join("a"), Duration::ZERO);
        let (_b, b_end) = client(&share, 2, t.0.join("b"), Duration::ZERO);

        let id = a.send(vec![big.clone()]).unwrap();
        match next_end(&b_end) {
            Finished::Received { id: got, paths } => {
                assert_ne!(got, id, "a copy of its own");
                assert!(same(&paths[0], &big));
            }
            f => panic!("{f:?}"),
        }
        let copy = share.of(1).unwrap().dir_of(id);
        let got = clip::files::files_of(&delivered.recv_timeout(WAIT).unwrap()).unwrap();
        assert_eq!(got, vec![copy.join("big.bin")], "on the clipboard here");
        assert_eq!(next_end(&a_end), Finished::Sent { id });
        assert!(
            a_end.recv_timeout(Duration::from_millis(500)).is_err(),
            "nothing came back to a"
        );
        assert!(until(|| lock(&share.relays).copies.is_empty()));
        assert!(same(&copy.join("big.bin"), &big), "the clipboard's stays");
        share.close_all();
    }

    #[test]
    fn files_copied_here_stay_on_the_clipboard_though_a_clients_were_coming_in() {
        use crate::cliplink::{ClipLink, tests as cliptest};
        let t = Scratch::new("copied-here");
        let big = t.file("big.bin", 8 << 20, 8);
        let mine = t.file("mine.bin", 100, 9);
        let share = Arc::new(FileShare::new(t.0.join("in")));
        let fake = cliptest::FakeClipboard::default();
        let link = ClipLink::start(Box::new(cliptest::Boxed(fake.clone()))).unwrap();
        // Copies go on the clipboard once they are in, as where none can be
        // mounted.
        link.share_files(share.clone(), |_| None);
        link.connect(|_| true);
        let (a, a_end) = client(&share, 1, t.0.join("a"), Duration::from_millis(5));
        let (_b, b_end) = client(&share, 2, t.0.join("b"), Duration::ZERO);

        let id = a.send(vec![big]).unwrap();
        next_coming(&b_end);
        let copied = vec![(
            clip::files::MIME_FILES.to_owned(),
            clip::files::uri_list(std::slice::from_ref(&mine)),
        )];
        fake.change(copied.clone());
        // The files copied here go to every client, and a's go nowhere more.
        let (mut to_a, mut sent) = (false, None);
        while !to_a || sent.is_none() {
            match next_end(&a_end) {
                Finished::Received { paths, .. } => to_a = same(&paths[0], &mine),
                Finished::Sent { id: i } if i == id => sent = Some(true),
                Finished::SendFailed { id: i, .. } if i == id => sent = Some(false),
                f => panic!("{f:?}"),
            }
        }
        while !matches!(next_end(&b_end), Finished::Received { paths, .. } if same(&paths[0], &mine))
        {
        }
        assert!(until(|| lock(&share.relays).copies.is_empty()));
        thread::sleep(Duration::from_millis(200));
        assert_eq!(*lock(&fake.now), copied);
        assert!(lock(&fake.sets).is_empty());
        assert_eq!(sent, Some(false), "called off, as for a copied text");
        link.close();
        share.close_all();
    }

    #[test]
    fn without_a_clipboard_a_newer_copy_or_offer_calls_off_the_one_going_on_but_a_drag_does_not() {
        let t = Scratch::new("relay-newer");
        let big = t.file("big.bin", 40 << 20, 3);
        let small = t.file("small.txt", 100, 4);
        let share = FileShare::new(t.0.join("in"));
        // The hub's watcher: takes the drag's copy.
        let drag = clip::files::copy_id();
        share.watch(Some(Arc::new(move |_, f: &Finished| match f {
            Finished::Receiving { id, .. } | Finished::Received { id, .. } => *id == drag,
            _ => false,
        })));
        let (a, a_end) = client(&share, 1, t.0.join("a"), Duration::ZERO);
        let (_b, b_end) = client(&share, 2, t.0.join("b"), Duration::from_millis(5));
        let server_copy = |id: u64| share.of(1).unwrap().dir_of(id);

        // A newer copy from a.
        let first = a.send(vec![big.clone()]).unwrap();
        let going = next_coming(&b_end);
        let second = a.send(vec![small.clone()]).unwrap();
        assert!(
            matches!(next_end(&b_end), Finished::ReceiveFailed { id, .. } if id == going),
            "the first called off on b"
        );
        match next_end(&b_end) {
            Finished::Received { paths, .. } => assert!(same(&paths[0], &small)),
            f => panic!("{f:?}"),
        }
        assert!(until(|| !server_copy(first).exists()));
        assert!(until(|| !server_copy(second).exists()));

        // A newer clipboard offer from a client.
        let third = a.send(vec![big.clone()]).unwrap();
        let going = next_coming(&b_end);
        share.cancel_relays();
        assert!(
            matches!(next_end(&b_end), Finished::ReceiveFailed { id, .. } if id == going),
            "called off on b"
        );
        assert!(until(|| !server_copy(third).exists()));

        // A drag from a coming in removes the copies in before it, but not
        // the one going on.
        // Its second file is opened once the first is sent.
        let after = t.file("after.bin", 1 << 20, 5);
        let fourth = a.send(vec![big.clone(), after.clone()]).unwrap();
        next_coming(&b_end);
        assert!(a.send_as(drag, vec![small.clone()]));
        match next_end(&b_end) {
            Finished::Received { paths, .. } => {
                assert!(same(&paths[0], &big));
                assert!(same(&paths[1], &after));
            }
            f => panic!("{f:?}"),
        }
        assert!(until(|| !server_copy(fourth).exists()));
        assert!(server_copy(drag).exists(), "the drag's is the hub's");
        assert!(lock(&share.relays).copies.is_empty());
        drop(a_end);
        share.close_all();
    }

    /// The hub forgets a client that went while its file channel's reader
    /// waits on the clipboard (a slow set): closing the channel waits for
    /// that reader, and the hub does not.
    #[test]
    fn forgetting_a_client_does_not_wait_for_its_file_channel_to_close() {
        let scratch = Scratch::new("forget");
        let share = FileShare::new(scratch.0.join("in"));
        let (putting, put) = mpsc::channel();
        let (go, gone) = mpsc::channel::<()>();
        let (putting, gone) = (Mutex::new(putting), Mutex::new(gone));
        share.deliver_to(Some(Arc::new(move |_| {
            let _ = lock(&putting).send(());
            let _ = lock(&gone).recv_timeout(WAIT);
        })));
        let (a, _) = client(&share, 1, scratch.0.join("a"), Duration::ZERO);
        a.send(vec![scratch.file("a.txt", 10, 1)]).unwrap();
        put.recv_timeout(WAIT).unwrap();

        let (done_tx, done) = mpsc::channel();
        let share = &share;
        let waited = thread::scope(|s| {
            s.spawn(move || {
                share.forget(1);
                let _ = done_tx.send(());
            });
            let r = done.recv_timeout(Duration::from_secs(2));
            let _ = go.send(());
            r
        });
        assert!(waited.is_ok(), "forget waited for the channel to close");
        assert!(share.of(1).is_none());
        assert!(!share.any_attached());
    }

    #[test]
    fn whether_any_client_has_a_file_channel() {
        let scratch = Scratch::new("any-attached");
        let share = FileShare::new(scratch.0.join("in"));
        assert!(!share.any_attached());
        let (_a, _) = client(&share, 1, scratch.0.join("a"), Duration::ZERO);
        assert!(share.any_attached());
        let held = share.of(1).unwrap();
        assert_eq!(Arc::strong_count(&held), 2);
        assert!(share.any_attached());
        assert_eq!(Arc::strong_count(&held), 2, "any_attached kept a reference");
        held.detach();
        assert!(!share.any_attached(), "its channel closed");
        drop(held);
        share.forget(1);
        assert!(!share.any_attached());
    }

    /// Runs out of file descriptors while a client connects, then checks that
    /// the server still accepts it once descriptors are free again. Lowering
    /// the limit would starve the other tests, so this runs again in a process
    /// of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn accepting_goes_on_after_running_out_of_descriptors() {
        const CHILD: &str = "FLOE_TEST_FD_CHILD";
        const NAME: &str = "filelink::tests::accepting_goes_on_after_running_out_of_descriptors";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(r#"ulimit -n 256 && exec "$0" "$@""#)
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{log}");
            assert!(log.contains("1 passed"), "{log}");
            return;
        }
        let fill = |fillers: &mut Vec<std::fs::File>| loop {
            match std::fs::File::open("/dev/null") {
                Ok(f) => fillers.push(f),
                // EMFILE
                Err(e) if e.raw_os_error() == Some(24) => break,
                Err(e) => panic!("{e}"),
            }
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        // Connected, and waiting to be accepted.
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut fillers = Vec::new();
        // Again, for any descriptor another thread let go of meanwhile.
        for _ in 0..3 {
            fill(&mut fillers);
            thread::sleep(Duration::from_millis(20));
        }
        let (files_tx, files_rx) = mpsc::channel();
        let files_tx = Mutex::new(files_tx);
        let _incoming = listen(
            listener,
            "pw".into(),
            test_identity(),
            Arc::default(),
            move |session, conn, socket| {
                let _ = files_tx.lock().unwrap().send((session, conn, socket));
            },
        );
        thread::sleep(Duration::from_millis(500));
        fillers.clear();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let client = Conn::client_for(stream, "pw", None, Channel::Files);
        assert!(client.is_ok(), "{:?}", client.err());
        client.unwrap().send(&named(1)).unwrap();
        assert!(files_rx.recv_timeout(Duration::from_secs(5)).is_ok());
    }
}
