//! Windows server: captures local input and forwards it to the client.
//!
//! [`run`] accepts one client at a time. While a client is connected, low-level
//! hooks and Raw Input watch the local mouse and keyboard; when the cursor hits the
//! configured edge, input is swallowed locally and sent to the client until the
//! virtual cursor crosses back, Scroll Lock is pressed or the client goes away.
//! The clipboard is shared both ways while connected: a change made by another
//! program goes to the client as `ClipOffer`, and the client's offers are put on
//! the local clipboard.
#![cfg_attr(not(windows), allow(dead_code))]

use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clip::{ClipError, Clipboard};
use proto::status::Status;
use proto::{
    Conn, ConnWriter, MOTION_PACKET_LEN, MotionFilter, MotionKey, MotionSender, Msg,
    PROTOCOL_VERSION, ProtoError,
};

macro_rules! log {
    ($($arg:tt)*) => {
        $crate::log_line(format_args!($($arg)*))
    };
}

mod cliplink;
mod edge;
mod engine;
mod filelink;
mod keymap;
mod pointer;
#[cfg(windows)]
mod win;

/// Where the client screen sits relative to the server screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

impl FromStr for Side {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "left" => Ok(Side::Left),
            "right" => Ok(Side::Right),
            "top" => Ok(Side::Top),
            "bottom" => Ok(Side::Bottom),
            _ => Err(format!(
                "unknown side {s:?}, expected left/right/top/bottom"
            )),
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Side::Left => "left",
            Side::Right => "right",
            Side::Top => "top",
            Side::Bottom => "bottom",
        })
    }
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// TCP control and UDP motion address (same port).
    pub listen: SocketAddr,
    /// Pairing secret shared with the client.
    pub secret: String,
    /// Side of the server screen the client screen is attached to.
    pub client_side: Side,
}

#[derive(Debug)]
pub enum ServerError {
    Io(io::Error),
    Proto(ProtoError),
    /// The client broke the session protocol (e.g. the first message was not `Hello`).
    Protocol(String),
    /// Hooks or Raw Input could not be set up.
    Capture(String),
    /// Input capture is only implemented on Windows.
    Unsupported,
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "i/o error: {e}"),
            Self::Proto(e) => write!(f, "protocol error: {e}"),
            Self::Protocol(m) => write!(f, "client error: {m}"),
            Self::Capture(m) => write!(f, "input capture failed: {m}"),
            Self::Unsupported => f.write_str("the server only runs on Windows"),
        }
    }
}

impl std::error::Error for ServerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Proto(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for ServerError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<ProtoError> for ServerError {
    fn from(e: ProtoError) -> Self {
        Self::Proto(e)
    }
}

fn start_time() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

#[doc(hidden)]
pub fn log_line(args: fmt::Arguments<'_>) {
    let t = start_time().elapsed();
    eprintln!("[{:>4}.{:03}] {args}", t.as_secs(), t.subsec_millis());
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const PING_INTERVAL: Duration = Duration::from_secs(1);
/// Once the client has answered a ping, a silence this long ends the session.
const PONG_TIMEOUT: Duration = Duration::from_secs(3);
const PUNCH_POLL: Duration = Duration::from_millis(250);
/// How often a waiting server or a session looks for a quit request.
const QUIT_POLL: Duration = Duration::from_millis(100);

/// Runs the server until a fatal error. Blocks the calling thread.
pub fn run(cfg: ServerConfig) -> Result<(), ServerError> {
    run_with(cfg, Arc::new(Status::new()))
}

/// Like [`run`], and keeps `status` up to date. Returns `Ok` once
/// [`Status::request_quit`] was called and local input is released (after
/// a `Leave` and `Bye` to the client, if one is connected).
pub fn run_with(cfg: ServerConfig, status: Arc<Status>) -> Result<(), ServerError> {
    #[cfg(windows)]
    {
        start_time();
        win::init_process();
        let listener = std::net::TcpListener::bind(cfg.listen)?;
        let udp = UdpSocket::bind(listener.local_addr()?)?;
        log!(
            "listening on {} (tcp+udp), client is on the {} side",
            listener.local_addr()?,
            cfg.client_side
        );
        status.set_waiting();
        let incoming = filelink::listen(listener, cfg.secret.clone());
        loop {
            if status.quit_requested() {
                log!("quit");
                return Ok(());
            }
            let (stream, addr) = match incoming.recv_timeout(QUIT_POLL) {
                Ok(accepted) => accepted?,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("the accept thread ended").into());
                }
            };
            stream.set_nonblocking(false)?;
            log!("connection from {addr}");
            match session(
                stream,
                &udp,
                &cfg,
                &status,
                win::start_capture,
                open_clipboard,
            ) {
                Ok(()) => log!("session with {addr} ended, local mode"),
                Err(e) => log!("session with {addr} failed: {e}, local mode"),
            }
            status.set_waiting();
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (cfg, status);
        Err(ServerError::Unsupported)
    }
}

#[cfg(windows)]
fn open_clipboard() -> Result<Box<dyn Clipboard + Send>, ClipError> {
    Ok(Box::new(clip::windows::WinClipboard::new()?))
}

/// Session events delivered to the thread that owns the control channel writer.
pub(crate) enum Event {
    Send(Msg),
    Pong,
    Closed(String),
}

/// What the input capture needs for one session.
pub(crate) struct CaptureParams {
    pub side: Side,
    pub client: edge::Size,
    pub motion: MotionOut,
    pub events: mpsc::Sender<Event>,
}

/// A running input capture. `stop` returns once local input is no longer captured.
pub(crate) trait Capture {
    fn stop(self: Box<Self>);
}

/// Motion sender for the capture: [`MotionOut::send`] only hands the position
/// to a thread of its own that sends it, so the low-level hook that calls it
/// never waits on the socket. When positions come faster than they go out,
/// only the newest one is sent. The peer address can be updated from another
/// thread.
pub(crate) struct MotionOut {
    shared: Arc<MotionShared>,
    thread: Option<thread::JoinHandle<()>>,
}

struct PeerSlot {
    changed: AtomicBool,
    addr: Mutex<SocketAddr>,
}

#[derive(Default)]
struct Pending {
    pos: Option<(i32, i32)>,
    stop: bool,
}

#[derive(Default)]
struct MotionShared {
    pending: Mutex<Pending>,
    ready: Condvar,
    sent: AtomicU64,
    errors: AtomicU64,
}

impl MotionOut {
    fn start(
        mut sender: MotionSender,
        peer: Arc<PeerSlot>,
        status: Arc<Status>,
    ) -> io::Result<MotionOut> {
        let shared = Arc::new(MotionShared::default());
        let thread = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("motion".into())
                .spawn(move || {
                    loop {
                        let pos = {
                            let mut p = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                            while p.pos.is_none() && !p.stop {
                                p = shared.ready.wait(p).unwrap_or_else(|e| e.into_inner());
                            }
                            match p.pos.take() {
                                Some(pos) => pos,
                                None => return,
                            }
                        };
                        if peer.changed.swap(false, Ordering::AcqRel) {
                            let addr = *peer.addr.lock().unwrap_or_else(|e| e.into_inner());
                            sender.set_peer(addr);
                        }
                        match sender.send(pos.0, pos.1) {
                            Ok(_) => {
                                shared.sent.fetch_add(1, Ordering::Relaxed);
                                status.count_motion();
                            }
                            Err(_) => {
                                shared.errors.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                })?
        };
        Ok(MotionOut {
            shared,
            thread: Some(thread),
        })
    }

    /// Queues (x, y), replacing a position not sent yet.
    pub fn send(&mut self, x: i32, y: i32) {
        self.shared
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pos = Some((x, y));
        self.shared.ready.notify_one();
    }

    /// Motion datagrams sent so far.
    pub fn sent(&self) -> u64 {
        self.shared.sent.load(Ordering::Relaxed)
    }

    /// Motion datagrams that could not be sent so far.
    pub fn send_errors(&self) -> u64 {
        self.shared.errors.load(Ordering::Relaxed)
    }
}

/// Sends what is queued, then ends the sending thread.
impl Drop for MotionOut {
    fn drop(&mut self) {
        self.shared
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop = true;
        self.shared.ready.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn session_id() -> u64 {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    t ^ (u64::from(std::process::id()) << 32)
}

/// Reads `Hello`, answers `Welcome` and returns the client screen size and name.
fn greet(conn: &mut Conn) -> Result<(edge::Size, String), ServerError> {
    let (version, w, h, name) = match conn.recv()? {
        Msg::Hello {
            version,
            screen_w,
            screen_h,
            name,
        } => (version, screen_w, screen_h, name),
        other => {
            return Err(ServerError::Protocol(format!(
                "expected Hello, got {other:?}"
            )));
        }
    };
    if version != PROTOCOL_VERSION {
        return Err(ServerError::Protocol(format!(
            "client speaks version {version}, server {PROTOCOL_VERSION}"
        )));
    }
    let limit = 1..=65_535;
    if !limit.contains(&w) || !limit.contains(&h) {
        return Err(ServerError::Protocol(format!("bad screen size {w}x{h}")));
    }
    conn.send(&Msg::Welcome {
        version: PROTOCOL_VERSION,
        session_id: session_id(),
    })?;
    log!("client {name:?} screen {w}x{h}");
    let size = edge::Size {
        w: w as i32,
        h: h as i32,
    };
    Ok((size, name))
}

/// Learns the client's motion address from authentic datagrams it sends to the
/// server port, for clients whose UDP port differs from the server port.
fn punch_loop(
    socket: UdpSocket,
    key: MotionKey,
    client_ip: IpAddr,
    peer: Arc<PeerSlot>,
    stop: Arc<AtomicBool>,
) {
    let mut filter = MotionFilter::new(key);
    let mut buf = [0u8; MOTION_PACKET_LEN + 1];
    while !stop.load(Ordering::Acquire) {
        let (n, src) = match socket.recv_from(&mut buf) {
            Ok(r) => r,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                continue;
            }
            Err(e) => {
                log!("udp receive failed: {e}");
                thread::sleep(PUNCH_POLL);
                continue;
            }
        };
        if src.ip() != client_ip || filter.open(&buf[..n]).is_err() {
            continue;
        }
        let mut addr = peer.addr.lock().unwrap_or_else(|e| e.into_inner());
        if *addr != src {
            *addr = src;
            peer.changed.store(true, Ordering::Release);
            log!("motion goes to {src}");
        }
    }
}

/// Serves one accepted connection until it ends or a quit is requested. Local
/// input is released, and the clipboard `open_clipboard` gave closed, before
/// this returns.
pub(crate) fn session<F, C>(
    stream: TcpStream,
    udp: &UdpSocket,
    cfg: &ServerConfig,
    status: &Arc<Status>,
    start_capture: F,
    open_clipboard: C,
) -> Result<(), ServerError>
where
    F: FnOnce(CaptureParams) -> Result<Box<dyn Capture>, ServerError>,
    C: FnOnce() -> Result<Box<dyn Clipboard + Send>, ClipError>,
{
    let control = stream.try_clone()?;
    control.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut conn = Conn::server(stream, &cfg.secret)?;
    let (client_size, name) = greet(&mut conn)?;
    control.set_read_timeout(None)?;

    let client_ip = conn.peer_addr()?.ip();
    status.set_connected(&if name.is_empty() {
        client_ip.to_string()
    } else {
        format!("{name} ({client_ip})")
    });
    let default_peer = SocketAddr::new(client_ip, udp.local_addr()?.port());
    let peer = Arc::new(PeerSlot {
        changed: AtomicBool::new(false),
        addr: Mutex::new(default_peer),
    });
    let stop = Arc::new(AtomicBool::new(false));
    let punch_socket = udp.try_clone()?;
    punch_socket.set_read_timeout(Some(PUNCH_POLL))?;
    let punch = {
        let (key, peer, stop) = (conn.udp_rx_key(), peer.clone(), stop.clone());
        thread::spawn(move || punch_loop(punch_socket, key, client_ip, peer, stop))
    };
    let motion = MotionOut::start(
        conn.motion_sender(udp.try_clone()?, default_peer),
        peer,
        status.clone(),
    )?;

    let (tx, rx) = mpsc::channel();
    let clipboard = match open_clipboard()
        .map_err(|e| e.to_string())
        .and_then(|cb| cliplink::ClipLink::start(cb).map_err(|e| e.to_string()))
    {
        Ok(link) => {
            let tx = tx.clone();
            link.connect(move |m| tx.send(Event::Send(m)).is_ok());
            let link = Arc::new(link);
            filelink::bind(&link);
            Some(link)
        }
        Err(e) => {
            log!("clipboard not shared: {e}");
            None
        }
    };
    let (mut reader, mut writer) = conn.split();
    let reader_thread = {
        let tx = tx.clone();
        let clipboard = clipboard.clone();
        thread::spawn(move || {
            loop {
                match reader.recv() {
                    Ok(Msg::Pong { .. }) => {
                        if tx.send(Event::Pong).is_err() {
                            break;
                        }
                    }
                    Ok(Msg::Bye) => {
                        let _ = tx.send(Event::Closed("client said bye".into()));
                        break;
                    }
                    Ok(Msg::Ping { t_us }) => {
                        if tx.send(Event::Send(Msg::Pong { t_us })).is_err() {
                            break;
                        }
                    }
                    Ok(Msg::ClipOffer { seq, formats }) => match &clipboard {
                        Some(link) => link.offer(seq, formats),
                        None => log!("ignoring ClipOffer: no clipboard"),
                    },
                    Ok(other) => log!("ignoring {}", msg_name(&other)),
                    Err(e) => {
                        let _ = tx.send(Event::Closed(format!("connection lost: {e}")));
                        break;
                    }
                }
            }
        })
    };

    let result = match start_capture(CaptureParams {
        side: cfg.client_side,
        client: client_size,
        motion,
        events: tx,
    }) {
        Ok(capture) => {
            let r = pump(&rx, &mut writer, status);
            capture.stop();
            if status.quit_requested() {
                // What the capture sent on its way out: key releases and Leave.
                for event in rx.try_iter() {
                    if let Event::Send(m) = event {
                        let _ = writer.send(&m);
                    }
                }
                let _ = writer.send(&Msg::Bye);
            }
            r
        }
        Err(e) => Err(e),
    };
    let _ = writer.shutdown();
    stop.store(true, Ordering::Release);
    if let Some(link) = &clipboard {
        filelink::unbind();
        link.disconnect();
        link.detach_files();
    }
    let _ = reader_thread.join();
    let _ = punch.join();
    drop(clipboard);
    result
}

/// Writes queued messages and pings until the session ends or a quit is requested.
fn pump(
    rx: &mpsc::Receiver<Event>,
    writer: &mut ConnWriter,
    status: &Status,
) -> Result<(), ServerError> {
    let started = Instant::now();
    let mut next_ping = started + PING_INTERVAL;
    let mut last_pong: Option<Instant> = None;
    loop {
        if status.quit_requested() {
            log!("quit requested");
            return Ok(());
        }
        let wait = next_ping
            .saturating_duration_since(Instant::now())
            .min(QUIT_POLL);
        match rx.recv_timeout(wait) {
            Ok(Event::Send(msg)) => writer.send(&msg)?,
            Ok(Event::Pong) => last_pong = Some(Instant::now()),
            Ok(Event::Closed(reason)) => {
                log!("{reason}");
                return Ok(());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        let now = Instant::now();
        if now >= next_ping {
            if let Some(t) = last_pong
                && now.duration_since(t) > PONG_TIMEOUT
            {
                log!("client stopped answering pings");
                return Ok(());
            }
            let t_us = started.elapsed().as_micros() as u64;
            writer.send(&Msg::Ping { t_us })?;
            next_ping = now + PING_INTERVAL;
        }
    }
}

fn msg_name(m: &Msg) -> &'static str {
    match m {
        Msg::Hello { .. } => "Hello",
        Msg::Welcome { .. } => "Welcome",
        Msg::Enter { .. } => "Enter",
        Msg::Leave => "Leave",
        Msg::Key { .. } => "Key",
        Msg::Button { .. } => "Button",
        Msg::Wheel { .. } => "Wheel",
        Msg::ClipOffer { .. } => "ClipOffer",
        Msg::ClipRequest { .. } => "ClipRequest",
        Msg::FileOffer { .. } => "FileOffer",
        Msg::FileChunk { .. } => "FileChunk",
        Msg::FileDone { .. } => "FileDone",
        Msg::Ping { .. } => "Ping",
        Msg::Pong { .. } => "Pong",
        Msg::Bye => "Bye",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicU32;

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    struct FakeCapture {
        stop: Arc<AtomicBool>,
        stopped: Arc<AtomicU32>,
        thread: thread::JoinHandle<()>,
    }

    impl Capture for FakeCapture {
        fn stop(self: Box<Self>) {
            self.stop.store(true, Ordering::Release);
            let _ = self.thread.join();
            self.stopped.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Sends Enter, then motion (n, 2n) every 10 ms until stopped.
    fn fake_capture(
        stopped: Arc<AtomicU32>,
    ) -> impl FnOnce(CaptureParams) -> Result<Box<dyn Capture>, ServerError> {
        move |p: CaptureParams| {
            let stop = Arc::new(AtomicBool::new(false));
            let flag = stop.clone();
            let thread = thread::spawn(move || {
                let mut motion = p.motion;
                p.events
                    .send(Event::Send(Msg::Enter { x: 0, y: 7 }))
                    .unwrap();
                let mut n = 0;
                while !flag.load(Ordering::Acquire) {
                    n += 1;
                    motion.send(n, 2 * n);
                    thread::sleep(Duration::from_millis(10));
                }
            });
            Ok(Box::new(FakeCapture {
                stop,
                stopped,
                thread,
            }) as Box<dyn Capture>)
        }
    }

    fn config() -> ServerConfig {
        ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            secret: SECRET.into(),
            client_side: Side::Right,
        }
    }

    fn bind() -> (TcpListener, UdpSocket) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let udp = UdpSocket::bind(listener.local_addr().unwrap()).unwrap();
        (listener, udp)
    }

    fn no_clipboard() -> Result<Box<dyn Clipboard + Send>, ClipError> {
        Err(ClipError::Closed)
    }

    /// Connects, says Hello and reads Welcome and the fake capture's Enter.
    fn connect(addr: SocketAddr) -> Conn {
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut client = Conn::client(stream, SECRET).unwrap();
        client
            .send(&Msg::Hello {
                version: PROTOCOL_VERSION,
                screen_w: 100,
                screen_h: 100,
                name: String::new(),
            })
            .unwrap();
        assert!(matches!(client.recv().unwrap(), Msg::Welcome { .. }));
        assert_eq!(client.recv().unwrap(), Msg::Enter { x: 0, y: 7 });
        client
    }

    #[test]
    fn clipboard_goes_both_ways_and_closes_with_the_session() {
        use cliplink::tests::{Boxed, FakeClipboard, text};
        let (listener, udp) = bind();
        let addr = listener.local_addr().unwrap();
        let fake = FakeClipboard::default();
        let server = {
            let fake = fake.clone();
            thread::spawn(move || {
                let (s, _) = listener.accept().unwrap();
                session(
                    s,
                    &udp,
                    &config(),
                    &Arc::default(),
                    fake_capture(Arc::default()),
                    move || Ok(Box::new(Boxed(fake)) as Box<dyn Clipboard + Send>),
                )
            })
        };
        let mut client = connect(addr);
        client
            .send(&Msg::ClipOffer {
                seq: 9,
                formats: text("from the client"),
            })
            .unwrap();
        assert_eq!(fake.wait_sets(1), vec![text("from the client")]);

        fake.change(text("from the server"));
        let offer = loop {
            match client.recv().unwrap() {
                Msg::Ping { .. } => {}
                m => break m,
            }
        };
        assert_eq!(
            offer,
            Msg::ClipOffer {
                seq: 0,
                formats: text("from the server")
            }
        );

        drop(client);
        assert!(server.join().unwrap().is_ok());
        assert!(*fake.dropped.lock().unwrap());
        assert_eq!(fake.wait_sets(1).len(), 1);
    }

    #[test]
    fn motion_out_sends_the_newest_position_from_its_own_thread() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || Conn::client(TcpStream::connect(addr).unwrap(), SECRET));
        let server = Conn::server(listener.accept().unwrap().0, SECRET).unwrap();
        let client = client.join().unwrap().unwrap();
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let to = rx_sock.local_addr().unwrap();
        let mut receiver = client.motion_receiver(rx_sock);
        let peer = Arc::new(PeerSlot {
            changed: AtomicBool::new(false),
            addr: Mutex::new(to),
        });
        let status = Arc::new(Status::new());
        let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut out =
            MotionOut::start(server.motion_sender(tx_sock, to), peer, status.clone()).unwrap();
        for n in 1..=1000 {
            out.send(n, 2 * n);
        }
        drop(out);
        let mut last = None;
        let mut got = 0;
        while let Ok((m, _)) = receiver.recv() {
            got += 1;
            last = Some((m.x, m.y));
            if last == Some((1000, 2000)) {
                break;
            }
        }
        assert_eq!(
            last,
            Some((1000, 2000)),
            "the newest position goes out last"
        );
        assert!((1..=1000).contains(&got), "{got}");
    }

    #[test]
    fn status_follows_the_session_and_a_quit_says_bye() {
        let (listener, udp) = bind();
        let addr = listener.local_addr().unwrap();
        let status = Arc::new(Status::new());
        let server = {
            let status = status.clone();
            thread::spawn(move || {
                let (s, _) = listener.accept().unwrap();
                let r = session(
                    s,
                    &udp,
                    &config(),
                    &status,
                    fake_capture(Arc::default()),
                    no_clipboard,
                );
                (r, Instant::now())
            })
        };
        let mut client = connect(addr);
        thread::sleep(Duration::from_millis(500));
        let snap = status.snapshot();
        assert_eq!(snap.state, proto::status::LinkState::Connected);
        assert_eq!(snap.peer, "127.0.0.1");
        match snap.rate {
            proto::status::Rate::Live(hz) => assert!((50..=110).contains(&hz), "{hz} Hz"),
            other => panic!("expected a live rate, got {other:?}"),
        }

        let asked = Instant::now();
        status.request_quit();
        let last = loop {
            match client.recv().unwrap() {
                Msg::Ping { .. } => {}
                m => break m,
            }
        };
        assert_eq!(last, Msg::Bye);
        let (r, ended) = server.join().unwrap();
        assert!(r.is_ok(), "{r:?}");
        assert!(ended - asked < QUIT_POLL * 5, "{:?}", ended - asked);
    }

    #[test]
    fn hello_welcome_motion_to_punched_address_and_release_on_disconnect() {
        let (listener, udp) = bind();
        let server_addr = listener.local_addr().unwrap();
        let stopped = Arc::new(AtomicU32::new(0));
        let server = {
            let stopped = stopped.clone();
            thread::spawn(move || {
                let (s, _) = listener.accept().unwrap();
                session(
                    s,
                    &udp,
                    &config(),
                    &Arc::default(),
                    fake_capture(stopped),
                    no_clipboard,
                )
            })
        };

        let stream = TcpStream::connect(server_addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut client = Conn::client(stream, SECRET).unwrap();
        client
            .send(&Msg::Hello {
                version: PROTOCOL_VERSION,
                screen_w: 2560,
                screen_h: 1440,
                name: "test".into(),
            })
            .unwrap();
        assert!(matches!(
            client.recv().unwrap(),
            Msg::Welcome {
                version: PROTOCOL_VERSION,
                ..
            }
        ));
        assert_eq!(client.recv().unwrap(), Msg::Enter { x: 0, y: 7 });

        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut punch = client.motion_sender(rx_sock.try_clone().unwrap(), server_addr);
        let mut receiver = client.motion_receiver(rx_sock);
        let mut got = None;
        for _ in 0..50 {
            punch.send(0, 0).unwrap();
            if let Ok((m, _)) = receiver.recv() {
                got = Some(m);
                break;
            }
        }
        let m = got.expect("no motion reached the punched address");
        assert!(m.x > 0);
        assert_eq!(m.y, 2 * m.x);
        assert_eq!(stopped.load(Ordering::Acquire), 0);

        drop(client);
        let result = server.join().unwrap();
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(stopped.load(Ordering::Acquire), 1);
    }

    #[test]
    fn first_message_must_be_hello_with_our_version() {
        for (first, want) in [
            (Msg::Ping { t_us: 1 }, "expected Hello"),
            (
                Msg::Hello {
                    version: PROTOCOL_VERSION + 1,
                    screen_w: 10,
                    screen_h: 10,
                    name: String::new(),
                },
                "version",
            ),
            (
                Msg::Hello {
                    version: PROTOCOL_VERSION,
                    screen_w: 0,
                    screen_h: 10,
                    name: String::new(),
                },
                "screen size",
            ),
        ] {
            let (listener, udp) = bind();
            let addr = listener.local_addr().unwrap();
            let stopped = Arc::new(AtomicU32::new(0));
            let server = {
                let stopped = stopped.clone();
                thread::spawn(move || {
                    let (s, _) = listener.accept().unwrap();
                    session(
                        s,
                        &udp,
                        &config(),
                        &Arc::default(),
                        fake_capture(stopped),
                        no_clipboard,
                    )
                })
            };
            let mut client = Conn::client(TcpStream::connect(addr).unwrap(), SECRET).unwrap();
            client.send(&first).unwrap();
            match server.join().unwrap() {
                Err(ServerError::Protocol(m)) => assert!(m.contains(want), "{m}"),
                other => panic!("expected protocol error, got {other:?}"),
            }
            assert_eq!(stopped.load(Ordering::Acquire), 0);
        }
    }

    #[test]
    fn silent_client_times_out_in_the_handshake() {
        let (listener, udp) = bind();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let started = Instant::now();
            let r = session(
                s,
                &udp,
                &config(),
                &Arc::default(),
                fake_capture(Arc::default()),
                no_clipboard,
            );
            (r, started.elapsed())
        });
        let _idle = TcpStream::connect(addr).unwrap();
        let (r, took) = server.join().unwrap();
        assert!(
            matches!(r, Err(ServerError::Proto(ProtoError::Io(_)))),
            "{r:?}"
        );
        assert!(took >= HANDSHAKE_TIMEOUT && took < HANDSHAKE_TIMEOUT * 2);
    }

    #[test]
    fn capture_failure_ends_the_session() {
        let (listener, udp) = bind();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            session(
                s,
                &udp,
                &config(),
                &Arc::default(),
                |_| Err(ServerError::Capture("no hooks".into())),
                no_clipboard,
            )
        });
        let mut client = Conn::client(TcpStream::connect(addr).unwrap(), SECRET).unwrap();
        client
            .send(&Msg::Hello {
                version: PROTOCOL_VERSION,
                screen_w: 100,
                screen_h: 100,
                name: String::new(),
            })
            .unwrap();
        assert!(matches!(client.recv().unwrap(), Msg::Welcome { .. }));
        assert!(matches!(
            server.join().unwrap(),
            Err(ServerError::Capture(m)) if m == "no hooks"
        ));
        assert!(client.recv().is_err());
    }

    #[test]
    fn client_that_stops_answering_pings_is_dropped() {
        let (listener, udp) = bind();
        let addr = listener.local_addr().unwrap();
        let stopped = Arc::new(AtomicU32::new(0));
        let server = {
            let stopped = stopped.clone();
            thread::spawn(move || {
                let (s, _) = listener.accept().unwrap();
                let started = Instant::now();
                let r = session(
                    s,
                    &udp,
                    &config(),
                    &Arc::default(),
                    fake_capture(stopped),
                    no_clipboard,
                );
                (r, started.elapsed())
            })
        };
        let mut client = Conn::client(TcpStream::connect(addr).unwrap(), SECRET).unwrap();
        client
            .send(&Msg::Hello {
                version: PROTOCOL_VERSION,
                screen_w: 100,
                screen_h: 100,
                name: String::new(),
            })
            .unwrap();
        assert!(matches!(client.recv().unwrap(), Msg::Welcome { .. }));
        assert_eq!(client.recv().unwrap(), Msg::Enter { x: 0, y: 7 });
        let t_us = match client.recv().unwrap() {
            Msg::Ping { t_us } => t_us,
            other => panic!("expected Ping, got {other:?}"),
        };
        client.send(&Msg::Pong { t_us }).unwrap();
        // Keep the connection open but never answer again.
        let (r, took) = server.join().unwrap();
        assert!(r.is_ok(), "{r:?}");
        assert!(took > PING_INTERVAL + PONG_TIMEOUT, "{took:?}");
        assert!(took < PING_INTERVAL * 3 + PONG_TIMEOUT, "{took:?}");
        assert_eq!(stopped.load(Ordering::Acquire), 1);
        drop(client);
    }

    #[test]
    fn side_parses() {
        assert_eq!("right".parse::<Side>(), Ok(Side::Right));
        assert_eq!("Left".parse::<Side>(), Ok(Side::Left));
        assert_eq!("top".parse::<Side>(), Ok(Side::Top));
        assert_eq!("bottom".parse::<Side>(), Ok(Side::Bottom));
        assert!("middle".parse::<Side>().is_err());
    }
}
