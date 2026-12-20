//! The server port carries two kinds of connection (`proto::Channel`): the
//! control channel of a session, and the file channel the client opens next
//! to it for copying files. [`listen`] tells them apart and hands control
//! connections to the session loop. A file channel first names the session it
//! belongs to (the client sends back the `Welcome` its control channel got),
//! then goes to that client's place in a [`FileShare`].

use std::collections::HashMap;
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use clip::Formats;
use clip::files::{Files, Finished, Paste};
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

/// Connections that have not finished their handshake, in all and per source
/// ([`source`]), and the sources that finished one before.
#[derive(Default)]
struct Pending {
    total: usize,
    per_ip: HashMap<IpAddr, usize>,
    /// Oldest first.
    known: Vec<IpAddr>,
}

impl Pending {
    /// Counts one more from `ip`, unless that makes too many.
    fn admit(&mut self, ip: IpAddr) -> bool {
        let src = source(ip);
        let n = self.per_ip.get(&src).copied().unwrap_or(0);
        let most = if self.known.contains(&src) {
            MAX_PENDING
        } else {
            MAX_PENDING - KEPT_FOR_KNOWN
        };
        if self.total >= most || n >= MAX_PENDING_PER_IP {
            return false;
        }
        self.total += 1;
        self.per_ip.insert(src, n + 1);
        true
    }

    fn release(&mut self, ip: IpAddr) {
        let src = source(ip);
        self.total = self.total.saturating_sub(1);
        if let Some(n) = self.per_ip.get_mut(&src) {
            *n -= 1;
            if *n == 0 {
                self.per_ip.remove(&src);
            }
        }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Handshake,
    Done,
    /// The deadline passed and the socket was shut down.
    Expired,
}

/// A connection in its handshake: it counts as pending, and a thread of its
/// own shuts its socket down when [`HANDSHAKE_DEADLINE`] passes, until
/// [`Ticket::finish`] or drop.
pub(crate) struct Ticket {
    pending: Arc<Mutex<Pending>>,
    ip: IpAddr,
    phase: Arc<(Mutex<Phase>, Condvar)>,
}

impl Ticket {
    /// `None` when too many connections are pending already, or the deadline
    /// cannot be kept (no thread or descriptor for it).
    fn issue(pending: &Arc<Mutex<Pending>>, stream: &TcpStream, ip: IpAddr) -> Option<Ticket> {
        if !lock(pending).admit(ip) {
            return None;
        }
        // From here on, dropping it releases the count.
        let ticket = Ticket {
            pending: pending.clone(),
            ip,
            phase: Arc::new((Mutex::new(Phase::Handshake), Condvar::new())),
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
                        let _ = socket.shutdown(Shutdown::Both);
                        return;
                    }
                    p = cv
                        .wait_timeout(p, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            })
            .ok()?;
        Some(ticket)
    }

    /// A ticket for a connection the caller accepted itself, with no deadline.
    #[cfg(test)]
    pub(crate) fn untracked(ip: IpAddr) -> Ticket {
        let pending = Arc::new(Mutex::new(Pending::default()));
        lock(&pending).admit(ip);
        Ticket {
            pending,
            ip,
            phase: Arc::new((Mutex::new(Phase::Handshake), Condvar::new())),
        }
    }

    /// Ends the handshake: the connection no longer counts as pending, and its
    /// deadline is off, and its address has room kept for it from then on.
    /// `false` when the deadline passed first, so the socket is shut down.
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
        lock(&self.pending).release(self.ip);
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

/// What a client sends after copying files is told, by [`FileShare::watch`].
pub(crate) type Watcher = Arc<dyn Fn(&Finished) -> bool + Send + Sync>;
/// Where a copy received from a client goes, by [`FileShare::deliver_to`].
pub(crate) type Deliver = Arc<dyn Fn(Formats) + Send + Sync>;

#[derive(Default)]
struct Peers {
    /// The file copy of each client with a file channel, by session.
    files: HashMap<u64, Arc<Files>>,
    watcher: Option<Watcher>,
}

/// File copy with every client, each over its own file channel. Received
/// copies all go into folders under one root.
pub(crate) struct FileShare {
    root: PathBuf,
    peers: Mutex<Peers>,
    deliver: Arc<Mutex<Option<Deliver>>>,
    /// The clipboard, when it takes copies before they are in.
    paste: Mutex<Option<Arc<dyn Paste>>>,
}

impl FileShare {
    pub(crate) fn new(root: PathBuf) -> FileShare {
        FileShare {
            root,
            peers: Mutex::default(),
            deliver: Arc::default(),
            paste: Mutex::default(),
        }
    }

    /// Received copies go to `deliver` (the clipboard) from now on; with
    /// `None` there is no clipboard, and copies for it are refused as they
    /// are offered (see [`Files::set_clipboard`]).
    pub(crate) fn deliver_to(&self, deliver: Option<Deliver>) {
        let p = lock(&self.peers);
        for f in p.files.values() {
            f.set_clipboard(deliver.is_some());
        }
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

    /// Calls `watcher` with every copy that ends, with any client.
    pub(crate) fn watch(&self, watcher: Option<Watcher>) {
        let mut p = lock(&self.peers);
        for f in p.files.values() {
            match &watcher {
                Some(w) => f.watch(boxed(w)),
                None => f.unwatch(),
            }
        }
        p.watcher = watcher;
    }

    /// Copies files with the client of `session` over `conn`, a file channel
    /// whose stream `socket` is a clone of, from now on; closes its one
    /// before.
    pub(crate) fn attach(&self, session: u64, conn: Conn, socket: TcpStream) {
        let f = {
            let mut p = lock(&self.peers);
            let watcher = p.watcher.clone();
            let deliver = self.deliver.clone();
            p.files
                .entry(session)
                .or_insert_with(|| {
                    let f = Files::new(
                        self.root.clone(),
                        Box::new(move |formats| match lock(&deliver).clone() {
                            Some(d) => d(formats),
                            None => log!("received files not put anywhere: no clipboard"),
                        }),
                    );
                    if let Some(w) = &watcher {
                        f.watch(boxed(w));
                    }
                    f.set_clipboard(lock(&self.deliver).is_some());
                    f.paste_to(lock(&self.paste).clone());
                    Arc::new(f)
                })
                .clone()
        };
        if let Err(e) = f.attach(conn, socket) {
            log!("file channel of session {session}: {e}");
        }
    }

    /// Closes the file channel of the client of `session`, calling off its
    /// copies.
    pub(crate) fn forget(&self, session: u64) {
        let gone = lock(&self.peers).files.remove(&session);
        // Dropped outside the lock: closing waits for the channel's threads.
        drop(gone);
    }

    /// Closes every file channel as the program ends: the copies on their
    /// way are told as dropped for that (see `Files::quit`).
    pub(crate) fn quit_all(&self) {
        for f in self.all() {
            f.quit();
        }
    }

    /// Closes every file channel.
    pub(crate) fn close_all(&self) {
        let all: Vec<Arc<Files>> = lock(&self.peers).files.drain().map(|(_, f)| f).collect();
        drop(all);
    }

    /// The file copy with the client of `session`, if it has a channel.
    pub(crate) fn of(&self, session: u64) -> Option<Arc<Files>> {
        lock(&self.peers).files.get(&session).cloned()
    }

    fn all(&self) -> Vec<Arc<Files>> {
        lock(&self.peers).files.values().cloned().collect()
    }

    /// Whether any client has a file channel.
    pub(crate) fn any_attached(&self) -> bool {
        self.all().iter().any(|f| f.attached())
    }

    /// Sends files copied here to every client.
    pub(crate) fn send_to_all(&self, paths: Vec<std::path::PathBuf>) {
        let all = self.all();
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

    /// A newer clipboard change: calls off copies for the clipboard on their
    /// way, both ways (coming in, only those no paste reads); a drag's goes
    /// on.
    pub(crate) fn cancel_all(&self) {
        for f in self.all() {
            f.cancel_outgoing();
            f.cancel_incoming();
        }
    }

    /// A client offered a newer clipboard: calls off copies coming in for
    /// the clipboard that no paste reads.
    pub(crate) fn cancel_incoming(&self) {
        for f in self.all() {
            f.cancel_incoming();
        }
    }

    /// Calls off copy `id` wherever it is being sent.
    pub(crate) fn cancel_sending(&self, id: u64) {
        for f in self.all() {
            f.cancel_sending(id);
        }
    }
}

impl Drop for FileShare {
    fn drop(&mut self) {
        self.close_all();
    }
}

fn boxed(w: &Watcher) -> clip::files::Watcher {
    let w = w.clone();
    Box::new(move |f| w(f))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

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
        let raw = s.try_clone().unwrap();
        let e = Conn::client_for(s, "not-the-secret", None, Channel::Files).err();
        println!("client with another secret: {e:?}");
        assert!(matches!(e, Some(ProtoError::SecretMismatch)), "{e:?}");
        // Bytes sent anyway after the failed handshake go nowhere.
        let mut raw = raw;
        let _ = io::Write::write_all(&mut raw, &[0u8; 64]);
        raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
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

    #[test]
    fn pending_connections_are_capped_in_all_and_per_address() {
        let mut p = Pending::default();
        let ip = |n: u8| IpAddr::from([10, 0, 0, n]);
        for _ in 0..MAX_PENDING_PER_IP {
            assert!(p.admit(ip(1)));
        }
        assert!(!p.admit(ip(1)));
        let mut n = 2;
        while p.total < MAX_PENDING - KEPT_FOR_KNOWN {
            assert!(p.admit(ip(n)), "{}", p.total);
            n += 1;
        }
        assert!(!p.admit(ip(200)), "one more in all");
        p.release(ip(1));
        assert!(p.admit(ip(1)));
        assert!(!p.admit(ip(200)));
        for _ in 0..MAX_PENDING_PER_IP {
            p.release(ip(1));
        }
        assert!(!p.per_ip.contains_key(&ip(1)));
        assert!(p.admit(ip(200)));
    }

    #[test]
    fn ipv6_addresses_count_by_their_64_and_known_ones_have_room() {
        let mut p = Pending::default();
        let v6 = |hi: u16, lo: u16| IpAddr::from([0x2001, 0xdb8, 0, hi, 0, 0, 0, lo]);
        // One computer with many addresses of its /64.
        for lo in 0..MAX_PENDING_PER_IP as u16 {
            assert!(p.admit(v6(1, lo)));
        }
        assert!(!p.admit(v6(1, 999)), "the same /64");
        assert!(p.admit(v6(2, 1)), "another /64");
        p.release(v6(1, 7));
        assert!(p.admit(v6(1, 42)));
        let mapped: IpAddr = "::ffff:10.0.0.1".parse().unwrap();
        assert_eq!(source(mapped), IpAddr::from([10, 0, 0, 1]));

        // Strangers fill all but the room kept for known clients.
        let client = IpAddr::from([192, 168, 1, 5]);
        let mut p = Pending::default();
        p.knows(client);
        let mut n = 0u8;
        while p.admit(IpAddr::from([10, 0, n / 8, n % 8])) {
            n += 1;
        }
        assert_eq!(p.total, MAX_PENDING - KEPT_FOR_KNOWN);
        assert!(!p.admit(IpAddr::from([10, 9, 9, 9])));
        for _ in 0..KEPT_FOR_KNOWN {
            assert!(p.admit(client), "{}", p.total);
        }
        assert!(!p.admit(client), "full");

        // The one heard of longest ago is forgotten first.
        let mut p = Pending::default();
        for n in 0..=MAX_KNOWN as u16 {
            p.knows(IpAddr::from([10, 1, (n >> 8) as u8, n as u8]));
        }
        assert_eq!(p.known.len(), MAX_KNOWN);
        assert!(!p.known.contains(&IpAddr::from([10, 1, 0, 0])));
        assert!(p.known.contains(&IpAddr::from([10, 1, 0, 1])));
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
        let wait = Duration::from_secs(20);
        for drag in [true, false] {
            let share = FileShare::new(dir.join(format!("in-{drag}")));
            let (tx, ended) = mpsc::channel();
            let tx = Mutex::new(tx);
            share.watch(Some(Arc::new(move |f: &Finished| {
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
                let socket = s.try_clone().unwrap();
                (
                    Conn::server_for(s, "pw", &Identity::generate().unwrap(), Channel::Files)
                        .unwrap(),
                    socket,
                )
            });
            let s = TcpStream::connect(addr).unwrap();
            let far = s.try_clone().unwrap();
            let _client = Conn::client_for(s, "pw", None, Channel::Files).unwrap();
            let (conn, socket) = accept.join().unwrap();
            share.attach(1, conn, socket);
            if drag {
                let id = clip::files::copy_id();
                assert!(share.of(1).unwrap().send_as(id, vec![big.clone()]));
            } else {
                share.send_to_all(vec![big.clone()]);
            }
            share.cancel_all();
            let drain = thread::spawn(move || {
                let mut b = vec![0u8; 1 << 16];
                while matches!(io::Read::read(&mut &far, &mut b), Ok(n) if n > 0) {}
            });
            let end = ended.recv_timeout(wait).unwrap();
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
        assert_eq!(ended.recv_timeout(wait).unwrap(), Finished::Sent { id });
        let got = clip::files::files_of(&delivered.recv_timeout(wait).unwrap()).unwrap();
        assert_eq!(got, vec![share.of(1).unwrap().dir_of(id).join("big.bin")]);

        drop(client);
        share.close_all();
        let _ = std::fs::remove_dir_all(&dir);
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
