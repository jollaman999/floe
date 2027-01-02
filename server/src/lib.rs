//! The server: captures local input and forwards it to the clients.
//!
//! [`run`] keeps any number of clients connected at once, each with its own
//! control connection, motion address and pings. Each client screen sits next
//! to the server screen or next to another client screen ([`layout`]). While a
//! placed client is connected, low-level hooks and Raw Input (Windows), the
//! InputCapture portal (Linux on Wayland, see `linux.rs`), XInput 2 and grabs
//! (Linux on X11, see `x11.rs`) or an event tap (macOS) watch
//! the local mouse and keyboard; when the cursor hits a border with a client next to it,
//! input is swallowed locally and sent to that client only, moving on to the
//! screen beyond each border the virtual cursor crosses, until it crosses back
//! to the server, Scroll Lock is pressed or the client goes away. The clipboard
//! is shared with every client: a change made by another program goes to all of
//! them as `ClipOffer`, and a client's offer is put on the local clipboard and
//! passed on to the other clients. One emptied where it was copied
//! (`ClipClear`) is emptied where it was put and still is. A client that
//! connects is sent what went to the clients last, when the local clipboard
//! still holds it (not files, nor a copy marked secret), and sends only what
//! is copied there after.
#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use clip::age::Moment;
use clip::{ClipError, Clipboard, Formats};
use proto::status::{Failure, Rate, Status};
use proto::{
    ClipJoiner, ClipSender, Conn, ConnWriter, Fingerprint, Form, Frac, HelperNote, HelperPins,
    HelperProof, Identity, InputPeer, InputSender, KEEPALIVE_BEAT, KEEPALIVE_FRACTIONS,
    KEEPALIVE_HELPER, KEEPALIVE_LATE, KEEPALIVE_OWN, KEEPALIVE_STROKES, LastHeard, LatePress,
    LateWheel, MAX_LATE, MAX_LATE_WHEEL, MOTION_PACKET_LEN, MotionFilter, MotionSender, Msg,
    PROTOCOL_VERSION, ProtoError, Spot,
};

use crate::layout::Plan;
use proto::sock::PrivateClone;

macro_rules! log {
    ($($arg:tt)*) => {
        $crate::log_line(format_args!($($arg)*))
    };
}

mod cliplink;
mod crossing;
mod drag;
#[cfg(target_os = "linux")]
mod drag_escape;
mod edge;
mod engine;
mod filelink;
pub mod helper;
#[cfg(windows)]
pub mod helper_agent;
mod keymap;
pub mod layout;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod mac_logic;
mod pointer;
#[cfg(target_os = "linux")]
mod portal;
#[cfg(target_os = "linux")]
mod remote_desktop;
mod session_lock;
#[cfg(target_os = "linux")]
mod shortcut;
mod sink;
#[cfg(windows)]
mod win;
#[cfg(target_os = "linux")]
mod wlr;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(target_os = "macos")]
pub use dnd::{sink_mac::restart_with, source_mac::pump_main};

pub use crossing::{CrossingSupport, crossing_support, set_crossing};
pub use dnd::Side;
pub use edge::Align;
pub use layout::Placement;

/// The monitors in the order `server_monitor` numbers them, each with whether
/// it is the primary one; none when the display cannot be reached. On X11
/// RandR's monitors, which the server reads too; on Wayland the outputs the
/// drop strips are numbered by (see `dnd::source_wayland::monitors`).
#[cfg(target_os = "linux")]
pub fn monitors() -> Vec<(dnd::Rect, bool)> {
    if x11::x11_session() {
        dnd::source_x11::monitors_marked()
    } else {
        dnd::source_wayland::monitors_marked()
    }
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// TCP control and UDP motion address (same port).
    pub listen: SocketAddr,
    /// Pairing secret shared with the clients.
    pub secret: String,
    /// The key this server proves itself with in each handshake: the same
    /// every time it runs, as the clients keep its fingerprint.
    pub identity: Arc<Identity>,
    /// Where each client screen sits.
    pub clients: Vec<Placement>,
    /// The file of the input helpers this server knows ([`HelperPins`]);
    /// `None` for a server that keeps nothing: it takes any connection that
    /// says it is a client's input helper, as one from before 0.5.0 does.
    pub helpers: Option<PathBuf>,
}

#[derive(Debug)]
pub enum ServerError {
    Io(io::Error),
    /// The port to receive on could not be had.
    Port {
        addr: SocketAddr,
        /// UDP, which carries the motion; else TCP.
        udp: bool,
        source: io::Error,
    },
    Proto(ProtoError),
    /// The client broke the session protocol (e.g. the first message was not `Hello`).
    Protocol(String),
    /// Hooks or Raw Input could not be set up.
    Capture(String),
    /// The input capture is off until the user does something: a dialog of
    /// the desktop waits for an answer, or the user ended or refused it.
    CaptureHeld(String),
    /// The arrangement of client screens does not hold together.
    Layout(String),
    /// Input capture is only implemented on Windows, Linux and macOS.
    Unsupported,
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "i/o error: {e}"),
            Self::Port { addr, udp, source } => {
                let over = if *udp { "UDP" } else { "TCP" };
                write!(f, "cannot receive on {addr} ({over}): {source}")?;
                if source.kind() == io::ErrorKind::PermissionDenied {
                    f.write_str(
                        "; the system does not let this account use the port (its security \
                         policy, such as SELinux, or a port it keeps for itself)",
                    )?;
                }
                Ok(())
            }
            Self::Proto(e) => write!(f, "protocol error: {e}"),
            Self::Protocol(m) => write!(f, "client error: {m}"),
            Self::Capture(m) => write!(f, "input capture failed: {m}"),
            Self::CaptureHeld(m) => write!(f, "no input capture: {m}"),
            Self::Layout(m) => write!(f, "screen arrangement: {m}"),
            Self::Unsupported => f.write_str("the server only runs on Windows, Linux and macOS"),
        }
    }
}

impl std::error::Error for ServerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) | Self::Port { source: e, .. } => Some(e),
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

thread_local! {
    /// Takes the log lines of this thread (see [`log_through`]).
    static LOG_TO: std::cell::RefCell<Option<mpsc::Sender<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Hands the log lines of the calling thread, whatever code on it logs them,
/// to `to` instead of writing them; `None` writes them again.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn log_through(to: Option<mpsc::Sender<String>>) {
    LOG_TO.with(|l| *l.borrow_mut() = to);
}

#[cfg(test)]
thread_local! {
    /// Called as this thread logs a line.
    static LOGGED: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Logs a line with the time since the start. The threads the input goes
/// through do not wait for it to be written (see [`proto::log`]).
#[doc(hidden)]
pub fn log_line(args: fmt::Arguments<'_>) {
    #[cfg(test)]
    LOGGED.with(|f| {
        if let Some(f) = &*f.borrow() {
            f();
        }
    });
    let handed_on = LOG_TO.try_with(|l| {
        l.borrow()
            .as_ref()
            .is_some_and(|to| to.send(args.to_string()).is_ok())
    });
    if handed_on == Ok(true) {
        return;
    }
    let t = start_time().elapsed();
    proto::logln!("[{:>4}.{:03}] {args}", t.as_secs(), t.subsec_millis());
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const PING_INTERVAL: Duration = Duration::from_secs(1);
/// [`PING_INTERVAL`] for the two connections of a client whose input helper
/// takes its input, while the cursor is there: one that hangs is known by
/// [`HANG`] after its first ping unanswered.
const PING_QUICK: Duration = Duration::from_millis(200);
/// [`PING_QUICK`] while one of the two is [`BEHIND`] the other: one that
/// hangs is known that much sooner, and a segment lost on the way is sent
/// again as the next ones get there, not only once TCP has waited for it.
const PING_BEHIND: Duration = Duration::from_millis(50);
/// See [`Pulse::behind`]: more than the way to the two differs by.
const BEHIND: Duration = Duration::from_millis(100);
/// How much later the client's other connection has to have been sent a ping
/// it answered than one of this connection's that is unanswered, for this one
/// to hang (see [`Pulse::behind`]). A segment lost on one of them alone is
/// sent again within this, but one lost several times in a row is not: a
/// side whose beats still come does not hang either (see [`Pulse::quiet`]).
const HANG: Duration = Duration::from_millis(500);
/// How much later than its own last beat ([`KEEPALIVE_BEAT`]) one of the
/// client's other connection has to come for a side to have stopped: several
/// may be lost in a row.
const QUIET: Duration = Duration::from_millis(400);
/// How long a connection that says it is the input helper of a client whose
/// helper is known has to prove it ([`HelperNote::Proof`]): the first
/// message after its `Hello`.
const PROOF_WAIT: Duration = Duration::from_secs(2);
/// How old the last keepalive with [`KEEPALIVE_OWN`] of an input helper may
/// be for its word to hold still: a client sends one every two seconds, and
/// more often while it is pinged often. Of one that hangs, [`QUIET`] is it:
/// one that is kept from running cannot say that a UAC prompt or the lock
/// screen came, and is not taken to have.
const VOUCH_IDLE: Duration = Duration::from_millis(2500);
/// How long an input helper that proved itself has to say what is in front
/// ([`HelperNote::Own`]) before it is taken to have said that the user's own
/// windows are not: until then its client's user's Floe keeps the input it
/// has, as the helper connects again while the cursor is there.
const VOUCH_FIRST: Duration = Duration::from_secs(1);
/// For how long what is typed waits at most for the first word of an input
/// helper that proved itself ([`Desk::asked`]): one that hangs says nothing.
const FIRST_WORD: Duration = Duration::from_millis(150);

/// [`FIRST_WORD`] for client `name`.
fn first_word(name: &str) -> Duration {
    #[cfg(test)]
    if let Some(w) = lock(&FIRST_WORDS).iter().find(|w| w.0 == name) {
        return w.1;
    }
    let _ = name;
    FIRST_WORD
}

/// The clients whose input waits that long instead, for a test to be done
/// with what it does meanwhile on a machine that is behind as well.
#[cfg(test)]
static FIRST_WORDS: Mutex<Vec<(String, Duration)>> = Mutex::new(Vec::new());

/// See [`Hub::vouch_for`].
const VOUCH_SETTLE: Duration = Duration::from_secs(1);
/// How long a user's Floe that connects waits for the input helper of its
/// client that proved itself and was lost ([`LostHelper`]). That one connects
/// again at once as it hears of the lost connection, which may be later, and
/// every two seconds as long as it does not get through: the user's Floe, which
/// waits two seconds first, is mostly back after it, and else waits for the
/// rest of those two.
const LOST_HELPER_WAIT: Duration = Duration::from_secs(5);
/// How many input helpers that are gone the hub keeps the last word of.
const VOUCH_LEFT_KEPT: usize = 8;
/// See [`Hub::drag_held_up`].
const DRAG_END_WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// How long nothing more of the files of a drag, with its buttons up, comes in
/// here or is written to the client's file channel, while some of them still
/// has to, before it is called off (see [`Hub::drag_held_up`]). A client that
/// hears nothing of them gives up on its own after [`clip::files::STALL`],
/// half of this.
const DRAG_STILL: Duration = if cfg!(test) {
    Duration::from_secs(8)
} else {
    clip::files::STALL.saturating_mul(2)
};
/// [`DRAG_STILL`] once all of them is written: the server does not see how the
/// client takes what the buffers on the way hold, several MB, which a slow
/// network or disk may take minutes for.
const DRAG_TAIL: Duration = Duration::from_secs(if cfg!(test) { 20 } else { 600 });
/// Longest a quit waits for the file channels to close before it says Bye:
/// closed before, their copies are told as dropped for the quit, not for a
/// lost connection.
const QUIT_FILES_SOON: Duration = Duration::from_millis(100);
/// Longest a quit waits for them after Bye: a thread of theirs may be held up
/// by a slow disk or another program.
const QUIT_FILES: Duration = Duration::from_secs(2);
/// A client that sends nothing for this long, not even a part of a frame, is
/// gone and its session ends. It answers each ping, so a live one never is.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(3);
/// The same for one still heard in datagrams: it is there, and what was lost
/// on the way holds its TCP up. Windows sends again 0.3, 0.9, 2.1, 4.5 and
/// 9.3 s after the first loss, so a network gone for 5 s is back in TCP only
/// at the last of these.
const HELD_UP_TIMEOUT: Duration = Duration::from_secs(12);
/// A client that sent nothing for this long, a ping unanswered, gets the
/// pings in datagrams too.
const HELD_UP_AFTER: Duration = Duration::from_millis(1500);
/// Longest a write to a client may block; longer, and the client stopped
/// reading (a live one reads all the time: clipboard parts wait for its
/// acknowledgements, so its socket buffer never fills).
const WRITE_TIMEOUT: Duration = SILENCE_TIMEOUT;
const PUNCH_POLL: Duration = Duration::from_millis(250);
/// How often a waiting server looks for a quit request.
const QUIT_POLL: Duration = Duration::from_millis(100);

/// Runs the server until a fatal error. Blocks the calling thread.
pub fn run(cfg: ServerConfig) -> Result<(), ServerError> {
    run_watched(cfg, Arc::default(), Arc::new(Status::new()))
}

/// Like [`run`], and keeps `status` up to date. Returns `Ok` once
/// [`Status::request_quit`] was called and local input is released (after a
/// `Leave` and `Bye` to the clients).
pub fn run_with(cfg: ServerConfig, status: Arc<Status>) -> Result<(), ServerError> {
    run_watched(cfg, Arc::default(), status)
}

/// Like [`run_with`], and keeps `watch` up to date with the connected clients
/// and where the cursor is. A program that has [`proto::log::start`] run first
/// keeps the input going while its standard error takes no text.
pub fn run_watched(
    cfg: ServerConfig,
    watch: Arc<layout::Watch>,
    status: Arc<Status>,
) -> Result<(), ServerError> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        start_time();
        #[cfg(windows)]
        {
            win::init_process();
            proto::prio::keep_fine_timer();
        }
        #[cfg(target_os = "macos")]
        if !mac::init_process(&status) {
            return Ok(());
        }
        let Some((listener, udp)) = held_ports(cfg.listen, &status)? else {
            return Ok(());
        };
        log!("listening on {} (tcp+udp)", listener.local_addr()?);
        serve(
            listener,
            udp,
            &cfg,
            watch,
            status,
            #[cfg(windows)]
            win::start_capture,
            #[cfg(target_os = "macos")]
            mac::start_capture,
            open_clipboard,
        )
    }
    #[cfg(target_os = "linux")]
    {
        if x11::x11_session() {
            return x11::run(cfg, watch, status);
        }
        let backend = wlr::backend();
        if backend == wlr::Backend::Wlr {
            return wlr::run(cfg, watch, status);
        }
        // `linux::run` fails with `ServerError::Capture` only while it opens
        // the portal session, before it listens: `serve` never does.
        match linux::run(cfg.clone(), watch.clone(), status.clone()) {
            Err(e) if wlr::fall_back(backend, &e) => {
                log!("{e}; capturing through the wlroots protocols instead");
                wlr::run(cfg, watch, status)
            }
            r => r,
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (cfg, watch, status);
        Err(ServerError::Unsupported)
    }
}

#[cfg(windows)]
fn open_clipboard() -> Result<Box<dyn Clipboard + Send>, ClipError> {
    Ok(Box::new(clip::windows::WinClipboard::new()?))
}

/// How long [`bind_listener`] waits for a port still held by a server that is
/// ending (one starting again after its settings changed).
const BIND_WAIT: Duration = Duration::from_secs(30);

/// The ports this process holds, kept across runs: settings applied in the
/// process run the server again on clones of the same sockets, so nothing has
/// to let go of a port and bind it again.
static PORTS: Mutex<Option<(SocketAddr, TcpListener, UdpSocket)>> = Mutex::new(None);

/// Clones of the TCP and UDP sockets on `addr`, bound the first time (or when
/// `addr` changed); `None` as [`bind_ports`].
pub(crate) fn held_ports(
    addr: SocketAddr,
    status: &Status,
) -> Result<Option<(TcpListener, UdpSocket)>, ServerError> {
    let mut held = lock(&PORTS);
    if !held.as_ref().is_some_and(|(a, _, _)| *a == addr) {
        *held = None;
        let Some((l, u)) = bind_ports(addr, status)? else {
            return Ok(None);
        };
        *held = Some((addr, l, u));
    }
    let (_, l, u) = held.as_ref().expect("bound above");
    Ok(Some((l.try_clone_private()?, u.try_clone_private()?)))
}

/// Whether [`held_ports`] has the ports on `addr` or could bind them now,
/// waiting as it does; false when `status` was asked to quit meanwhile. They
/// are let go of again: a client is refused, not left without an answer, for
/// as long as nothing takes connections.
#[cfg(target_os = "linux")]
pub(crate) fn try_ports(addr: SocketAddr, status: &Status) -> Result<bool, ServerError> {
    if lock(&PORTS).as_ref().is_some_and(|(a, _, _)| *a == addr) {
        return Ok(true);
    }
    Ok(bind_ports(addr, status)?.is_some())
}

/// Binds TCP and UDP on `addr`, trying again for [`BIND_WAIT`] while either
/// is in use: the server before this one lets go of both only as it ends.
/// `None` when `status` was asked to quit meanwhile.
/// The UDP socket, which carries the motion, is marked DSCP 46, as is each
/// control connection ([`session`]); the file channels are not.
pub(crate) fn bind_ports(
    addr: SocketAddr,
    status: &Status,
) -> Result<Option<(TcpListener, UdpSocket)>, ServerError> {
    bind_ports_by(addr, status, TcpListener::bind, UdpSocket::bind)
}

/// [`bind_ports`], with what binds each of the two. A port the system does
/// not let this account use is told in `status`.
fn bind_ports_by(
    addr: SocketAddr,
    status: &Status,
    tcp: impl Fn(SocketAddr) -> io::Result<TcpListener>,
    udp: impl Fn(SocketAddr) -> io::Result<UdpSocket>,
) -> Result<Option<(TcpListener, UdpSocket)>, ServerError> {
    let until = Instant::now() + BIND_WAIT;
    let failed = |addr, udp| move |source| ServerError::Port { addr, udp, source };
    let both = || {
        let l = tcp(addr).map_err(failed(addr, false))?;
        let at = l.local_addr()?;
        let u = udp(at).map_err(failed(at, true))?;
        Ok((l, u))
    };
    loop {
        match both() {
            Err(ServerError::Port { source: e, .. })
                if e.kind() == io::ErrorKind::AddrInUse && Instant::now() < until =>
            {
                if status.quit_requested() {
                    log!("quit while {addr} is in use");
                    return Ok(None);
                }
                thread::sleep(Duration::from_millis(200));
            }
            Ok((l, u)) => {
                proto::sock::expedite(&u);
                return Ok(Some((l, u)));
            }
            Err(e) => {
                if let ServerError::Port { source, .. } = &e
                    && source.kind() == io::ErrorKind::PermissionDenied
                {
                    status.set_failed(Failure::PortForbidden, &e.to_string());
                }
                return Err(e);
            }
        }
    }
}

/// What [`serve`] runs beside its own thread. Ended as this is dropped,
/// however [`serve`] returns: the hub lets go of the local input, and the
/// threads holding the ports let go of them, so the next run in this process
/// can bind them again.
struct Serving {
    hub: mpsc::Sender<Event>,
    hub_thread: Option<thread::JoinHandle<()>>,
    /// Ends the threads holding the ports.
    stop: Arc<AtomicBool>,
    punch: Option<thread::JoinHandle<()>>,
    /// Where a connection wakes the thread that accepts them, once it runs.
    wake: Option<SocketAddr>,
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.hub.send(Event::Quit);
        if let Some(t) = self.hub_thread.take() {
            let _ = t.join();
        }
        self.stop.store(true, Ordering::Release);
        if let Some(wake) = self.wake {
            let wake = SocketAddr::new(
                if wake.ip().is_unspecified() {
                    IpAddr::from([127, 0, 0, 1])
                } else {
                    wake.ip()
                },
                wake.port(),
            );
            let _ = TcpStream::connect_timeout(&wake, Duration::from_secs(1));
        }
        if let Some(t) = self.punch.take() {
            let _ = t.join();
        }
    }
}

/// Accepts clients on `listener` until accepting fails; each one is served by a
/// thread of its own, and one more thread keeps track of them all.
pub(crate) fn serve<F, C>(
    listener: TcpListener,
    udp: UdpSocket,
    cfg: &ServerConfig,
    watch: Arc<layout::Watch>,
    status: Arc<Status>,
    start_capture: F,
    open_clipboard: C,
) -> Result<(), ServerError>
where
    F: Fn(CaptureParams) -> Result<Box<dyn Capture>, ServerError> + Send + 'static,
    C: Fn() -> Result<Box<dyn Clipboard + Send>, ClipError> + Send + 'static,
{
    let plan = Plan::new(cfg.clients.clone()).map_err(|e| ServerError::Layout(e.to_string()))?;
    for p in plan.placements() {
        let of = p.of.as_deref().unwrap_or("the server");
        log!(
            "client {} is {} of {of}, align {}, offset {}{}",
            p.label(),
            p.side,
            p.align,
            p.offset,
            p.server_monitor
                .map(|n| format!(", server monitor {n}"))
                .unwrap_or_default()
        );
    }
    let (hub_tx, hub_rx) = mpsc::channel();
    let files_root = filelink::incoming_root();
    let pins = cfg.helpers.clone().map(HelperPins);
    #[cfg(test)]
    let slept = tests::SLEPT.with_borrow(Clone::clone);
    let motions = Motions::default();
    let hub = {
        let hub_motions = motions.clone();
        let tx = hub_tx.clone();
        let status = status.clone();
        thread::Builder::new().name("hub".into()).spawn(move || {
            proto::prio::raise_current_thread_aside("hub");
            let mut hub = Hub::new(plan, tx, watch, status, start_capture, open_clipboard);
            hub.files_root = files_root;
            hub.pins = pins;
            hub.motions = hub_motions;
            #[cfg(test)]
            {
                hub.slept = slept;
            }
            hub.run(&hub_rx)
        })?
    };
    let mut serving = Serving {
        hub: hub_tx.clone(),
        hub_thread: Some(hub),
        stop: Arc::default(),
        punch: None,
        wake: None,
    };
    let net = Arc::new(Net {
        udp: udp.try_clone_private()?,
        secret: cfg.secret.clone(),
        identity: cfg.identity.clone(),
        pins: cfg.helpers.clone().map(HelperPins),
        hub: hub_tx,
        punchers: Arc::default(),
        motions,
    });
    serving.punch = Some({
        let (punchers, stop) = (net.punchers.clone(), serving.stop.clone());
        udp.set_read_timeout(Some(PUNCH_POLL))?;
        thread::Builder::new()
            .name("punch".into())
            .spawn(move || punch_loop(udp, punchers, stop))?
    });
    status.set_waiting();
    serving.wake = Some(listener.local_addr()?);
    let files_to = Mutex::new(net.hub.clone());
    let incoming = filelink::listen(
        listener,
        cfg.secret.clone(),
        cfg.identity.clone(),
        serving.stop.clone(),
        move |session, conn, socket| {
            let _ = lock(&files_to).send(Event::Files(session, conn, socket));
        },
    );
    loop {
        status.set_remote_session(session_lock::remote());
        if status.quit_requested() {
            log!("quit");
            return Ok(());
        }
        let filelink::Accepted {
            stream,
            addr,
            ticket,
        } = match incoming.recv_timeout(QUIT_POLL) {
            Ok(accepted) => accepted,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("the accept thread ended").into());
            }
        };
        log!("connection from {addr}");
        let net = net.clone();
        let status = status.clone();
        let spawned = thread::Builder::new()
            .name(format!("session {addr}"))
            .spawn(move || match session(stream, &net, ticket) {
                Ok(()) => log!("session with {addr} ended"),
                Err(e) => {
                    log!("session with {addr} failed: {e}");
                    if let ServerError::Proto(ProtoError::VersionMismatch { theirs, .. }) = e {
                        status.set_mismatch(&addr.ip().to_string(), theirs);
                    }
                }
            });
        // The connection went with the closure.
        if let Err(e) = spawned {
            log!("no thread for the session with {addr}: {e}; closed");
        }
    }
}

#[cfg(target_os = "macos")]
fn open_clipboard() -> Result<Box<dyn Clipboard + Send>, ClipError> {
    let clipboard = clip::mac::MacClipboard::new()?;
    if let Some(s) = clipboard.sharing() {
        s.used_as(clip::used::mac());
    }
    Ok(Box::new(clipboard))
}

/// Events for the thread that owns a control channel writer, and for the hub.
pub(crate) enum Event {
    /// To a session: send this. To the hub: send this to the target.
    Send(Msg),
    /// To a session: a clipboard offer waits in its [`ClipSlot`].
    Clip,
    /// To a session: the client read this many more bytes of clipboard parts.
    ClipAcked(u32),
    Closed(String),
    /// To a session: all that was queued for it before this is written. It
    /// notes so, with this number ([`Pulse::marked`]).
    Mark(u64),
    /// From the capture: later `Send`s go to the client of this session.
    Target(u64),
    /// An input helper of the client of this name, there, finished the
    /// handshake, and joins once the sender is dropped: what the one before
    /// it had yet to put in goes to the user's Floe first. Whether it proved
    /// to hold the key known for that client's helper.
    Comes(String, IpAddr, bool, mpsc::Sender<()>),
    /// A connection from this address is at its handshake, and is not any
    /// more without having joined.
    Coming(IpAddr),
    CameNot(IpAddr),
    /// A client finished the handshake.
    Joined(Box<Joined>),
    /// The session ended.
    Gone(u64),
    /// Another program changed the local clipboard.
    ClipLocal(Msg),
    /// A client offered its clipboard (session, seq, formats).
    ClipFrom(u64, u32, Formats),
    /// A client emptied its clipboard, which held its offer (session, seq).
    ClipClearFrom(u64, u32),
    /// To the hub: release local input, say Leave and Bye, and end.
    Quit,
    /// To the hub: a file drag of these files went over to a client as
    /// transfer `id`; they go out once its `DragFiles` does.
    DragCrossed(u64, Vec<PathBuf>),
    /// To the hub: a file channel for session `id`.
    Files(u64, Conn, TcpStream),
    /// To the hub: the drag that crossed as transfer `id` is over on the
    /// client side; the local drag has to end.
    DragEnded(u64),
    /// The cursor came back with the button of that drag, of these files,
    /// held: it goes on here.
    DragBack(u64, Vec<PathBuf>),
    /// To the hub: the button of a drag that did not go over, and will not,
    /// may have gone up on a client; the local drag has to end.
    DragUnsent,
    /// To the hub: the file copy `id` to the client of `session` (`None`
    /// when it went nowhere) ended; `Ok` when all of it was sent.
    DragSent(Option<u64>, u64, Result<(), String>),
    /// To the hub: client `session` called off the drag of transfer `id`.
    DragCancelFrom(u64, u64),
    /// To the hub: client `session` reports a file drag of these top-level
    /// items over a side of its screen (a side number), or none.
    DragOverFrom(u64, u8, Vec<String>),
    /// To the hub: the copy `id` of a drag relayed from a client came in
    /// whole (its top-level items) or did not.
    RelayIn(u64, Result<Vec<PathBuf>, String>),
    /// To the hub: the copy of a drag relayed from a client is coming in
    /// (a [`clip::files::Finished::Receiving`]).
    RelayComing(clip::files::Finished),
    /// To the hub: the server sink called off the drop of copy `id`.
    SinkCalledOff(u64),
    /// To the hub: the drop of copy `id` ended on client `session` (`None`:
    /// the server sink), taken or not (`Msg::DragLanded`).
    DragLanded(Option<u64>, u64, bool),
    /// To the hub: whether the server sink drops may have changed.
    SinkDrops,
    /// To the hub: client `session` says whether its connection has the
    /// turn to inject (`Msg::Turn`).
    TurnFrom(u64, bool),
    /// To the hub: capture run `0` (see [`CaptureEnd`]) is over, for this
    /// reason unless the hub stopped it.
    CaptureEnded(u64, ServerError),
    /// To the hub: what a [`ServerError::CaptureHeld`] waited for was
    /// answered; start the capture again to learn how.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    CaptureAnswered,
    /// To the hub: whether client `session` takes `Msg::Helper` changed.
    HelperTaken(u64),
    /// To the hub: the drag of the `n`th `DragFiles` sent to client
    /// `session`, and those before it, are over there
    /// ([`HelperNote::DragDone`]).
    DragDoneFrom(u64, u32),
    /// To the hub: client `session`, which takes `Msg::Helper`, answered a
    /// ping (see [`Hub::answered`]).
    Answered(u64),
    /// To the hub: motion gets to client `session`, an input helper
    /// ([`HelperNote::Hears`]).
    Hears(u64),
    /// To the hub: the input helper `session` sent a proof; the key it
    /// proves it holds, `None` for one that proves nothing
    /// ([`HelperNote::Proof`]).
    ProofFrom(u64, Option<Fingerprint>),
    /// To the hub: the input helper `session` says whether what is typed may
    /// go to the client's user's Floe ([`HelperNote::Own`]).
    OwnFrom(u64, bool),
    /// To the hub: a keepalive of the input helper `session` vouches again
    /// ([`KEEPALIVE_OWN`]), after the last one was taken for too old.
    VouchesAgain(u64),
    /// To the hub: the input helper `session` goes on its own, for good if
    /// so ([`HelperNote::Leaves`]).
    LeavesFrom(u64, bool),
    /// To the hub: the files of a copy to client `session` are all in there,
    /// or do not come any more ([`HelperNote::FilesIn`]).
    FilesInFrom(u64, u64),
    /// To the hub: client `session` answered question `n` about what is in
    /// front there ([`HelperNote::Front`]).
    FrontFrom(u64, u32, [Duration; 2]),
    /// To a session, from [`Outlet`] alone: write this to the control
    /// channel. It has its number.
    Write(Msg),
    /// To a session: ping this often from now on.
    PingEvery(Duration),
    /// To a session: sends a ping right behind what went before.
    PingNow,
}

/// The connection of a client's user's Floe closed for one of the same name
/// from another address, as [`report_takeovers`] tells it. Not an input
/// helper's: it and its user's Floe may reach the server from two addresses
/// of one computer. Also a client whose connection was still open, closed for
/// one of another name from another address that takes its place in the layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Takeover {
    /// The name, as the newer connection says it.
    pub name: String,
    /// The name of the client closed.
    pub old_name: String,
    /// Where the connection closed came from.
    pub from: IpAddr,
    /// Where the newer one comes from.
    pub to: IpAddr,
}

type OnTakeover = Arc<dyn Fn(Takeover) + Send + Sync>;
static ON_TAKEOVER: Mutex<Option<OnTakeover>> = Mutex::new(None);

/// Has `f` told of each [`Takeover`] from now on. It is called on the thread
/// that keeps track of the clients: it must not wait.
pub fn report_takeovers(f: impl Fn(Takeover) + Send + Sync + 'static) {
    *lock(&ON_TAKEOVER) = Some(Arc::new(f));
}

/// The way of the messages to a client. Each gets its number, goes out in a
/// datagram and is queued for the control channel with `inputs` held, so both
/// channels have them in one order whichever thread sends them. Nothing waits
/// with it held: not for the control channel, which the session's thread
/// writes to, nor for room in the socket.
#[derive(Clone)]
struct Outlet {
    inputs: Arc<Mutex<InputSender>>,
    tx: mpsc::Sender<Event>,
    /// How many [`Event::Mark`] went.
    marks: Arc<AtomicU64>,
}

impl Outlet {
    fn send(&self, msg: Msg) {
        self.queue(&mut lock(&self.inputs), msg);
    }

    /// Marks where the control channel is at, behind all that was sent: what
    /// the client answers a ping for that goes behind the mark, it took all
    /// of that before ([`Pulse::past`]). The number of the mark.
    fn mark(&self) -> u64 {
        let n = self.marks.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.tx.send(Event::Mark(n));
        n
    }

    /// [`Outlet::send`] with `inputs`, its own, held.
    fn queue(&self, inputs: &mut InputSender, msg: Msg) {
        let room = writable(inputs.socket());
        inputs.goes(&msg, Instant::now(), room);
        let _ = self.tx.send(Event::Write(msg));
    }
}

/// A session that finished the handshake, as the hub keeps it.
pub(crate) struct Joined {
    id: u64,
    name: String,
    /// Its Floe version.
    app: String,
    /// The connection is the client's input helper's (`Msg::Hello`).
    helper: bool,
    /// It proved to hold the key known for the client's input helper.
    proven: bool,
    /// See [`Member::stays`].
    stays: Arc<AtomicBool>,
    /// Where it comes from.
    ip: IpAddr,
    size: edge::Size,
    scale_pct: u16,
    monitors: layout::Monitors,
    out: Outlet,
    clip: Arc<ClipSlot>,
    motion: MotionTarget,
    /// It takes `Msg::Helper` (see [`Puncher::notes`]).
    notes: Arc<AtomicBool>,
    /// It takes `Msg::Late` (see [`Puncher::late`]).
    late: Arc<AtomicBool>,
    pulse: Arc<Mutex<Pulse>>,
    /// The connection, to end the session from the hub.
    socket: Hangup,
}

/// A socket that is shut down when dropped, unless taken with [`Hangup::keep`]:
/// a session whose [`Joined`] never reaches the hub (the run ended first) ends
/// instead of living on unseen.
pub(crate) struct Hangup(Option<TcpStream>);

impl Hangup {
    fn keep(mut self) -> TcpStream {
        self.0.take().expect("a Hangup is kept once")
    }
}

impl Drop for Hangup {
    fn drop(&mut self) {
        if let Some(s) = &self.0 {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// The clipboard offer (its seq, and it encoded, `None` until it is) a
/// session has yet to take: only the newest, so offers made while a slow
/// client takes one do not pile up.
#[derive(Default)]
pub(crate) struct ClipSlot(Mutex<Option<(u32, Option<ClipSender>)>>);

impl ClipSlot {
    /// Offer `seq`, to be encoded, takes the place of one not yet taken.
    fn expect(&self, seq: u32) {
        *lock(&self.0) = Some((seq, None));
    }

    /// Whether offer `seq` still waits here: no newer one took its place,
    /// and it was not dropped.
    fn expects(&self, seq: u32) -> bool {
        lock(&self.0).as_ref().is_some_and(|(s, _)| *s == seq)
    }

    /// Offer `seq` is encoded: wakes the session for it if it still waits.
    fn fill(&self, tx: &mpsc::Sender<Event>, seq: u32, offer: ClipSender) {
        match lock(&self.0).as_mut() {
            Some((s, encoded)) if *s == seq => *encoded = Some(offer),
            _ => return,
        }
        let _ = tx.send(Event::Clip);
    }

    /// The offer, once it is encoded.
    fn take(&self) -> Option<ClipSender> {
        let mut slot = lock(&self.0);
        if slot.as_ref().is_some_and(|(_, e)| e.is_some()) {
            return slot.take()?.1;
        }
        None
    }

    /// Drops offer `seq` if the session has yet to take it; returns
    /// whether it did.
    fn take_if(&self, seq: u32) -> bool {
        let mut slot = lock(&self.0);
        if slot.as_ref().is_some_and(|(s, _)| *s == seq) {
            *slot = None;
            return true;
        }
        false
    }
}

/// A client an offer waits for: its slot and its session.
type ClipTo = (Arc<ClipSlot>, mpsc::Sender<Event>);

/// Encodes offer `seq` for the clients `to` whose slot still expects it, with
/// its `age` for one that connected ([`clip::age`]).
fn encode_clip(to: &[ClipTo], seq: u32, formats: Arc<Formats>, age: Option<Duration>) {
    if !to.iter().any(|(slot, _)| slot.expects(seq)) {
        return;
    }
    let mut encoded = ClipSender::new();
    let mut formats = Arc::unwrap_or_clone(formats);
    if let Some(age) = age {
        clip::age::add(&mut formats, clip::age::OF_SERVER, age);
    }
    match encoded.offer(seq, formats) {
        Ok(()) => {
            for (slot, tx) in to {
                slot.fill(tx, seq, encoded.clone());
            }
        }
        Err(e) => {
            log!("clipboard {seq} not sent to the clients: {e}");
            for (slot, _) in to {
                slot.take_if(seq);
            }
        }
    }
}

/// Clipboard work that takes as long as the clipboard is large (copying,
/// encoding, hashing, decoding a picture): done in order on a thread of its
/// own, as the keys and buttons go through the hub and the sessions.
enum ClipJob {
    /// Encodes the offer, numbered `seq`, for the clients `to`, then puts it
    /// on the local clipboard as `here` says.
    Offer {
        seq: u32,
        to: Vec<ClipTo>,
        formats: Arc<Formats>,
        age: Option<Duration>,
        here: Option<Here>,
    },
    /// Encodes what the local clipboard holds, numbered `seq`, for the
    /// client `to` that connected, if it still is what the clients hold.
    Joined {
        seq: u32,
        to: Vec<ClipTo>,
        link: Weak<cliplink::ClipLink>,
        shown: Arc<cliplink::Shown>,
        age: Option<Duration>,
    },
    /// Empties the local clipboard if it still holds this offer.
    Clear(Weak<cliplink::ClipLink>, u32),
}

/// A client's offer to put on the local clipboard.
struct Here {
    link: Weak<cliplink::ClipLink>,
    /// The client's `seq` of it.
    seq: u32,
    /// Its turn there ([`cliplink::ClipLink::expect`]).
    turn: u64,
}

/// The [`ClipJob`]s waiting.
#[derive(Default)]
struct ClipWaiting {
    jobs: VecDeque<ClipJob>,
    /// The hub is gone: the thread ends once these are done.
    closed: bool,
}

impl ClipWaiting {
    /// The local clipboard changes: the offers waiting to go there do not
    /// any more, nor are they emptied. One neither to go there nor
    /// expected by a client goes, with its bytes.
    fn changed_here(&mut self) {
        self.jobs.retain_mut(|j| match j {
            ClipJob::Offer { seq, to, here, .. } => {
                *here = None;
                to.iter().any(|(slot, _)| slot.expects(*seq))
            }
            ClipJob::Joined { seq, to, .. } => to.iter().any(|(slot, _)| slot.expects(*seq)),
            ClipJob::Clear(..) => false,
        });
    }

    /// Adds `job` last.
    fn push(&mut self, job: ClipJob) {
        if let ClipJob::Offer {
            formats,
            here: Some(_),
            ..
        } = &job
        {
            // One of nothing but a file list puts nothing there.
            let puts = |m: &str| !m.eq_ignore_ascii_case(clip::files::MIME_FILES);
            if formats.iter().any(|(m, _)| puts(m)) {
                self.changed_here();
            }
        } else {
            // Those a newer one took the place of at every client.
            self.jobs.retain(|j| match j {
                ClipJob::Offer { seq, to, here, .. } => {
                    here.is_some() || to.iter().any(|(slot, _)| slot.expects(*seq))
                }
                ClipJob::Joined { seq, to, .. } => to.iter().any(|(slot, _)| slot.expects(*seq)),
                ClipJob::Clear(..) => true,
            });
        }
        self.jobs.push_back(job);
    }
}

/// The queue of the [`ClipJob`]s and the thread doing them, which ends once
/// this is dropped and the jobs waiting are done.
struct ClipJobs {
    queue: Arc<(Mutex<ClipWaiting>, Condvar)>,
    /// There is a thread; without one, the hub does each job at once.
    thread: bool,
}

impl ClipJobs {
    fn start() -> ClipJobs {
        let queue: Arc<(Mutex<ClipWaiting>, Condvar)> = Arc::default();
        let its = queue.clone();
        let spawned = thread::Builder::new()
            .name("clip-jobs".into())
            .spawn(move || {
                let (waiting, wake) = &*its;
                loop {
                    let job = {
                        let mut w = lock(waiting);
                        loop {
                            if let Some(j) = w.jobs.pop_front() {
                                break j;
                            }
                            if w.closed {
                                return;
                            }
                            w = wake.wait(w).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    ClipJobs::run(job);
                }
            });
        if let Err(e) = &spawned {
            log!("no thread for the clipboard: {e}; its work is done between the keys");
        }
        ClipJobs {
            queue,
            thread: spawned.is_ok(),
        }
    }

    /// Has `job` done after those before it.
    fn push(&self, job: ClipJob) {
        let (waiting, wake) = &*self.queue;
        lock(waiting).push(job);
        if self.thread {
            wake.notify_one();
            return;
        }
        loop {
            let Some(job) = lock(waiting).jobs.pop_front() else {
                return;
            };
            ClipJobs::run(job);
        }
    }

    /// The local clipboard changed ([`ClipWaiting::changed_here`]).
    fn changed_here(&self) {
        lock(&self.queue.0).changed_here();
    }

    fn run(job: ClipJob) {
        let (seq, to, formats, age, here) = match job {
            ClipJob::Offer {
                seq,
                to,
                formats,
                age,
                here,
            } => (seq, to, formats, age, here),
            ClipJob::Joined {
                seq,
                to,
                link,
                shown,
                age,
            } => {
                if link.upgrade().is_some_and(|l| l.still_shared(&shown)) {
                    encode_clip(&to, seq, shown.formats.clone(), age);
                } else {
                    for (slot, _) in &to {
                        slot.take_if(seq);
                    }
                }
                return;
            }
            ClipJob::Clear(link, seq) => {
                if let Some(link) = link.upgrade() {
                    link.clear(seq);
                }
                return;
            }
        };
        let Some(here) = here else {
            return encode_clip(&to, seq, formats, age);
        };
        if !to.is_empty() {
            encode_clip(&to, seq, formats.clone(), age);
        }
        if let Some(link) = here.link.upgrade() {
            link.offer(here.turn, here.seq, formats);
        }
    }
}

impl Drop for ClipJobs {
    fn drop(&mut self) {
        lock(&self.queue.0).closed = true;
        self.queue.1.notify_one();
    }
}

/// What the input capture needs.
pub(crate) struct CaptureParams {
    pub engine: engine::Engine,
    pub motion: MotionOut,
    pub events: mpsc::Sender<Event>,
    /// Where files dragged over from a client to the server go: the capture
    /// starts the drop there and lets its button go, and a test stands in
    /// for it.
    pub sink: SinkSlot,
    /// Tells the hub when the capture is over: kept until then.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub end: CaptureEnd,
    /// The desktop may ask the user again for this one: a client connected
    /// since the last start, or the last capture ran for [`CAPTURE_STEADY`].
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub may_ask: bool,
    /// The file drag the engine carries, for a test to report a drag on.
    #[cfg(test)]
    pub drag: Arc<drag::DragState>,
}

/// Tells the hub that a capture is over as it is dropped, so also when the
/// capture's thread panics. The hub ignores it for a capture it stopped or
/// that never started.
pub(crate) struct CaptureEnd {
    run: u64,
    events: mpsc::Sender<Event>,
    why: Option<ServerError>,
}

impl CaptureEnd {
    /// Why the capture ends.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn because(&mut self, why: ServerError) {
        self.why = Some(why);
    }
}

impl Drop for CaptureEnd {
    fn drop(&mut self) {
        let why = self
            .why
            .take()
            .unwrap_or_else(|| ServerError::Capture("the capture thread ended".into()));
        let _ = self.events.send(Event::CaptureEnded(self.run, why));
    }
}

/// How long after a capture failed it is started again, by the tries before;
/// after the last one only a client connecting starts it.
const CAPTURE_RETRY: [Duration; 8] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(30),
    Duration::from_secs(30),
    Duration::from_secs(30),
];
/// A capture that ran this long counts as working: the tries start over.
const CAPTURE_STEADY: Duration = Duration::from_secs(60);
/// How long after a [`ServerError::CaptureHeld`] a client connecting does not
/// start the capture, which may ask the user again: four times as long after
/// each one in a row, up to [`CAPTURE_ASK_MAX`].
const CAPTURE_ASK: Duration = Duration::from_secs(30);
const CAPTURE_ASK_MAX: Duration = Duration::from_secs(3600);

/// The [`ServerError::CaptureHeld`] of a capture whose dialog is up, until
/// [`Event::CaptureAnswered`].
pub(crate) const CAPTURE_ASKING: &str =
    "waiting for the desktop to allow it: accept the dialog it shows";

/// When to start a capture again that ended on its own or could not start.
#[derive(Debug, Default)]
struct Recovery {
    /// What the status shows while there is no capture.
    down: Option<String>,
    /// When the capture is started again.
    next: Option<Instant>,
    /// Until when a client connecting does not start it.
    ask_after: Option<Instant>,
    /// Failures and holds in a row.
    tries: usize,
    held: u32,
    /// Since when the capture runs.
    started: Option<Instant>,
    /// The next start may ask the user ([`CaptureParams::may_ask`]).
    may_ask: bool,
    /// The dialog is up ([`CAPTURE_ASKING`]).
    asking: bool,
    /// The user was asked and the answer is in: a hold now is that answer,
    /// not one more.
    answered: bool,
}

impl Recovery {
    fn started(&mut self, now: Instant) {
        self.down = None;
        self.next = None;
        self.ask_after = None;
        self.held = 0;
        self.answered = false;
        self.started = Some(now);
    }

    /// The capture was stopped, as no client needs it.
    fn stopped(&mut self) {
        self.started = None;
    }

    /// The capture ended, or did not start, for `why`.
    fn failed(&mut self, why: &ServerError, now: Instant) {
        let answered = std::mem::take(&mut self.answered);
        if let Some(t) = self.started.take()
            && now.saturating_duration_since(t) >= CAPTURE_STEADY
        {
            self.tries = 0;
            self.may_ask = true;
        }
        self.down = Some(why.to_string());
        if let ServerError::CaptureHeld(held) = why {
            self.next = None;
            // Clients that connect while one dialog is up are no more of them.
            let up = std::mem::replace(&mut self.asking, held == CAPTURE_ASKING);
            if !answered && !(up && self.asking) {
                self.held = self.held.saturating_add(1);
                self.hold(now);
            }
        } else {
            self.next = CAPTURE_RETRY.get(self.tries).map(|d| now + *d);
            self.tries += 1;
            self.ask_after = None;
        }
    }

    /// No client connecting starts the capture for a while from now on.
    fn hold(&mut self, now: Instant) {
        let wait = CAPTURE_ASK.saturating_mul(4u32.saturating_pow(self.held.saturating_sub(1)));
        self.ask_after = Some(now + wait.min(CAPTURE_ASK_MAX));
    }

    /// A client of the layout connected: starts the capture now, unless it
    /// runs or that may ask the user again too soon.
    fn joined(&mut self, now: Instant) {
        if self.down.is_none() {
            self.may_ask = true;
        } else if self.ask_after.is_none_or(|t| now >= t) {
            self.next = Some(now);
            self.may_ask = true;
            self.answered = false;
        }
    }

    /// The user answered, or did not in time: the capture is started to see
    /// what came of it, and the wait for the next time counts from here.
    fn answered(&mut self, now: Instant) {
        self.asking = false;
        if self.down.is_some() {
            self.next = Some(now);
            self.answered = true;
            self.hold(now);
        }
    }

    /// Whether to start the capture now, when a client needs one.
    fn due(&self, now: Instant) -> bool {
        self.down.is_none() || self.next.is_some_and(|t| now >= t)
    }
}

/// The drop on the server of a file drag that came over from a client, as
/// the hub tells it about the drag's copy (the server's drag sink).
pub(crate) trait SinkFiles: Send + Sync {
    /// Copy `id` is in; `paths` are its top-level items, the sink's to
    /// remove from now on.
    fn files(&self, id: u64, paths: Vec<PathBuf>);
    /// Copy `id` is coming in: `f` is its [`clip::files::Finished::Receiving`],
    /// told as it starts (with what it holds) and as parts come. A sink
    /// that streams drops the copy before it is in with this.
    fn coming(&self, f: clip::files::Finished);
    /// Copy `id` is not coming.
    fn cancel(&self, id: u64);
}

/// The sink, while the server has one.
pub(crate) type SinkSlot = Arc<Mutex<Option<Arc<dyn sink::ServerSink>>>>;

/// A running input capture. `stop` returns once local input is no longer
/// captured, or soon when a desktop portal does not answer.
pub(crate) trait Capture {
    /// Has it stop, without waiting. Followed by [`Capture::stop`].
    fn ask_to_stop(&self) {}
    /// Whether [`Capture::stop`] would return soon, after
    /// [`Capture::ask_to_stop`].
    fn stopped(&self) -> bool {
        true
    }
    fn stop(self: Box<Self>);
}

/// Has a thread asked to stop: `ask` again, a little apart, until it says
/// the thread was told, `ended` that it is over, or `within` ran out. Whether
/// the thread is over or will be: only then may it be waited for.
#[cfg(any(windows, test))]
fn ask_until(ask: impl Fn() -> bool, ended: impl Fn() -> bool, within: Duration) -> bool {
    let until = Instant::now() + within;
    loop {
        if ended() || ask() {
            return true;
        }
        if Instant::now() >= until {
            return ended();
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Motion sender of one session, with a peer address that can be updated from
/// another thread.
pub(crate) struct MotionTarget {
    sender: MotionSender,
    peer: Arc<PeerSlot>,
    /// The client takes positions with fractions, as its keepalives say
    /// (see [`punch_loop`]).
    fine: Arc<AtomicBool>,
    /// The client takes `Msg::ButtonAt` and the datagrams of a stroke, as
    /// its keepalives say.
    strokes: Arc<AtomicBool>,
    /// The socket `sender` sends on, to see whether a send would wait.
    socket: UdpSocket,
    /// Takes the socket for one whose send buffer is full, for tests.
    #[cfg(test)]
    full: bool,
}

impl MotionTarget {
    /// Sends the position of `q`, with its fractions to a client that takes
    /// them, and with those of the stroke before it, `trail`, if it is one
    /// of a stroke.
    fn send(&mut self, q: &Queued, trail: &[Spot]) -> io::Result<()> {
        let form = if q.held {
            Form::Stroke(q.count, trail)
        } else if self.fine.load(Ordering::Relaxed) {
            Form::Fine
        } else {
            Form::Whole
        };
        let at = Spot {
            x: q.at.0,
            y: q.at.1,
            frac: q.frac,
        };
        self.sender.send_as(q.index, at, form)
    }
}

/// What a capture needs of the session it sends to without waiting for a
/// send to end, which holds the sessions.
#[derive(Clone)]
struct Line {
    /// As in [`MotionTarget`].
    fine: Arc<AtomicBool>,
    /// As in [`MotionTarget`].
    strokes: Arc<AtomicBool>,
    /// The number of its next position ([`MotionSender::numbers`]).
    next: Arc<AtomicU64>,
}

#[derive(Default)]
struct Sessions {
    /// Held while one of them sends.
    targets: Mutex<HashMap<u64, MotionTarget>>,
    /// Held only to look one up.
    lines: Mutex<HashMap<u64, Line>>,
    /// Held for a moment only, though a message may be sent meanwhile
    /// ([`Outlet`]).
    desk: Mutex<Desk>,
    /// Messages of the capture ([`MotionOut::put`]) the hub has yet to pass
    /// on.
    behind: AtomicUsize,
    /// A session and another that hears each of its positions with a button
    /// held too ([`Hub::helps_drag`]).
    along: Mutex<Option<(u64, u64)>>,
    /// Where the cursor is at the client it is on while a button is held
    /// there, else where the last one went up.
    at: Mutex<(i32, i32)>,
}

/// How often [`Sessions::send_now`] found another thread at what it takes, in
/// all the tests that run.
#[cfg(test)]
static HELD: AtomicUsize = AtomicUsize::new(0);

/// Where the keys, buttons and wheel turns go, for the capture to send them
/// itself: through the hub, two threads have to wake before one goes out.
#[derive(Default)]
struct Desk {
    /// The session the hub passes the capture's messages on to.
    open: Option<Open>,
    /// What the sessions were sent down. Whoever sends a key or a button, or
    /// tells a client of those, does with this held: a client is not told of
    /// what was down before the last of them.
    pressed: Vec<Pressed>,
    /// What is still down here but was let go of on the client named, as its
    /// user's Floe was not to be told of it ([`Desk::withholds`]): nothing of
    /// it goes there until it is up here.
    dead: Vec<(String, Press)>,
    /// The sessions, users' Floes, that hear of no key pressed now: they have
    /// the input for a drag of files, and the input helper does not say that
    /// it may be theirs ([`Hub::mutes`]).
    mute: Vec<u64>,
    /// The input helpers that said that another window is in front, and of
    /// which client, which the hub did not get to yet: its user's Floe hears
    /// of no key pressed now either.
    other: Vec<(u64, String)>,
    /// The input helpers that proved themselves and have yet to say what is in
    /// front, of which client, and since when: what is typed for its user's
    /// Floe waits for that ([`Hub::awaits_word`]).
    asked: Vec<(u64, String, Instant)>,
    /// The sessions there that are users' Floes.
    users: Vec<u64>,
    /// A user's Floe whose client's input helper hears of each button from the
    /// hub ([`Hub::helps_drag`]).
    helped_drag: Option<u64>,
    /// The buttons an input helper was told of as let go of
    /// ([`HelperNote::HoldsButton`]) and did not answer for yet.
    unheard: Vec<Unheard>,
}

/// An input helper looks at what it is told is up this long after it heard,
/// and somewhat more (`client::winmap::Taken`).
const LOOKED: Duration = Duration::from_millis(400);

/// How long after it was told an input helper that answers looked for sure.
const LOOKS_BY: Duration = Duration::from_millis(600);

/// A button input helper `helper` of client `name` was told is up. It looks at
/// that a moment later, and one that hangs only as it gets on: pressed anew on
/// the user's Floe by then, it would be let go of ([`Desk::presses_anew`]).
struct Unheard {
    name: String,
    helper: u64,
    button: u8,
    at: Instant,
    /// It answered since.
    heard: bool,
}

struct Open {
    id: u64,
    /// The client.
    name: String,
    out: Outlet,
}

impl Desk {
    /// Input helper `m` was just told that `presses` are up there.
    fn told_up(&mut self, m: &Member, presses: &[Press]) {
        // An older one lets go of what it is told is down.
        if !m.helper || !m.late.load(Ordering::Acquire) {
            return;
        }
        for press in presses {
            if let Press::Button(button) = *press {
                (self.unheard).retain(|u| u.helper != m.id || u.button != button);
                self.unheard.push(Unheard {
                    name: m.name.clone(),
                    helper: m.id,
                    button,
                    at: Instant::now(),
                    heard: false,
                });
            }
        }
    }

    /// The input helper that is yet to look whether the button `msg` presses on
    /// session `id`, its client's user's Floe, was let go of before.
    fn presses_anew(&self, id: u64, name: &str, msg: &Msg) -> Option<(u64, Press)> {
        if self.unheard.is_empty() {
            return None;
        }
        let Some((press @ Press::Button(button), true)) = Press::of(msg) else {
            return None;
        };
        let its = |u: &&Unheard| {
            let yet = !u.heard || u.at.elapsed() < LOOKED;
            yet && u.button == button && u.helper != id && u.name.eq_ignore_ascii_case(name)
        };
        self.unheard.iter().find(its).map(|u| (u.helper, press))
    }

    /// What session `id`, of client `name`, was sent down.
    fn of(&mut self, id: u64, name: &str) -> &mut Pressed {
        let i = match self.pressed.iter().position(|p| p.session == id) {
            Some(i) => i,
            None => {
                self.pressed.push(Pressed {
                    session: id,
                    name: name.to_owned(),
                    sent: 0,
                    known: 0,
                    ..Pressed::default()
                });
                self.pressed.len() - 1
            }
        };
        &mut self.pressed[i]
    }

    /// Whether `id` is the user's Floe of client `name`, and the input helper
    /// there just said that another window is in front.
    fn says_other(&self, id: u64, name: &str) -> bool {
        let of = |(_, n): &(u64, String)| n.eq_ignore_ascii_case(name);
        self.other.iter().any(of) && self.users.contains(&id)
    }

    /// The input helper `id` of client `name` proved itself.
    fn asks(&mut self, id: u64, name: &str) {
        (self.asked).retain(|a| a.0 != id && a.2.elapsed() < first_word(&a.1));
        self.asked.push((id, name.to_owned(), Instant::now()));
    }

    /// Until when what is typed for session `id` of client `name` waits for
    /// the first word of an input helper there, if it does.
    fn waits_until(&self, id: u64, name: &str) -> Option<Instant> {
        let of = |a: &&(u64, String, Instant)| a.1.eq_ignore_ascii_case(name);
        let until = (self.asked.iter().filter(of))
            .map(|a| a.2 + first_word(name))
            .max();
        until.filter(|&t| self.users.contains(&id) && Instant::now() < t)
    }

    /// Whether session `id` has `press` down, as it was told.
    fn has_down(&self, id: u64, press: Press) -> bool {
        let down = |&(p, down, _): &(Press, bool, u64)| p == press && down;
        let its = |p: &&Pressed| p.session == id;
        (self.pressed.iter().filter(its)).any(|p| p.presses.iter().any(down))
    }

    /// Whether `msg`, for session `id` of client `name`, does not go there
    /// ([`Desk::dead`], [`Desk::mute`], [`Desk::other`]).
    fn drops(&mut self, id: Option<u64>, name: &str, msg: &Msg) -> bool {
        if matches!(msg, Msg::Leave | Msg::Turn { mine: false }) {
            self.dead.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        }
        let Some((press, down)) = Press::of(msg) else {
            return false;
        };
        let same = |(n, p): &(String, Press)| *p == press && n.eq_ignore_ascii_case(name);
        let Some(i) = self.dead.iter().position(same) else {
            // Escape calls the drag off, and tells of nothing that is typed.
            let mutes = down
                && matches!(press, Press::Key(code) if code != KEY_ESC)
                && id.is_some_and(|id| {
                    (self.mute.contains(&id) || self.says_other(id, name))
                        && !self.has_down(id, press)
                });
            if mutes {
                self.dead.push((name.to_owned(), press));
            }
            return mutes;
        };
        if !down {
            self.dead.swap_remove(i);
        }
        true
    }

    /// The input of client `name` goes to its user's Floe, or is about to:
    /// what that is not to be told of is not for it. That is each key but one
    /// pressed while only the user's own windows were in front there, by what
    /// `front` says; a key pressed on a UAC prompt may be one of a password.
    /// The input helper that has it, if it is there still (`helper`), lets go
    /// of it. One that is gone does not, and the next one lets go of all that
    /// one held or of nothing: of all, then. What a 0.4.x one is to look at
    /// (see [`Hub::tell_left`]) is returned, and what a newer one, which may be
    /// gone before it gets to that, was told to let go of.
    fn withholds<'a>(
        &mut self,
        name: &str,
        front: Option<&Front>,
        helper: impl Fn(u64) -> Option<&'a Member>,
        said: impl Fn(u64) -> Option<Vouched>,
    ) -> (Vec<Press>, Vec<(u64, Press)>) {
        let (mut left, mut told) = (Vec::new(), Vec::new());
        for p in &mut self.pressed {
            if p.user || !p.name.eq_ignore_ascii_case(name) {
                continue;
            }
            // One that is up again, pressed after it was told what is in
            // front, goes there with the others or not at all.
            let goes = p.goes_to_user(front, said(p.session));
            let unsure = |press: &Press, down: bool| {
                let past = |at: &Instant| front.is_none_or(|f| f.is_past(*at));
                let key = matches!(press, Press::Key(_)) && !p.users.contains(press);
                !goes && !down && key && p.began.get(press).is_none_or(past)
            };
            let users: BTreeSet<Press> = (p.presses.iter())
                .filter(|(press, down, _)| p.is_users(press, front) && !unsure(press, *down))
                .map(|q| q.0)
                .collect();
            let theirs = |press: &Press| users.contains(press);
            if p.presses.iter().all(|(press, ..)| theirs(press)) {
                continue;
            }
            let helper = helper(p.session);
            let gone = helper.is_none();
            let (kept, held): (Vec<_>, Vec<_>) = std::mem::take(&mut p.presses)
                .into_iter()
                .partition(|(press, ..)| !gone && theirs(press));
            p.presses = kept;
            let of_held = |w: &Waits| {
                let press = Press::Key(w.press.code);
                w.press.button.is_none() && held.iter().any(|h| h.0 == press)
            };
            if gone || p.waiting.iter().any(of_held) {
                p.waiting.clear();
            }
            for (press, down, _) in held {
                if down {
                    self.dead.push((name.to_owned(), press));
                }
                let (Some(m), Press::Key(code)) = (helper, press) else {
                    left.push(press);
                    continue;
                };
                if m.late.load(Ordering::Acquire) {
                    m.out.send(Msg::Helper(HelperNote::LetGo { code }));
                    told.push((m.id, press));
                } else {
                    if down {
                        m.out.send(Msg::Key { code, down: false });
                    }
                    // One that hangs may leave that out.
                    left.push(press);
                }
            }
        }
        (left, told)
    }
}

impl Sessions {
    fn insert(&self, id: u64, t: MotionTarget) {
        let line = Line {
            fine: t.fine.clone(),
            strokes: t.strokes.clone(),
            next: t.sender.numbers(),
        };
        lock(&self.lines).insert(id, line);
        lock(&self.targets).insert(id, t);
    }

    /// Sends `msg` to session `id` right away, without the hub: a key, a
    /// button or a wheel turn, once the hub passed on all that the capture
    /// sent before, and unless that would wait for another thread. Else gives
    /// it back.
    /// The cursor is at `at`, if that is known.
    fn send_now(&self, id: u64, msg: Msg, at: Option<(i32, i32)>) -> Result<(), Msg> {
        if !is_counted(&msg) || self.behind.load(Ordering::Acquire) != 0 {
            return Err(msg);
        }
        let Some(mut desk) = try_lock(&self.desk) else {
            #[cfg(test)]
            HELD.fetch_add(1, Ordering::Relaxed);
            return Err(msg);
        };
        // The hub tells its helper first, and has what waits for a word of that.
        let of = desk.open.as_ref().filter(|o| o.id == id);
        if of.is_some_and(|o| {
            desk.presses_anew(id, &o.name, &msg).is_some()
                || desk.waits_until(id, &o.name).is_some()
                || desk.helped_drag == Some(id) && !matches!(msg, Msg::Key { .. })
                || matches!(msg, Msg::Key { .. })
                    && (desk.mute.contains(&id) || desk.says_other(id, &o.name))
        }) {
            return Err(msg);
        }
        let Desk { open, .. } = &mut *desk;
        let Some(open) = open.take_if(|o| o.id == id) else {
            return Err(msg);
        };
        let sent = match try_lock(&open.out.inputs) {
            Some(_) if desk.drops(Some(id), &open.name, &msg) => Ok(()),
            Some(mut inputs) => {
                desk.of(id, &open.name).takes(&msg, at);
                open.out.queue(&mut inputs, msg);
                Ok(())
            }
            None => {
                #[cfg(test)]
                HELD.fetch_add(1, Ordering::Relaxed);
                Err(msg)
            }
        };
        desk.open = Some(open);
        sent
    }

    /// What session `id` was sent and is not known to have put in goes in
    /// nowhere any more.
    fn spoils(&self, id: u64) {
        for p in &mut lock(&self.desk).pressed {
            if p.session == id {
                p.waiting.clear();
            }
        }
    }

    /// What session `id`, which is gone, had yet to put in, and what comes
    /// until the next input helper is there, is that one's alone
    /// ([`Pressed::for_next`]).
    fn for_next(&self, id: u64) {
        for p in &mut lock(&self.desk).pressed {
            if p.session == id && p.keeps {
                (p.keeps, p.for_next) = (false, true);
            }
        }
    }

    /// A drag of files is on at session `id`, of client `on`, or over there
    /// if that is none ([`Pressed::dragging`]). How many it was sent so far.
    fn drags(&self, id: u64, on: Option<&str>) -> u64 {
        let mut desk = lock(&self.desk);
        let p = match on {
            Some(name) => Some(desk.of(id, name)),
            None => desk.pressed.iter_mut().find(|p| p.session == id),
        };
        p.map_or(0, |p| {
            p.dragging = on.is_some();
            // The button went there before the drag was known to.
            if p.dragging && p.button() {
                p.doubted = p.sent;
            }
            p.sent
        })
    }

    /// Sends the position of `q` to the session that hears those of its
    /// session too, if one does and that does not wait: the next one makes up
    /// for it.
    fn send_along(&self, targets: &mut HashMap<u64, MotionTarget>, q: &Queued) {
        let along = lock(&self.along).filter(|&(of, _)| q.down && of == q.id);
        let Some(t) = along.and_then(|(_, to)| targets.get_mut(&to)) else {
            return;
        };
        if t.peer.changed.load(Ordering::Acquire) {
            let Some(addr) = try_lock(&t.peer.addr) else {
                return;
            };
            t.peer.changed.store(false, Ordering::Release);
            t.sender.set_peer(*addr);
        }
        if writable(&t.socket) {
            let index = t.sender.numbers().fetch_add(1, Ordering::Relaxed);
            let _ = t.send(
                &Queued {
                    index,
                    held: false,
                    ..*q
                },
                &[],
            );
        }
    }

    /// The next input helper is waited for in place of session `id`, or not
    /// any more ([`Pressed::held`]).
    fn waits_for_next(&self, id: u64, waits: bool) {
        for p in &mut lock(&self.desk).pressed {
            if p.session == id {
                p.held = match waits {
                    true => p.held.or_else(|| Some(Instant::now())),
                    false => None,
                };
            }
        }
    }

    /// Sends session `id` a motion with [`proto::MOTION_PROBE`].
    fn probe(&self, id: u64) {
        if let Some(t) = lock(&self.targets).get_mut(&id) {
            if t.peer.changed.swap(false, Ordering::AcqRel) {
                let addr = *lock(&t.peer.addr);
                t.sender.set_peer(addr);
            }
            let _ = t.sender.send(proto::MOTION_PROBE, proto::MOTION_PROBE);
        }
    }

    /// What is typed for client `name` is kept for its user's Floe from now on
    /// or not ([`Pressed::keeps`]); what was typed before is not for it, nor
    /// how much that was: the input helper counts anew. The next helper may
    /// have that still while nothing is for the user's Floe.
    fn keeps(&self, name: &str, keeps: bool) {
        let desk = &mut *lock(&self.desk);
        for p in &mut desk.pressed {
            if p.name.eq_ignore_ascii_case(name) && !p.for_next {
                if keeps {
                    p.waiting.clear();
                }
                let again = keeps && !p.keeps;
                p.keeps = keeps && p.word.is_some();
                if let Some(open) = desk.open.as_ref().filter(|o| o.id == p.session)
                    && again
                    && p.keeps
                {
                    p.counts_anew(proto::random_word().ok(), &open.out);
                    p.worded = Some(open.out.mark());
                }
            }
        }
    }

    fn remove(&self, id: u64) {
        lock(&self.lines).remove(&id);
        lock(&self.targets).remove(&id);
    }
}

type Motions = Arc<Sessions>;

/// How far back the datagrams of a stroke go, for the positions of those lost
/// before them.
#[derive(Clone, Copy)]
struct Reach {
    /// Positions this much older than the datagram's own.
    span: Duration,
    /// At least this many, however old: a slow mouse sends few in `span`.
    least: usize,
    /// At most this many: a mouse that reports 8000 times a second would
    /// fill a wireless network with more.
    most: usize,
}

/// See [`Reach`]. Measured on strokes of 1000 positions a second with 5 % of
/// the datagrams lost in runs of 16 on average: 99 % of the positions came
/// with 16 ms, 99.6 % with 32 ms and all with 64 ms, in packets of 184 bytes.
/// A count of positions that grows once the client tells of a loss, and
/// shrinks again, brought 98.9 % in packets of 110 bytes: the first loss of a
/// run comes before it can be told.
const REACH: Reach = Reach {
    span: Duration::from_millis(64),
    least: 16,
    most: 64,
};

/// The most positions of a stroke kept to send again. A button that goes up
/// takes all of them along, for the end of the stroke.
const TRAIL_MOST: usize = 256;

/// So few positions [`MotionOut::flush_newest`] sends one by one: no backlog,
/// only a caller that took long over them.
const FEW: usize = 8;

/// How far back the trail of a [`MotionOut::flush_newest`] goes, which sends
/// one datagram where [`REACH`] is meant for one each position: past the last
/// one, should that be lost ([`MotionOut::fills_a_trail`]).
const ALL: Reach = Reach {
    least: TRAIL_MOST,
    most: TRAIL_MOST,
    ..REACH
};

/// So many positions kept are sent at once: half a trail, less the re-sends of
/// the one before, which are in the trail too.
const TRAIL_HALF: usize = TRAIL_MOST / 2 - RESEND_AFTER.len();

/// Once the cursor on a client stops, its last position goes out again this
/// long after the last move, each time. Motion goes over UDP and a position
/// lost on the way is only made up for by the next one, so without these the
/// cursor would rest short of where it was put until the mouse moves again.
/// The last ones are for a network gone for a moment (a wireless one that
/// changes its channel or access point). Positions are absolute: one that
/// arrives twice changes nothing. The first is later than the next move of a
/// 500 Hz mouse, 2 ms on, which would else find the thread sending it; it
/// goes sooner where no move comes meanwhile ([`first_again`]).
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

/// The first of them goes this long after the last move at the earliest: a
/// position that was lost is then less than a millisecond late.
const RESEND_SOON: Duration = Duration::from_micros(800);

/// How long after a move that came `gap` after the one before it goes out
/// again first. That soon where the next one comes later than
/// [`RESEND_AFTER`] says (a mouse of 125 Hz, a move after a pause): each goes
/// out again anyway. Not where moves come closer: the thread would wake for
/// them more often.
fn first_again(gap: Duration) -> Duration {
    if gap >= RESEND_AFTER[0] {
        RESEND_SOON
    } else {
        RESEND_AFTER[0]
    }
}

/// The re-sends this long after the last move or later may come a tick of
/// the default timer late: the 1 ms one is not held for them.
const RESEND_COARSE: Duration = Duration::from_millis(100);

/// Motion sender for the capture, with a thread of its own.
///
/// By default [`MotionOut::send`], called from a low-level hook or event
/// tap, sends the position, to the session [`MotionOut::select`] chose, on
/// the calling thread when that cannot wait: no older position waits for the
/// thread or is being sent by it, no other thread holds the sessions or the
/// peer address, and the socket has room for the datagram. Else it hands
/// the position to the thread, which sends it, so the hook never waits on
/// the socket. When positions come faster than they go out, they wait in
/// order, up to [`QUEUE_MAX`]: a client puts in every position of a stroke
/// drawn with a button held, and one dropped there is a straight line.
///
/// A capture that reads its input in a loop of its own (X11, wlroots, the
/// portal) calls [`MotionOut::set_direct`] instead: then `send` keeps the
/// positions, the newest [`QUEUE_MAX`], and [`MotionOut::flush`], called
/// once the input read so far is handled, sends them in order on the
/// calling thread, as soon as the moves are read and without waking another
/// thread for every move. It hands them to the thread too where they would
/// have to wait: the buttons and keys are read by the same loop.
///
/// Either way, when positions stop, the thread sends the last one again at
/// [`RESEND_AFTER`], unless a session is selected first; after that it waits
/// without a timeout.
///
/// A position goes with its fractions of a pixel to a client that takes
/// them. To one that does not, a position in the pixel of the one before,
/// only its fractions changed, does not go at all.
///
/// While a button is held on a client that takes it, each position takes
/// those just before it along ([`REACH`]), and the button messages say where
/// the cursor was ([`MotionOut::place`]): the client then draws the stroke
/// as it was made though datagrams are lost, or come after the button.
pub(crate) struct MotionOut {
    shared: Arc<MotionShared>,
    targets: Motions,
    status: Arc<Status>,
    current: Option<u64>,
    /// Sends from the calling thread (see [`MotionOut::set_direct`]).
    direct: bool,
    /// Positions for [`MotionOut::flush`] (session, position, fractions),
    /// oldest first, at most [`QUEUE_MAX`].
    held: VecDeque<(u64, (i32, i32), Frac)>,
    /// Positions of a stroke dropped from `held` to make room: not sent
    /// themselves, but in the trail of those after them.
    over: VecDeque<((i32, i32), Frac)>,
    /// The last position taken for the selected session.
    last: Option<((i32, i32), Frac)>,
    /// Where the cursor is on the selected session's client: where it
    /// entered, or was moved since.
    spot: Option<Spot>,
    /// The selected session, `None` when it is gone.
    line: Option<Line>,
    /// Kept from position to position.
    trail: Vec<Spot>,
    thread: Option<thread::JoinHandle<()>>,
}

struct PeerSlot {
    changed: AtomicBool,
    addr: Mutex<SocketAddr>,
}

/// A position for session `id`, queued while selection `selection` held.
#[derive(Clone, Copy)]
struct Queued {
    id: u64,
    /// Its number in the session, taken as it is queued.
    index: u64,
    /// A button is held on the client.
    down: bool,
    /// One is, and the client takes strokes.
    held: bool,
    /// [`Pending::count`] as it was made.
    count: u8,
    at: (i32, i32),
    frac: Frac,
    selection: u64,
    /// The only one sent of a [`MotionOut::flush_newest`]: all the others are
    /// in its trail ([`ALL`]), also when it has to wait for the thread.
    newest: bool,
}

/// Most positions waiting for the sending thread. It sends one in a few
/// microseconds; this many wait only once it was kept from running for
/// tens of milliseconds, and then the oldest go first. Also the most a
/// direct sender keeps until its flush.
const QUEUE_MAX: usize = 64;

#[derive(Default)]
struct Pending {
    /// Positions not sent yet, oldest first, at most [`QUEUE_MAX`].
    queue: VecDeque<Queued>,
    /// Counts [`MotionOut::select`] calls. A position queued under an older
    /// one is not sent again: the cursor entered or left a screen since, and
    /// a position from before that must not follow the Enter.
    selection: u64,
    /// The last position sent, when it went out first, and how many times it
    /// went out again.
    last: Option<(Queued, Instant, usize)>,
    /// When the last one went out, also once `last` is over, and how long
    /// after it goes out again first.
    went: Option<Instant>,
    first: Duration,
    /// The selected session, `None` when it is gone.
    line: Option<Line>,
    /// The buttons held on its client, bit `n`: button `n`.
    buttons: u32,
    /// How many buttons went down or up, up to [`proto::BUTTON_COUNTS`] and
    /// from 0 again.
    count: u8,
    /// The positions since a button went down, sent or not, re-sends too:
    /// their number, when they were made, `count` then and where, oldest
    /// first, at most [`TRAIL_MOST`].
    trail: VecDeque<(u64, Instant, u8, Spot)>,
    /// The thread sends a position with `pending` let go: one sent by the
    /// capture's thread meanwhile would go out before it.
    sending: bool,
    /// The thread waits without a timeout.
    idle: bool,
    /// The thread waits for a re-send due then. A position sent directly
    /// wakes it only when its own first re-send is due before (see
    /// [`Pending::sleeps_past`]): else it looks at `last` again when it wakes.
    until: Option<Instant>,
    /// The last position whose first re-send the thread saw to, and when it
    /// first did: to wait for it, or to send it when that was due by then.
    #[cfg(test)]
    seen: Option<((i32, i32), Instant)>,
    stop: bool,
}

impl Pending {
    /// Whether the thread has to be woken for the first re-send of a
    /// position sent at `sent`.
    fn sleeps_past(&self, sent: Instant) -> bool {
        self.idle || self.until.is_some_and(|at| at > sent + self.first)
    }

    /// `q` went out at `at`.
    fn went(&mut self, q: Queued, at: Instant) {
        let before = self.went.replace(at);
        let gap = before.map_or(RESEND_AFTER[0], |b| at.saturating_duration_since(b));
        self.first = first_again(gap);
        self.last = Some((q, at, 0));
    }

    /// How long after the last one its re-send `n` is due.
    fn after(&self, n: usize) -> Duration {
        if n == 0 { self.first } else { RESEND_AFTER[n] }
    }

    /// Numbers a position made at `made` for session `id` and, during a
    /// stroke, keeps it for the trail of the next ones.
    fn number(&mut self, id: u64, at: (i32, i32), frac: Frac, made: Instant) -> Queued {
        let mut q = Queued {
            id,
            index: 0,
            down: false,
            held: false,
            count: self.count,
            at,
            frac,
            selection: self.selection,
            newest: false,
        };
        let Some(line) = &self.line else {
            return q;
        };
        q.index = line.next.fetch_add(1, Ordering::Relaxed);
        q.down = self.buttons != 0;
        q.held = q.down && line.strokes.load(Ordering::Relaxed);
        if q.held {
            if !line.fine.load(Ordering::Relaxed) {
                q.frac = (0, 0);
            }
            if self.trail.len() == TRAIL_MOST {
                self.trail.pop_front();
            }
            let spot = Spot {
                x: at.0,
                y: at.1,
                frac: q.frac,
            };
            self.trail.push_back((q.index, made, q.count, spot));
        }
        q
    }

    /// Whether the client takes strokes.
    fn strokes(&self) -> bool {
        let line = self.line.as_ref();
        line.is_some_and(|l| l.strokes.load(Ordering::Relaxed))
    }

    /// The positions of the stroke numbered just before `index`, oldest
    /// first, into `out`: all of them, or with `near` those as far as the
    /// reach goes and made at that count of buttons.
    fn before(&self, index: u64, near: Option<(Reach, u8)>, out: &mut Vec<Spot>) {
        out.clear();
        let end = self.trail.partition_point(|(i, ..)| *i < index);
        let made = self.trail.get(end).map(|(_, made, ..)| *made);
        for (i, at, count, spot) in self.trail.range(..end).rev() {
            let near = near.zip(made).is_none_or(|((r, of), made)| {
                *count == of
                    && (out.len() < r.least
                        || out.len() < r.most && made.saturating_duration_since(*at) <= r.span)
            });
            if *i + 1 + out.len() as u64 != index || !near {
                break;
            }
            out.push(*spot);
        }
        out.reverse();
    }

    /// [`Pending::before`] for the datagram of `q`: none outside a stroke.
    fn trail_of(&self, q: &Queued, out: &mut Vec<Spot>) {
        out.clear();
        if q.held {
            let reach = if q.newest { ALL } else { REACH };
            self.before(q.index, Some((reach, q.count)), out);
        }
    }
}

#[derive(Default)]
struct MotionShared {
    pending: Mutex<Pending>,
    /// [`Pending::selection`], for the thread to look at right before it
    /// sends, with `pending` let go.
    selection: AtomicU64,
    ready: Condvar,
    sent: AtomicU64,
    errors: AtomicU64,
    /// Positions that came while an older one still waited.
    behind: AtomicU64,
    /// Positions dropped unsent, past [`QUEUE_MAX`].
    dropped: AtomicU64,
    /// Re-sends of a last position, for tests.
    #[cfg(test)]
    resent: AtomicU64,
    /// Times the thread woke from waiting, for tests.
    #[cfg(test)]
    wakes: AtomicU64,
    /// Positions [`MotionOut::send`] sent on the calling thread, for tests.
    #[cfg(test)]
    sent_now: AtomicU64,
}

impl MotionShared {
    /// Leaves `q` to the thread, after the positions not sent yet. The
    /// caller wakes it.
    fn queue(&self, p: &mut Pending, q: Queued) {
        if !p.queue.is_empty() {
            self.behind.fetch_add(1, Ordering::Relaxed);
        }
        if p.queue.len() == QUEUE_MAX {
            p.queue.pop_front();
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        p.queue.push_back(q);
    }
}

impl MotionOut {
    fn start(targets: Motions, status: Arc<Status>) -> io::Result<MotionOut> {
        Self::start_with(targets, status, timer_period)
    }

    /// [`MotionOut::start`] with what asks for the 1 ms system timer (see
    /// [`FineTimer`]).
    fn start_with(
        targets: Motions,
        status: Arc<Status>,
        timer: impl FnMut(bool) -> bool + Send + 'static,
    ) -> io::Result<MotionOut> {
        let shared = Arc::new(MotionShared::default());
        let thread = {
            let (shared, targets, status) = (shared.clone(), targets.clone(), status.clone());
            thread::Builder::new()
                .name("motion".into())
                .spawn(move || {
                    proto::prio::raise_current_thread("motion out");
                    motion_loop(&shared, &targets, &status, FineTimer::new(timer))
                })?
        };
        Ok(MotionOut {
            shared,
            targets,
            status,
            current: None,
            direct: false,
            held: VecDeque::new(),
            over: VecDeque::new(),
            last: None,
            spot: None,
            line: None,
            trail: Vec::new(),
            thread: Some(thread),
        })
    }

    /// From now on [`MotionOut::send`] only keeps the position, and
    /// [`MotionOut::flush`] sends what it kept on the calling thread. For a capture
    /// that reads its input in a loop of its own and calls `flush` each time
    /// it has handled what it read.
    // Unused where only hooks capture (Windows, macOS).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn set_direct(&mut self) {
        self.direct = true;
    }

    /// Later motion goes to the client of session `id`.
    pub fn select(&mut self, id: u64) {
        // Positions kept for the session selected so far go to it first.
        self.flush();
        self.current = Some(id);
        self.last = None;
        self.spot = None;
        self.line = lock(&self.targets.lines).get(&id).cloned();
        let mut p = lock(&self.shared.pending);
        // Those that could not go out at once are let go: they would come
        // after the cursor went elsewhere, and take it back there.
        p.queue.clear();
        p.selection += 1;
        self.shared.selection.store(p.selection, Ordering::Release);
        p.line = self.line.clone();
        p.buttons = 0;
        p.trail.clear();
    }

    /// Whether the client of the selected session takes positions with
    /// fractions.
    fn takes_fractions(&self) -> bool {
        self.line
            .as_ref()
            .is_some_and(|l| l.fine.load(Ordering::Relaxed))
    }

    /// Sends `msg`, of the capture, to the selected client: on this thread
    /// where that cannot wait ([`Sessions::send_now`]), else through the hub,
    /// at `events`. Every message of the capture to its client goes through
    /// here, in order.
    pub fn put(&mut self, msg: Msg, events: &mpsc::Sender<Event>) {
        let msg = self.place(msg);
        let sent = match self.current {
            Some(id) => {
                let at = self.spot.map(|s| (s.x, s.y));
                self.targets.send_now(id, msg, at)
            }
            None => Err(msg),
        };
        if let Err(msg) = sent {
            self.targets.behind.fetch_add(1, Ordering::AcqRel);
            let _ = events.send(Event::Send(msg));
        }
    }

    /// `msg` as it goes to the selected client, after the positions so far:
    /// a button with where the cursor is, to a client that takes that.
    fn place(&mut self, msg: Msg) -> Msg {
        match msg {
            Msg::Enter { x, y } => {
                self.spot = Some(Spot { x, y, frac: (0, 0) });
                msg
            }
            Msg::Button { button, down } => {
                self.flush();
                let mut p = lock(&self.shared.pending);
                let bit = 1 << u32::from(button).min(31);
                if !down {
                    p.buttons &= !bit;
                } else {
                    if p.buttons == 0 {
                        p.trail.clear();
                    }
                    p.buttons |= bit;
                }
                p.count = (p.count + 1) % proto::BUTTON_COUNTS;
                if let Some(s) = self.spot {
                    *lock(&self.targets.at) = (s.x, s.y);
                }
                let (Some(line), Some(mut at)) = (&self.line, self.spot) else {
                    return msg;
                };
                if !line.strokes.load(Ordering::Relaxed) {
                    return msg;
                }
                if !line.fine.load(Ordering::Relaxed) {
                    at.frac = (0, 0);
                }
                let before = line.next.load(Ordering::Relaxed);
                let mut trail = Vec::with_capacity(p.trail.len());
                p.before(before, None, &mut trail);
                Msg::ButtonAt {
                    button,
                    down,
                    count: p.count,
                    at,
                    before,
                    trail,
                }
            }
            m => m,
        }
    }

    /// Sends (x, y) and `frac` past it to the selected client now if that
    /// cannot wait, else queues it after the positions not sent yet.
    pub fn send(&mut self, x: i32, y: i32, frac: Frac) {
        let Some(id) = self.current else {
            self.shared.errors.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if let Some((at, was)) = self.last.replace(((x, y), frac))
            && at == (x, y)
            && was != frac
            && !self.takes_fractions()
        {
            return;
        }
        self.spot = Some(Spot { x, y, frac });
        if lock(&self.shared.pending).buttons != 0 {
            *lock(&self.targets.at) = (x, y);
        }
        if self.direct {
            if self.held.len() == QUEUE_MAX {
                if let Some((_, at, frac)) = self.held.pop_front() {
                    if self.over.len() == TRAIL_MOST {
                        self.over.pop_front();
                    }
                    self.over.push_back((at, frac));
                }
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
            self.held.push_back((id, (x, y), frac));
            return;
        }
        let mut p = lock(&self.shared.pending);
        let made = Instant::now();
        let q = p.number(id, (x, y), frac, made);
        p.trail_of(&q, &mut self.trail);
        // With `pending` held the thread starts no send of its own: the
        // re-sends of an older position follow this one.
        if p.queue.is_empty()
            && !p.sending
            && let Some(sent) = send_now(&self.targets, &q, &self.trail)
        {
            if sent.is_some() {
                p.went(q, made);
                if p.sleeps_past(made) {
                    self.shared.ready.notify_one();
                }
            }
            drop(p);
            #[cfg(test)]
            self.shared.sent_now.fetch_add(1, Ordering::Relaxed);
            count_sent(&self.shared, &self.status, sent, false);
            return;
        }
        self.shared.queue(&mut p, q);
        drop(p);
        self.shared.ready.notify_one();
    }

    /// Sends the positions [`MotionOut::send`] kept, if any, in order
    /// (after [`MotionOut::set_direct`]; else there are none): on this
    /// thread as far as that cannot wait, the rest on the other one.
    pub fn flush(&mut self) {
        self.flush_as(false);
    }

    /// As [`MotionOut::flush`], for a caller that has more to read yet and
    /// must get on with that: of more than [`FEW`], sends the newest position
    /// alone, a stroke's with all the others in its trail.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn flush_newest(&mut self) {
        self.flush_as(self.held.len() > FEW);
    }

    /// Whether so much is kept that [`MotionOut::flush_newest`] should not
    /// wait: the next one takes these along again ([`TRAIL_HALF`]).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn fills_a_trail(&self) -> bool {
        self.held.len() + self.over.len() >= TRAIL_HALF
    }

    fn flush_as(&mut self, newest: bool) {
        if self.held.is_empty() {
            return;
        }
        // With `pending` held the thread starts no send of its own: a
        // re-send of an older position cannot go out in between and be taken
        // for the newest one.
        let mut p = lock(&self.shared.pending);
        let mut last = None;
        let mut queued = false;
        let made = Instant::now();
        let over = self.over.drain(..);
        if let Some(id) = self.current
            && p.buttons != 0
        {
            for (at, frac) in over {
                p.number(id, at, frac, made);
            }
        }
        let mut after = self.held.len();
        for (id, at, frac) in self.held.drain(..) {
            after -= 1;
            // Of a stroke without trails each of them is all the client gets.
            let skip = newest && after > 0 && (p.buttons == 0 || p.strokes());
            if skip && p.buttons == 0 {
                continue;
            }
            let mut q = p.number(id, at, frac, made);
            if skip {
                continue;
            }
            q.newest = newest;
            p.trail_of(&q, &mut self.trail);
            if p.queue.is_empty()
                && !p.sending
                && let Some(sent) = send_now(&self.targets, &q, &self.trail)
            {
                if sent.is_some() {
                    last = Some(q);
                }
                count_sent(&self.shared, &self.status, sent, false);
                continue;
            }
            self.shared.queue(&mut p, q);
            queued = true;
        }
        let sent = Instant::now();
        if let Some(q) = last {
            p.went(q, sent);
        }
        if queued || last.is_some() && p.sleeps_past(sent) {
            self.shared.ready.notify_one();
        }
    }

    /// The status this server keeps up to date.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn status(&self) -> &Status {
        &self.status
    }

    /// Motion datagrams sent so far, not counting re-sends.
    pub fn sent(&self) -> u64 {
        self.shared.sent.load(Ordering::Relaxed)
    }

    /// Motion datagrams that could not be sent so far.
    pub fn send_errors(&self) -> u64 {
        self.shared.errors.load(Ordering::Relaxed)
    }

    /// Positions so far that came while an older one still waited for the
    /// sending thread: before they waited in order, only the newest went
    /// out.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn behind(&self) -> u64 {
        self.shared.behind.load(Ordering::Relaxed)
    }

    /// Positions so far dropped unsent, past [`QUEUE_MAX`].
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }
}

/// Sends `q`, with `trail` before it, to its session: `Some(None)` when the
/// session is gone, else whether the datagram went out. `None`, and nothing
/// sent, once a session was selected after `q` was made: this thread may have
/// been kept from running since it took `q`, and `q` would follow the Enter.
fn send_queued(
    shared: &MotionShared,
    sessions: &Motions,
    q: &Queued,
    trail: &[Spot],
) -> Option<Option<bool>> {
    let mut targets = lock(&sessions.targets);
    if shared.selection.load(Ordering::Acquire) != q.selection {
        return None;
    }
    let mut failed = None;
    let sent = targets.get_mut(&q.id).map(|t| {
        if t.peer.changed.swap(false, Ordering::AcqRel) {
            let addr = *lock(&t.peer.addr);
            t.sender.set_peer(addr);
        }
        let sent = t.send(q, trail).is_ok();
        failed = t.sender.take_source_failure();
        sent
    });
    sessions.send_along(&mut targets, q);
    drop(targets);
    if let Some((ip, e)) = failed {
        // The caller may hold the queue the capture puts positions in: the
        // log, which may be slow, is not written here.
        let _ = thread::Builder::new()
            .name("motion-log".into())
            .spawn(move || {
                log!("motion could not go out from {ip}, so it goes from where routing picks: {e}");
            });
    }
    Some(sent)
}

/// Sends `q` to its session as [`send_queued`] does, but only when nothing
/// on the way can wait: `None` when another thread holds the sessions or the
/// peer address, or the socket's send buffer has no room.
fn send_now(sessions: &Motions, q: &Queued, trail: &[Spot]) -> Option<Option<bool>> {
    let mut targets = try_lock(&sessions.targets)?;
    let Some(t) = targets.get_mut(&q.id) else {
        return Some(None);
    };
    if t.peer.changed.load(Ordering::Acquire) {
        let addr = try_lock(&t.peer.addr)?;
        t.peer.changed.store(false, Ordering::Release);
        t.sender.set_peer(*addr);
    }
    #[cfg(test)]
    if t.full {
        return None;
    }
    if !writable(&t.socket) {
        return None;
    }
    // A failure to send from the client's address is logged by the next
    // send of the thread, not here in the hook.
    let sent = t.send(q, trail).is_ok();
    sessions.send_along(&mut targets, q);
    Some(Some(sent))
}

/// Whether `socket` has room for a datagram now, so sending one does not
/// wait.
#[cfg(target_os = "linux")]
fn writable(socket: &UdpSocket) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec};
    let mut fds = [PollFd::new(socket, PollFlags::OUT)];
    let t = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    matches!(rustix::event::poll(&mut fds, Some(&t)), Ok(n) if n > 0)
        && fds[0].revents().contains(PollFlags::OUT)
}

/// Whether `socket` has room for a datagram now, so sending one does not
/// wait.
#[cfg(windows)]
fn writable(socket: &UdpSocket) -> bool {
    use std::os::windows::io::AsRawSocket;
    /// `WSAPOLLFD`.
    #[repr(C)]
    struct PollFd {
        fd: usize,
        events: i16,
        revents: i16,
    }
    const POLLWRNORM: i16 = 0x0010;
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAPoll(fds: *mut PollFd, n: u32, timeout: i32) -> i32;
    }
    let mut fd = PollFd {
        fd: socket.as_raw_socket() as usize,
        events: POLLWRNORM,
        revents: 0,
    };
    // SAFETY: one entry, alive for the call; a timeout of 0 returns at once.
    let n = unsafe { WSAPoll(&mut fd, 1, 0) };
    n > 0 && fd.revents & POLLWRNORM != 0
}

/// Whether `socket` has room for a datagram now, so sending one does not
/// wait.
#[cfg(target_os = "macos")]
fn writable(socket: &UdpSocket) -> bool {
    use std::ffi::{c_int, c_short, c_uint};
    use std::os::fd::AsRawFd;
    /// `struct pollfd`.
    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: c_short,
        revents: c_short,
    }
    const POLLOUT: c_short = 0x0004;
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, n: c_uint, timeout: c_int) -> c_int;
    }
    let mut fd = PollFd {
        fd: socket.as_raw_fd(),
        events: POLLOUT,
        revents: 0,
    };
    // SAFETY: one entry, alive for the call; a timeout of 0 returns at once.
    let n = unsafe { poll(&mut fd, 1, 0) };
    n > 0 && fd.revents & POLLOUT != 0
}

/// Counts a send, or a re-send when `again`.
fn count_sent(shared: &MotionShared, status: &Status, sent: Option<bool>, again: bool) {
    match (sent, again) {
        (Some(true), false) => {
            shared.sent.fetch_add(1, Ordering::Relaxed);
            status.count_motion();
        }
        (Some(true), true) => {
            #[cfg(test)]
            shared.resent.fetch_add(1, Ordering::Relaxed);
        }
        // The session ended: there is no cursor to put right.
        (None, true) => {}
        (Some(false), _) | (None, false) => {
            shared.errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Holds the system timer at 1 ms through `set` while a re-send is due soon,
/// so the first of [`RESEND_AFTER`] is not put off to the default tick
/// (15.6 ms on Windows). That is only while the cursor moves on a client and
/// until the last re-send before [`RESEND_COARSE`]. A hold is let go once:
/// when no such re-send is due, or when this is dropped as the thread ends.
struct FineTimer<F: FnMut(bool) -> bool> {
    /// Asks for (true) or lets go of (false) the 1 ms timer; true when done.
    set: F,
    /// As last asked for, and whether that was done.
    wanted: bool,
    held: bool,
}

impl<F: FnMut(bool) -> bool> FineTimer<F> {
    fn new(set: F) -> Self {
        FineTimer {
            set,
            wanted: false,
            held: false,
        }
    }

    fn hold(&mut self, on: bool) {
        self.wanted = on;
        if on != self.held {
            let done = (self.set)(on);
            self.held = on && done;
        }
    }
}

impl<F: FnMut(bool) -> bool> Drop for FineTimer<F> {
    fn drop(&mut self) {
        self.hold(false);
    }
}

/// `timeBeginPeriod(1)` or `timeEndPeriod(1)`; false (logged) when refused.
#[cfg(windows)]
fn timer_period(fine: bool) -> bool {
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(ms: u32) -> u32;
        fn timeEndPeriod(ms: u32) -> u32;
    }
    // SAFETY: plain calls with a number; every begin is matched by one end
    // (see `FineTimer`).
    let (call, r) = unsafe {
        if fine {
            ("timeBeginPeriod", timeBeginPeriod(1))
        } else {
            ("timeEndPeriod", timeEndPeriod(1))
        }
    };
    if r != 0 {
        log!("motion: {call}(1) failed ({r})");
    }
    r == 0
}

/// The timers waits use elsewhere are fine as they are.
#[cfg(not(windows))]
fn timer_period(_fine: bool) -> bool {
    true
}

/// The thread of [`MotionOut`]: sends each queued position, then the last one
/// again at [`RESEND_AFTER`] while nothing newer comes, with `fine` held
/// meanwhile.
fn motion_loop<F: FnMut(bool) -> bool>(
    shared: &MotionShared,
    targets: &Motions,
    status: &Status,
    mut fine: FineTimer<F>,
) {
    let mut p = lock(&shared.pending);
    let mut trail = Vec::new();
    loop {
        let (q, again) = loop {
            if let Some(q) = p.queue.pop_front() {
                break (q, false);
            }
            if p.stop {
                return;
            }
            let due = p
                .last
                .filter(|(q, _, n)| q.selection == p.selection && *n < RESEND_AFTER.len())
                .map(|(q, at, n)| (q, at, p.after(n)));
            let soon = due.is_some_and(|(_, _, after)| after < RESEND_COARSE);
            if soon != fine.wanted {
                // With `pending` let go: the hook's next position does not
                // wait for the call.
                drop(p);
                fine.hold(soon);
                p = lock(&shared.pending);
                continue;
            }
            match due {
                Some((q, at, after)) => {
                    let (now, due) = (Instant::now(), at + after);
                    #[cfg(test)]
                    if after == p.first && p.seen.is_none_or(|(of, _)| of != q.at) {
                        p.seen = Some((q.at, now));
                    }
                    if now >= due {
                        // A position of its own, made when the last one was.
                        break (p.number(q.id, q.at, q.frac, at), true);
                    }
                    p.until = Some(due);
                    p = match shared.ready.wait_timeout(p, due - now) {
                        Ok((p, _)) => p,
                        Err(e) => e.into_inner().0,
                    };
                    p.until = None;
                }
                None => {
                    p.last = None;
                    p.idle = true;
                    p = shared.ready.wait(p).unwrap_or_else(|e| e.into_inner());
                    p.idle = false;
                }
            }
            #[cfg(test)]
            shared.wakes.fetch_add(1, Ordering::Relaxed);
        };
        p.trail_of(&q, &mut trail);
        // With `pending` let go: the capture is not kept waiting on the
        // socket.
        p.sending = true;
        drop(p);
        let sent = send_queued(shared, targets, &q, &trail);
        p = lock(&shared.pending);
        p.sending = false;
        let Some(sent) = sent else {
            continue;
        };
        if !again {
            p.went(q, Instant::now());
        } else if sent.is_none() {
            p.last = None;
        } else if let Some((_, _, n)) = &mut p.last {
            *n += 1;
        }
        count_sent(shared, status, sent, again);
    }
}

/// Sends what is queued, then ends the sending thread.
impl Drop for MotionOut {
    fn drop(&mut self) {
        self.flush();
        lock(&self.shared.pending).stop = true;
        self.shared.ready.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
#[cfg(test)]
mod motion_tests {
    use super::*;
    use proto::MotionReceiver;

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    /// How much nearer to each other the stamps of a position and of its
    /// re-send may be than the re-send's delay, which counts from just before
    /// the first is stamped: a thread may lose its turn in between.
    const STAMP_LATE: Duration = Duration::from_millis(2);

    /// How often a thread that sleeps until it is woken may wake all the same:
    /// a system may end the wait with nobody having asked for it.
    const STRAY_WAKES: u64 = 2;

    /// A [`MotionOut`] whose session 1 sends to `sock`, with the client end
    /// of its connection. `sock` gets nothing from others from then on.
    pub(crate) fn motion_out(sock: &UdpSocket) -> (MotionOut, Conn) {
        motion_out_with(sock, |_| true)
    }

    /// [`motion_out`] with `timer` for [`MotionOut::start_with`].
    fn motion_out_with(
        sock: &UdpSocket,
        timer: impl FnMut(bool) -> bool + Send + 'static,
    ) -> (MotionOut, Conn) {
        let (out, client) = motion_out_to(sock.local_addr().unwrap(), timer);
        only_from(sock, sent_from(&out));
        (out, client)
    }

    /// The address `out` sends from.
    fn sent_from(out: &MotionOut) -> SocketAddr {
        lock(&out.targets.targets)[&1].socket.local_addr().unwrap()
    }

    /// Has `sock` get only what comes from `from`, which sent it nothing yet.
    /// The port may have been that of another test's socket before, a server's
    /// or a client's, and what still goes to that one does not open here.
    fn only_from(sock: &UdpSocket, from: SocketAddr) {
        sock.connect(from).unwrap();
        // What came until now.
        sock.set_nonblocking(true).unwrap();
        while sock.recv(&mut [0; proto::MOTION_PACKET_MAX + 1]).is_ok() {}
        sock.set_nonblocking(false).unwrap();
    }

    /// [`motion_out_with`], sending to `to`.
    fn motion_out_to(
        to: SocketAddr,
        timer: impl FnMut(bool) -> bool + Send + 'static,
    ) -> (MotionOut, Conn) {
        super::tests::more_files();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            Conn::client(TcpStream::connect(addr).unwrap(), SECRET, None).unwrap()
        });
        let server = Conn::server(
            listener.accept().unwrap().0,
            SECRET,
            &Identity::generate().unwrap(),
        )
        .unwrap();
        let client = client.join().unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let target = MotionTarget {
            socket: udp.try_clone().unwrap(),
            sender: server.motion_sender(udp, to),
            peer: Arc::new(PeerSlot {
                changed: AtomicBool::new(false),
                addr: Mutex::new(to),
            }),
            fine: Arc::default(),
            strokes: Arc::default(),
            full: false,
        };
        let targets = Motions::default();
        targets.insert(1, target);
        let mut out = MotionOut::start_with(targets, Arc::new(Status::new()), timer).unwrap();
        out.select(1);
        (out, client)
    }

    /// The calls to a timer that says `done` to each, and the timer.
    #[allow(clippy::type_complexity)]
    fn timer(done: bool) -> (Arc<Mutex<Vec<bool>>>, impl FnMut(bool) -> bool + Send) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let to = calls.clone();
        (calls, move |on| {
            lock(&to).push(on);
            done
        })
    }

    #[test]
    fn a_threads_log_lines_go_where_it_hands_them() {
        let (tx, rx) = mpsc::channel();
        log_through(Some(tx.clone()));
        log!("from {}", "here");
        // Another thread's are its own.
        thread::spawn(|| log!("from another thread"))
            .join()
            .unwrap();
        log_through(None);
        log!("written directly");
        drop(tx);
        assert_eq!(rx.iter().collect::<Vec<_>>(), ["from here"]);
    }

    #[test]
    fn the_fine_timer_is_held_only_while_a_resend_is_due() {
        // Again when a move came so late that it was let go of before it.
        let (calls, mut out, mut rx) = (0..20)
            .find_map(|_| {
                let sock = client_socket(Duration::from_millis(50));
                let (calls, set) = timer(true);
                let (mut out, client) = motion_out_with(&sock, set);
                let rx = client.motion_receiver(sock);
                thread::sleep(Duration::from_millis(20));
                assert!(lock(&calls).is_empty(), "nothing sent yet");
                let longest = stroke(&mut out);
                (longest < Duration::from_millis(40)).then_some((calls, out, rx))
            })
            .expect("held up each time");
        assert_eq!(*lock(&calls), [true], "held through the stroke");
        arrivals(&mut rx, &out, 0);
        assert_eq!(*lock(&calls), [true, false], "let go at rest");
        // Ended with a re-send due: let go all the same.
        out.send(60, 7, (0, 0));
        let until = Instant::now() + Duration::from_secs(10);
        while lock(&calls).len() < 3 {
            assert!(Instant::now() < until, "not held again");
            thread::yield_now();
        }
        drop(out);
        assert_eq!(*lock(&calls), [true, false, true, false]);
    }

    #[test]
    fn the_fine_timer_is_not_held_for_the_late_re_sends() {
        let sock = client_socket(Duration::from_millis(50));
        let (calls, set) = timer(true);
        let (mut out, _client) = motion_out_with(&sock, set);
        out.send(5, 7, (0, 0));
        assert!(wait_for_re_send(&out, RESEND_AFTER.len() - 1).is_some());
        assert_eq!(*lock(&calls), [true, false]);
    }

    /// Waits until the thread of `out` waits for re-send `n` (from 0) of the
    /// last position: when that is due; `None` when this thread was held up
    /// past that.
    fn wait_for_re_send(out: &MotionOut, n: usize) -> Option<Instant> {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let p = lock(&out.shared.pending);
            let over = p.idle && p.queue.is_empty() && p.last.is_none();
            if over || p.last.is_some_and(|(_, _, sent)| sent > n) {
                return None;
            }
            if p.until.is_some() && p.last.is_some_and(|(_, _, sent)| sent == n) {
                return p.until;
            }
            drop(p);
            assert!(Instant::now() < until, "re-send {n} never due");
            thread::sleep(Duration::from_micros(200));
        }
    }

    /// Whether the thread of `out` saw to the first re-send of the position
    /// `at` before `until`, when it would have woken without it. A busy
    /// machine may wake it past the time that re-send is due: it is then
    /// sent at once.
    fn sees_to_first(out: &MotionOut, at: (i32, i32), until: Instant) -> bool {
        loop {
            let p = lock(&out.shared.pending);
            if let Some((_, when)) = p.seen.filter(|(of, _)| *of == at) {
                return when < until;
            }
            if p.last.is_none() {
                return false;
            }
            drop(p);
            // Not a yield: on a busy machine that took up to 29 ms, and the
            // thread looked at had no processor meanwhile.
            thread::sleep(Duration::from_micros(200));
        }
    }

    #[test]
    fn a_position_no_other_follows_soon_goes_out_again_within_a_millisecond() {
        let us = Duration::from_micros;
        // A mouse of 8000, 1000 and 500 Hz: not before the next move is due.
        assert_eq!(first_again(us(125)), RESEND_AFTER[0]);
        assert_eq!(first_again(us(1000)), RESEND_AFTER[0]);
        assert_eq!(first_again(us(2000)), RESEND_AFTER[0]);
        // One of 125 Hz, or a move on its own: each goes out again anyway.
        assert_eq!(first_again(us(8000)), RESEND_SOON);

        let sock = client_socket(Duration::from_millis(300));
        let (mut out, _client) = motion_out(&sock);
        for direct in [false, true] {
            if direct {
                out.set_direct();
            }
            let mut q = Vec::new();
            for x in 0..3 {
                thread::sleep(Duration::from_millis(5));
                out.send(x, 7, (0, 0));
                out.flush();
                q.push(loop {
                    let p = lock(&out.shared.pending);
                    if p.last.is_some_and(|(q, ..)| q.at.0 == x) {
                        break p.first;
                    }
                    drop(p);
                    thread::sleep(us(200));
                });
            }
            assert_eq!(q[1..], [RESEND_SOON; 2], "direct {direct}");
        }
    }

    /// Whether the thread is woken for it is looked at, not when the re-send
    /// comes: a system may wake a thread late, macOS one in the background by
    /// 80 ms.
    #[test]
    fn a_move_made_while_a_later_re_send_is_due_gets_its_own_in_time() {
        for direct in [false, true] {
            // Once the one before it went out: this much is left to wait.
            for n in [2, RESEND_AFTER.len() - 1] {
                let sock = client_socket(Duration::from_secs(5));
                let (mut out, _client) = motion_out(&sock);
                if direct {
                    out.set_direct();
                }
                let until = Instant::now() + Duration::from_secs(20);
                // Again when a busy machine held this thread up past it.
                let seen = (0..20).any(|x| {
                    let mut later = None;
                    for y in 7.. {
                        out.send(2 * x, y, (0, 0));
                        out.flush();
                        later = wait_for_re_send(&out, n);
                        if later.is_some() {
                            break;
                        }
                        assert!(Instant::now() < until, "re-send {n} never caught");
                    }
                    out.send(2 * x + 1, 7, (0, 0));
                    out.flush();
                    later.is_some_and(|at| sees_to_first(&out, (2 * x + 1, 7), at))
                });
                assert!(seen, "while re-send {n} was due, direct {direct}");
            }
        }
    }

    #[test]
    fn a_position_goes_out_again_at_once() {
        // As the server does as it starts: seconds after this process did,
        // Windows 11 has the re-sends wait for its default tick else.
        #[cfg(windows)]
        proto::prio::keep_fine_timer();
        let sock = client_socket(Duration::from_secs(5));
        let (mut out, client) = motion_out_with(&sock, timer_period);
        let mut rx = client.motion_receiver(sock);
        // The least of a few: a busy machine may hold any one up.
        let mut least = Duration::MAX;
        for x in 0..20 {
            out.send(x, 7, (0, 0));
            let mut at = Vec::new();
            while at.len() < 2 {
                let (m, _) = rx.recv().unwrap();
                if m.x == x {
                    at.push(m.t_us);
                }
            }
            least = least.min(Duration::from_micros(at[1].wrapping_sub(at[0]).into()));
        }
        // Windows wakes it on a tick of the 1 ms timer, macOS up to a
        // quarter of the wait late, and later one in the background.
        let most = Duration::from_micros(match () {
            _ if cfg!(windows) => 6000,
            _ if cfg!(target_os = "macos") => 100_000,
            _ => 3800,
        });
        assert!(least < most, "{least:?}");
    }

    #[test]
    fn a_fine_timer_refused_is_not_let_go_nor_asked_for_at_each_wait() {
        let sock = client_socket(Duration::from_millis(50));
        let (calls, set) = timer(false);
        let (mut out, client) = motion_out_with(&sock, set);
        let mut rx = client.motion_receiver(sock);
        out.send(5, 7, (0, 0));
        assert_eq!(arrivals(&mut rx, &out, 0).len(), 1 + RESEND_AFTER.len());
        drop(out);
        assert_eq!(*lock(&calls), [true]);
    }

    /// A socket for the client end, which gives up waiting after `wait`.
    pub(crate) fn client_socket(wait: Duration) -> UdpSocket {
        super::tests::more_files();
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(wait)).unwrap();
        sock
    }

    /// Moves along x from 0 to 49, one step a millisecond, like a mouse.
    /// Returns the longest it took from one to the next: this thread may be
    /// held up.
    fn stroke(out: &mut MotionOut) -> Duration {
        let mut longest = Duration::ZERO;
        for x in 0..50 {
            let at = Instant::now();
            out.send(x, 7, (0, 0));
            thread::sleep(Duration::from_millis(1));
            longest = longest.max(at.elapsed());
        }
        longest
    }

    /// Every motion `out` sent to `rx` but `before` (taken already, or lost
    /// on the way): waited for once `out` has nothing more to send, re-sends
    /// too, then any more until none comes for `rx`'s read timeout.
    fn arrivals(rx: &mut MotionReceiver, out: &MotionOut, before: u64) -> Vec<proto::Motion> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let p = lock(&out.shared.pending);
            if p.idle && p.queue.is_empty() && p.last.is_none() {
                break;
            }
            drop(p);
            assert!(Instant::now() < deadline, "still sending");
            thread::sleep(Duration::from_millis(1));
        }
        let sent = out.sent() + out.shared.resent.load(Ordering::Relaxed);
        let wait = rx.socket().read_timeout().unwrap();
        rx.socket()
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut buf = [0u8; proto::MOTION_PACKET_MAX + 1];
        let mut raw = Vec::new();
        while (raw.len() as u64) < sent - before {
            let n = rx.socket().recv(&mut buf);
            let n = n.unwrap_or_else(|e| panic!("{} of {sent} - {before} came: {e}", raw.len()));
            raw.push(buf[..n].to_vec());
        }
        rx.socket().set_read_timeout(wait).unwrap();
        raw.extend(datagrams(rx.socket()));
        // Handed to `rx` one by one in the order they went out: it drops
        // those a system turned around (see [`datagrams`]).
        raw.sort_by_key(|d| d[..4].to_vec());
        let to = rx.socket().local_addr().unwrap();
        let hand = UdpSocket::bind("127.0.0.1:0").unwrap();
        let from = rx.socket().peer_addr().unwrap();
        rx.socket().connect(hand.local_addr().unwrap()).unwrap();
        let mut got = Vec::new();
        for d in raw {
            hand.send_to(&d, to).unwrap();
            got.extend(rx.recv().map(|(m, _)| m));
        }
        rx.socket().connect(from).unwrap();
        got
    }

    /// How many positions went out, once `n` did: one that comes as the
    /// thread re-sends an older one is left to it, and it may be a while
    /// until that one runs on a busy computer.
    fn sent_by_now(out: &MotionOut, n: u64) -> u64 {
        let until = Instant::now() + Duration::from_secs(5);
        while out.sent() < n && Instant::now() < until {
            thread::sleep(Duration::from_micros(200));
        }
        out.sent()
    }

    /// The datagrams that come to `sock` until none comes for its read
    /// timeout, as they came.
    /// In the order they went out: some systems (WSL 2) now and then turn
    /// two around even on the way from the computer to itself.
    fn datagrams(sock: &UdpSocket) -> Vec<Vec<u8>> {
        let mut buf = [0u8; proto::MOTION_PACKET_MAX + 1];
        let mut got = Vec::new();
        while let Ok(n) = sock.recv(&mut buf) {
            got.push(buf[..n].to_vec());
        }
        got.sort_by_key(|d| d[..4].to_vec());
        got
    }

    #[test]
    fn a_client_that_takes_no_fractions_gets_whole_positions_only() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        out.send(3, 7, (0, 0));
        out.send(3, 7, (128, 0));
        out.send(3, 7, (192, 64));
        out.send(4, 7, (32, 0));
        out.send(4, 7, (32, 0));
        // Fractions alone changed: not sent at all.
        assert_eq!(sent_by_now(&out, 3), 3);
        let got = datagrams(&sock);
        // As a receiver of 0.2.2 or older reads them.
        let mut filter = MotionFilter::new(client.udp_rx_key());
        let mut whole = Vec::new();
        for d in &got {
            assert_eq!(d.len(), MOTION_PACKET_LEN);
            let m = filter
                .open(&d[..d.len().min(MOTION_PACKET_LEN + 1)])
                .unwrap();
            assert_eq!(m.frac, (0, 0));
            whole.push((m.x, m.y));
        }
        whole.dedup();
        assert_eq!(whole, [(3, 7), (4, 7)]);
        assert_eq!(out.send_errors(), 0);
    }

    #[test]
    fn a_client_that_takes_fractions_gets_every_position_with_them() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        lock(&out.targets.targets)
            .get(&1)
            .unwrap()
            .fine
            .store(true, Ordering::Relaxed);
        out.send(3, 7, (0, 0));
        out.send(3, 7, (128, 0));
        out.send(4, 7, (32, 5));
        assert_eq!(sent_by_now(&out, 3), 3);
        let mut filter = MotionFilter::new(client.udp_rx_key());
        let mut got = Vec::new();
        for d in datagrams(&sock) {
            assert_eq!(d.len(), proto::MOTION_FINE_PACKET_LEN);
            let m = filter.open(&d).unwrap();
            got.push((m.x, m.y, m.frac));
        }
        got.dedup();
        assert_eq!(got, [(3, 7, (0, 0)), (3, 7, (128, 0)), (4, 7, (32, 5))]);
    }

    #[test]
    fn whether_a_client_takes_fractions_is_looked_up_again_on_a_new_selection() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, _client) = motion_out(&sock);
        out.send(3, 7, (0, 0));
        out.send(3, 7, (1, 0));
        assert_eq!(sent_by_now(&out, 1), 1);
        // Its keepalive said so after the lookup: the flag is shared.
        lock(&out.targets.targets)
            .get(&1)
            .unwrap()
            .fine
            .store(true, Ordering::Relaxed);
        out.send(3, 7, (2, 0));
        assert_eq!(sent_by_now(&out, 2), 2);
        out.select(1);
        out.send(3, 7, (3, 0));
        out.send(3, 7, (4, 0));
        assert_eq!(sent_by_now(&out, 4), 4);
    }

    /// When the last position goes out again, counted from when it went out:
    /// the first time sooner after a test thread slept past 3 ms.
    fn re_sends(out: &MotionOut) -> [Duration; RESEND_AFTER.len()] {
        let mut after = RESEND_AFTER;
        after[0] = lock(&out.shared.pending).first;
        after
    }

    #[test]
    fn a_resting_cursor_goes_out_again_a_few_times_then_nothing() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        stroke(&mut out);
        let got = arrivals(&mut rx, &out, 0);
        let last: Vec<_> = got.iter().filter(|m| (m.x, m.y) == (49, 7)).collect();
        assert_eq!(last.len(), 1 + RESEND_AFTER.len(), "{got:?}");
        assert!(
            got.ends_with(&last.iter().map(|m| **m).collect::<Vec<_>>()),
            "{got:?}"
        );
        // Each at least its delay after the first, by the sender's clock.
        for (m, after) in last[1..].iter().zip(re_sends(&out)) {
            let gap = Duration::from_micros(u64::from(m.t_us.wrapping_sub(last[0].t_us)));
            assert!(gap + STAMP_LATE >= after, "{gap:?} < {after:?}");
        }
        // A test thread slept past 3 ms mid-stroke shows as more re-sends.
        let resent = out.shared.resent.load(Ordering::Relaxed);
        assert!(resent >= RESEND_AFTER.len() as u64, "{resent}");
        assert_eq!(out.sent() + resent, got.len() as u64);
        assert_eq!(out.send_errors(), 0);

        // Then the thread sleeps until the next move: no wakeups at rest.
        let wakes = out.shared.wakes.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(200));
        assert!(out.shared.wakes.load(Ordering::Relaxed) <= wakes + STRAY_WAKES);
        assert_eq!(out.shared.resent.load(Ordering::Relaxed), resent);

        // The next stroke goes out as before.
        out.send(60, 7, (0, 0));
        let (m, _) = rx.recv().unwrap();
        assert_eq!((m.x, m.y), (60, 7));
    }

    #[test]
    fn a_new_selection_calls_off_the_re_sends() {
        // Again when a busy machine held this thread up past a re-send:
        // with them not called off, they go out each time.
        let called_off = (0..10).any(|_| {
            let sock = client_socket(Duration::from_millis(300));
            let (mut out, client) = motion_out(&sock);
            let mut rx = client.motion_receiver(sock);
            out.send(5, 7, (0, 0));
            // As an Enter does: no position from before it follows.
            out.select(1);
            let got = arrivals(&mut rx, &out, 0);
            got.len() == 1 && out.shared.resent.load(Ordering::Relaxed) == 0
        });
        assert!(called_off);
    }

    #[test]
    fn a_re_send_on_its_way_as_another_screen_is_selected_does_not_follow() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        out.send(5, 7, (0, 0));
        // The thread has a re-send to send, and does not get on with it.
        let targets = out.targets.clone();
        let held = lock(&targets.targets);
        let until = Instant::now() + Duration::from_secs(10);
        while !lock(&out.shared.pending).sending {
            assert!(Instant::now() < until, "no re-send");
            thread::sleep(Duration::from_micros(200));
        }
        datagrams(rx.socket());
        out.select(1);
        drop(held);
        let got = arrivals(&mut rx, &out, 1 + out.shared.resent.load(Ordering::Relaxed));
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn a_lost_last_position_is_made_up_for() {
        let client_sock = client_socket(Duration::from_millis(300));
        let to = client_sock.local_addr().unwrap();
        // Without a read timeout: Windows loses a datagram that comes just as
        // one ends (one within 0.1 ms did not come any more), and the last
        // re-send comes 500 ms after the one before it.
        let link = UdpSocket::bind("127.0.0.1:0").unwrap();
        let by_link = link.local_addr().unwrap();
        only_from(&client_sock, by_link);
        let (mut out, client) = motion_out_to(by_link, |_| true);
        let from = sent_from(&out);
        // The link drops the first datagram with the stroke's last position.
        let mut peek = MotionFilter::new(client.udp_rx_key());
        let stop = Arc::new(AtomicBool::new(false));
        let link = {
            let stop = stop.clone();
            thread::spawn(move || {
                let mut dropped = 0;
                let mut buf = [0u8; MOTION_PACKET_LEN];
                loop {
                    let got = link.recv_from(&mut buf);
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok((n, by)) = got else {
                        continue;
                    };
                    // A client of a test before may still send to this port.
                    if by != from {
                        continue;
                    }
                    match peek.open(&buf[..n]) {
                        Ok(m) if (m.x, m.y) == (49, 7) && dropped == 0 => {
                            dropped += 1;
                            continue;
                        }
                        // One that came after a later one (see [`datagrams`])
                        // goes on too: `arrivals` waits for all but one.
                        Ok(_) | Err(proto::MotionDrop::Stale) => {}
                        Err(e) => panic!("{e:?}"),
                    }
                    link.send_to(&buf[..n], to).unwrap();
                }
                dropped
            })
        };
        let mut rx = client.motion_receiver(client_sock);
        stroke(&mut out);
        let got = arrivals(&mut rx, &out, 1);
        stop.store(true, Ordering::Release);
        let wake = UdpSocket::bind("127.0.0.1:0").unwrap();
        wake.send_to(&[0], by_link).unwrap();
        assert_eq!(link.join().unwrap(), 1);
        let end = got.last().map(|m| (m.x, m.y));
        assert_eq!(end, Some((49, 7)), "{got:?}");
    }

    #[test]
    fn a_last_position_gets_there_though_the_network_was_gone_for_a_moment() {
        for gone in [100, 500].map(Duration::from_millis) {
            let sock = client_socket(Duration::from_secs(3));
            let (mut out, client) = motion_out(&sock);
            let mut rx = client.motion_receiver(sock);
            out.send(5, 7, (0, 0));
            let since = Instant::now();
            let came = loop {
                let Ok((m, _)) = rx.recv() else {
                    break None;
                };
                if since.elapsed() >= gone {
                    break Some((m.x, m.y));
                }
            };
            assert_eq!(came, Some((5, 7)), "gone for {gone:?}");
        }
    }

    /// As [`stroke`], for a capture that sends directly: a flush after each
    /// move, as after each batch of input read.
    fn direct_stroke(out: &mut MotionOut) {
        for x in 0..50 {
            out.send(x, 7, (0, 0));
            out.flush();
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn direct_sends_every_position_kept_at_the_flush_in_order() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        out.set_direct();
        for x in 1..=5 {
            out.send(x, 7, (0, 0));
        }
        assert!(rx.recv().is_err(), "nothing goes out before the flush");
        out.flush();
        let got = arrivals(&mut rx, &out, 0);
        // A client puts in every position of a stroke drawn with a button
        // held: one dropped in the batch would be a straight line.
        assert_eq!(xs(&got), [1, 2, 3, 4, 5], "{got:?}");
        assert_eq!(got.len(), 5 + RESEND_AFTER.len(), "{got:?}");
        assert!(got[4..].iter().all(|m| (m.x, m.y) == (5, 7)), "{got:?}");
        assert_eq!(out.sent(), 5);
        assert_eq!(out.dropped(), 0);
        assert_eq!(out.send_errors(), 0);
    }

    #[test]
    fn direct_a_batch_past_the_cap_sends_its_newest_positions() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        out.set_direct();
        let n = QUEUE_MAX as i32 + 10;
        for x in 0..n {
            out.send(x, 7, (0, 0));
        }
        out.flush();
        let got = arrivals(&mut rx, &out, 0);
        assert_eq!(xs(&got), (10..n).collect::<Vec<_>>(), "{got:?}");
        assert_eq!(out.sent(), QUEUE_MAX as u64);
        assert_eq!(out.dropped(), 10);
        assert_eq!(out.send_errors(), 0);
    }

    #[test]
    fn direct_while_more_is_read_only_the_newest_position_goes_out() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        out.set_direct();
        out.flush_newest();
        for x in 1..=50 {
            out.send(x, 7, (0, 0));
        }
        out.flush_newest();
        assert_eq!(sent_by_now(&out, 1), 1);
        out.flush();
        assert_eq!(out.sent(), 1, "it went out before");
        // As many as come in a moment are no backlog.
        for x in 1..=FEW as i32 {
            out.send(x, 8, (0, 0));
        }
        out.flush_newest();
        assert_eq!(sent_by_now(&out, 1 + FEW as u64), 1 + FEW as u64);
        // A client without trails gets a stroke's positions one by one.
        button(&mut out, true);
        for x in 51..=60 {
            out.send(x, 7, (0, 0));
        }
        out.flush_newest();
        assert_eq!(sent_by_now(&out, 11 + FEW as u64), 11 + FEW as u64);
        let mut got = xs(&arrivals(&mut rx, &out, 0));
        got.dedup();
        let few = 1..=FEW as i32;
        assert_eq!(
            got,
            Vec::from_iter([50].into_iter().chain(few).chain(51..=60))
        );
    }

    /// It waits for the thread where that sends one again just then.
    #[test]
    fn direct_a_backlog_goes_out_whole_through_the_thread_too() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        take_strokes(&out, true);
        out.set_direct();
        button(&mut out, true);
        for x in 1..=200 {
            out.send(x * 9, x * 7, (x as u8, 3));
        }
        // As during such a send: the thread sends what is queued next.
        lock(&out.shared.pending).sending = true;
        out.flush_newest();
        assert_eq!(sent_by_now(&out, 1), 1);
        let mut rx = MotionFilter::new(client.udp_rx_key());
        let mut got = Vec::new();
        for d in datagrams(&sock) {
            if let Ok(m) = rx.open(&d) {
                got.extend(rx.passed().iter().map(|m| m.x / 9));
                got.push(m.x / 9);
            }
        }
        got.dedup();
        assert_eq!(got, Vec::from_iter(1..=200));
    }

    /// Read in one go, as after a while the capture did not run.
    #[test]
    fn direct_a_long_stroke_goes_out_whole_in_few_datagrams_though_some_are_lost() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        take_strokes(&out, true);
        out.set_direct();
        button(&mut out, true);
        // As far apart as a fast mouse with a high rate makes them.
        for x in 1..=1000 {
            out.send(x * 9, x * 7, (x as u8, 3));
            if out.fills_a_trail() {
                out.flush_newest();
            }
        }
        assert_eq!(
            sent_by_now(&out, 1000 / TRAIL_HALF as u64),
            1000 / TRAIL_HALF as u64
        );
        out.flush();
        let sent = datagrams(&sock);
        // Which of the long trails each ends, by its position: the last one may
        // go out again before the next.
        let mut rx = MotionFilter::new(client.udp_rx_key());
        let nth = |m: proto::Motion| m.x / 9 / TRAIL_HALF as i32;
        let nth: Vec<i32> = (sent.iter().map(|d| rx.open(d).map_or(0, nth))).collect();
        for lost in [None, Some(0), Some(1)] {
            let mut rx = MotionFilter::new(client.udp_rx_key());
            let mut got = Vec::new();
            for (d, n) in sent.iter().zip(&nth) {
                // Never the last of those: the stroke goes on after it.
                if (1..=6).contains(n) && lost == Some(n % 2) {
                    continue;
                }
                if let Ok(m) = rx.open(d) {
                    got.extend(rx.passed().iter().map(|m| m.x));
                    got.push(m.x);
                }
            }
            got.dedup();
            assert_eq!(got, Vec::from_iter((1..=1000).map(|x| x * 9)), "{lost:?}");
        }
    }

    #[test]
    fn direct_sends_re_send_the_last_position_and_never_an_older_one_after_a_newer() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        out.set_direct();
        direct_stroke(&mut out);
        let got = arrivals(&mut rx, &out, 0);
        // Re-sends during the stroke (a test thread slept past 3 ms) and
        // after it never put the cursor back.
        assert!(got.windows(2).all(|w| w[0].x <= w[1].x), "{got:?}");
        let last: Vec<_> = got.iter().filter(|m| (m.x, m.y) == (49, 7)).collect();
        assert_eq!(last.len(), 1 + RESEND_AFTER.len(), "{got:?}");
        for (m, after) in last[1..].iter().zip(re_sends(&out)) {
            let gap = Duration::from_micros(u64::from(m.t_us.wrapping_sub(last[0].t_us)));
            assert!(gap + STAMP_LATE >= after, "{gap:?} < {after:?}");
        }
        assert_eq!(out.sent(), 50);
        let resent = out.shared.resent.load(Ordering::Relaxed);
        assert_eq!(out.sent() + resent, got.len() as u64);

        // At rest the thread sleeps until the next move.
        let wakes = out.shared.wakes.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(200));
        assert!(out.shared.wakes.load(Ordering::Relaxed) <= wakes + STRAY_WAKES);

        // The next move goes out and wakes it for its re-sends.
        let before = got.len() as u64;
        out.send(60, 7, (0, 0));
        out.flush();
        let got = arrivals(&mut rx, &out, before);
        assert_eq!(got.len(), 1 + RESEND_AFTER.len(), "{got:?}");
        assert!(got.iter().all(|m| (m.x, m.y) == (60, 7)), "{got:?}");
    }

    #[test]
    fn direct_a_new_selection_sends_the_kept_position_without_re_sends() {
        let once = || {
            let sock = client_socket(Duration::from_millis(300));
            let (mut out, client) = motion_out(&sock);
            let mut rx = client.motion_receiver(sock);
            out.set_direct();
            out.send(5, 7, (0, 0));
            out.select(1);
            let got = arrivals(&mut rx, &out, 0);
            assert!(!got.is_empty());
            assert!(got.iter().all(|m| (m.x, m.y) == (5, 7)), "{got:?}");
            got.len() == 1 && out.shared.resent.load(Ordering::Relaxed) == 0
        };
        // One goes out again when this thread loses its turn for that long
        // after the position went, before the new selection is known.
        assert!((0..5).any(|_| once()), "sent again each time");
    }

    #[test]
    fn direct_a_kept_position_goes_out_when_the_sender_ends() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        out.set_direct();
        out.send(9, 7, (0, 0));
        drop(out);
        let (m, _) = rx.recv().unwrap();
        assert_eq!((m.x, m.y), (9, 7));
    }

    /// The x of each position in `got`, each once: re-sends of the last one
    /// go out between and after.
    fn xs(got: &[proto::Motion]) -> Vec<i32> {
        let mut xs: Vec<i32> = got.iter().map(|m| m.x).collect();
        xs.dedup();
        xs
    }

    #[test]
    fn every_position_of_a_fast_stroke_goes_out_though_the_sender_stalls() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        // Read as they come: not every system's socket buffer holds them all.
        // A pause longer than the read timeout is not the end while the
        // stroke is still being made, as this thread may wait for its turn.
        let made = Arc::new(AtomicBool::new(false));
        let all_made = made.clone();
        let reader = thread::spawn(move || {
            let mut got = Vec::new();
            loop {
                let ended = all_made.load(Ordering::Relaxed);
                match rx.recv() {
                    Ok((m, _)) => got.push(m),
                    Err(_) if ended => return got,
                    Err(_) => {}
                }
            }
        });
        // Keeps the sessions from the sender for 6 positions out of every
        // 20, as a thread that does not get its turn at once. Held here
        // rather than by a thread of its own, so a busy machine cannot skip
        // the stalls.
        let targets = out.targets.clone();
        let mut held = None;
        // 2000 positions a second, as a fast mouse moved quickly. Not more
        // than Linux keeps for a reader that does not get its turn (278).
        let n = 240;
        let start = Instant::now();
        for x in 0..n {
            match x % 20 {
                4 => held = Some(lock(&targets.targets)),
                10 => held = None,
                _ => {}
            }
            // On a busy machine the sender may not run for longer than the
            // queue lasts, which drops by design: not what is looked at here.
            while held.is_none() && lock(&out.shared.pending).queue.len() > QUEUE_MAX / 2 {
                thread::sleep(Duration::from_micros(100));
            }
            out.send(x, 7, (0, 0));
            let due = start + Duration::from_micros(500 * (x as u64 + 1));
            thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        drop(held);
        made.store(true, Ordering::Relaxed);
        // The reader stops once nothing came for its read timeout, after
        // the re-sends of the last position.
        let got = xs(&reader.join().unwrap());
        let lost = (0..n).filter(|x| !got.contains(x)).count();
        assert_eq!(
            lost,
            0,
            "{lost} of {n} positions never came ({} dropped unsent)",
            out.dropped()
        );
        assert_eq!(got, (0..n).collect::<Vec<_>>());
        assert_eq!(out.send_errors(), 0);
        assert!(out.behind() > 0, "the sender never fell behind");
        assert_eq!(out.dropped(), 0);
    }

    #[test]
    fn a_sender_kept_back_long_sends_the_newest_positions_it_holds() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        let n = QUEUE_MAX as i32 + 10;
        let targets = out.targets.clone();
        let held = lock(&targets.targets);
        // The thread may have taken the first one before it waits.
        out.send(-1, 7, (0, 0));
        thread::sleep(Duration::from_millis(20));
        for x in 0..n {
            out.send(x, 7, (0, 0));
        }
        drop(held);
        let got = xs(&arrivals(&mut rx, &out, 0));
        let kept: Vec<i32> = (10..n).collect();
        assert!(got.ends_with(&kept), "{got:?}");
        assert!(got.len() <= kept.len() + 1, "{got:?}");
        assert!((10..=11).contains(&out.dropped()), "{}", out.dropped());
        assert_eq!(out.send_errors(), 0);
    }

    fn sent_now(out: &MotionOut) -> u64 {
        out.shared.sent_now.load(Ordering::Relaxed)
    }

    /// The client of session 1 takes strokes, with fractions or not.
    pub(crate) fn take_strokes(out: &MotionOut, fine: bool) {
        let targets = lock(&out.targets.targets);
        let t = targets.get(&1).unwrap();
        t.strokes.store(true, Ordering::Relaxed);
        t.fine.store(fine, Ordering::Relaxed);
    }

    fn button(out: &mut MotionOut, down: bool) -> Msg {
        out.place(Msg::Button {
            button: proto::BUTTON_LEFT,
            down,
        })
    }

    /// Where a button message says it was made, how many positions came
    /// before it, and the x of those of its trail.
    fn made(m: Msg) -> ((i32, i32, Frac), u64, Vec<i32>) {
        match m {
            Msg::ButtonAt {
                at, before, trail, ..
            } => (
                (at.x, at.y, at.frac),
                before,
                trail.iter().map(|s| s.x).collect(),
            ),
            m => panic!("{m:?}"),
        }
    }

    #[test]
    fn a_client_of_an_older_version_gets_buttons_and_motions_as_before() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, _client) = motion_out(&sock);
        out.place(Msg::Enter { x: 1, y: 7 });
        let down = button(&mut out, true);
        assert!(matches!(down, Msg::Button { down: true, .. }), "{down:?}");
        out.send(3, 7, (0, 0));
        assert!(
            datagrams(&sock)
                .iter()
                .all(|d| d.len() == MOTION_PACKET_LEN)
        );
        let up = button(&mut out, false);
        assert!(matches!(up, Msg::Button { down: false, .. }), "{up:?}");
    }

    #[test]
    fn a_button_says_where_it_was_made_and_what_came_before() {
        let sock = client_socket(Duration::from_millis(100));
        let (mut out, _client) = motion_out(&sock);
        take_strokes(&out, false);
        out.place(Msg::Enter { x: 1, y: 7 });
        // Not moved since the Enter.
        let ((x, y, _), before, trail) = made(button(&mut out, true));
        assert_eq!((x, y, before, trail), (1, 7, 0, vec![]));
        button(&mut out, false);
        // The numbers go on through re-sends: how many went out depends
        // on the time.
        out.send(3, 7, (128, 0));
        let (at, a, trail) = made(button(&mut out, true));
        assert_eq!((at, trail), ((3, 7, (0, 0)), vec![]));
        assert!(a >= 1);
        out.send(4, 7, (0, 0));
        out.send(5, 7, (0, 0));
        let (at, b, mut trail) = made(button(&mut out, false));
        assert_eq!(at, (5, 7, (0, 0)));
        assert_eq!(b - a, trail.len() as u64);
        trail.dedup();
        assert!(trail == [4, 5] || trail == [3, 4, 5], "{trail:?}");
        // The next stroke has nothing of this one, nor of one on another
        // screen.
        assert_eq!(made(button(&mut out, true)).2, []);
        out.send(6, 7, (0, 0));
        out.select(1);
        out.place(Msg::Enter { x: 9, y: 9 });
        let (at, _, trail) = made(button(&mut out, true));
        assert_eq!((at, trail), ((9, 9, (0, 0)), vec![]));
        take_strokes(&out, true);
        out.send(9, 9, (64, 1));
        assert_eq!(made(button(&mut out, false)).0, (9, 9, (64, 1)));
    }

    /// The x of each position a client takes from `sock` when only the
    /// datagrams `keep` picks come, each number once.
    pub(crate) fn taken(
        sock: &UdpSocket,
        client: &Conn,
        keep: impl Fn(&proto::Motion) -> bool,
    ) -> Vec<i32> {
        let mut peek = MotionFilter::new(client.udp_rx_key());
        let mut rx = MotionFilter::new(client.udp_rx_key());
        let mut got = Vec::new();
        for d in datagrams(sock) {
            if keep(&peek.open(&d).unwrap()) {
                let m = rx.open(&d).unwrap();
                assert!(m.held);
                got.extend(rx.passed().iter().map(|m| (m.index, m.x)));
                got.push((m.index, m.x));
            }
        }
        assert!(got.windows(2).all(|w| w[0].0 < w[1].0), "{got:?}");
        let mut xs: Vec<i32> = got.iter().map(|g| g.1).collect();
        xs.dedup();
        xs
    }

    #[test]
    fn a_position_says_which_button_it_came_after_and_brings_only_those_after_it() {
        for direct in [false, true] {
            let sock = client_socket(Duration::from_millis(100));
            let (mut out, client) = motion_out(&sock);
            if direct {
                out.set_direct();
            }
            take_strokes(&out, false);
            out.place(Msg::Enter { x: 0, y: 7 });
            let mut counts = Vec::new();
            for (n, (button, down)) in [
                (proto::BUTTON_LEFT, true),
                (proto::BUTTON_RIGHT, true),
                (proto::BUTTON_RIGHT, false),
            ]
            .into_iter()
            .enumerate()
            {
                let m = out.place(Msg::Button { button, down });
                let Msg::ButtonAt { count, trail, .. } = m else {
                    panic!("{m:?}");
                };
                counts.push(count);
                // The button has all of the stroke.
                assert_eq!(trail.iter().any(|s| s.x == 1), n > 0, "{trail:?}");
                for x in 1..=3 {
                    out.send(n as i32 * 10 + x, 7, (0, 0));
                }
                out.flush();
            }
            assert_eq!(counts, [1, 2, 3]);
            // Of each three only the last one comes, of the first none: the
            // second button brings those.
            let mut rx = MotionFilter::new(client.udp_rx_key());
            let mut peek = MotionFilter::new(client.udp_rx_key());
            let mut got = Vec::new();
            for d in datagrams(&sock) {
                if matches!(peek.open(&d).unwrap().x, 13 | 23) {
                    let m = rx.open(&d).unwrap();
                    got.extend(rx.passed().iter().chain([&m]).map(|m| (m.count, m.x)));
                }
            }
            // On a busy computer the place a button was made at may go out
            // again after it: a move to where the cursor is.
            got.retain(|&(c, x)| x != (i32::from(c) - 2) * 10 + 3);
            got.dedup();
            let want = [2, 3].map(|c| [1, 2, 3].map(|x| (c, (i32::from(c) - 1) * 10 + x)));
            assert_eq!(got, want.concat(), "direct {direct}");
        }
    }

    #[test]
    fn a_stroke_comes_whole_though_most_of_its_datagrams_are_lost() {
        for direct in [false, true] {
            let sock = client_socket(Duration::from_millis(300));
            let (mut out, client) = motion_out(&sock);
            if direct {
                out.set_direct();
            }
            take_strokes(&out, true);
            out.place(Msg::Enter { x: 0, y: 7 });
            button(&mut out, true);
            for x in 1..=60 {
                out.send(x, 7, (0, 0));
                out.flush();
            }
            let got = taken(&sock, &client, |m| m.x % 16 == 0 || m.x == 60);
            assert_eq!(got, Vec::from_iter(1..=60), "direct {direct}");
        }
    }

    #[test]
    fn a_source_that_fails_is_not_logged_on_the_thread_that_sends() {
        let sock = client_socket(Duration::from_millis(500));
        let (mut out, _client) = motion_out(&sock);
        out.set_direct();
        // For documentation, and not here: a container network may use one.
        // Binding tells nothing where `net.ipv4.ip_nonlocal_bind` is set.
        let tx = UdpSocket::bind("0.0.0.0:0").unwrap();
        let gone = [[192, 0, 2, 1], [198, 51, 100, 1], [203, 0, 113, 1]]
            .map(std::net::IpAddr::from)
            .into_iter()
            .find(|ip| proto::sock::send_from(&tx, b"", *ip, sock.local_addr().unwrap()).is_err());
        let Some(gone) = gone else {
            // Wine sends from any address.
            eprintln!("skipped: no address found that sending from fails");
            return;
        };
        lock(&out.targets.targets)
            .get_mut(&1)
            .unwrap()
            .sender
            .set_source(gone);
        let (tx, logged) = mpsc::channel();
        log_through(Some(tx));
        // The flush holds the queue as it sends.
        out.send(5, 6, (0, 0));
        out.flush();
        log_through(None);
        assert_eq!(sent_by_now(&out, 1), 1);
        assert!(logged.try_recv().is_err(), "logged here");
        // The thread takes it with the first re-send.
        let resent = || out.shared.resent.load(Ordering::Relaxed) > 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !resent() {
            assert!(Instant::now() < deadline, "no re-send");
            thread::sleep(Duration::from_millis(1));
        }
        let failed = lock(&out.targets.targets)
            .get_mut(&1)
            .unwrap()
            .sender
            .take_source_failure();
        assert!(failed.is_none(), "taken to be logged");
    }

    #[test]
    fn a_new_address_is_logged_with_no_lock_held_that_motion_waits_for() {
        // Without a read timeout: only one keepalive comes, and Windows may
        // lose it as one ends (see `a_lost_last_position_is_made_up_for`).
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = udp.local_addr().unwrap();
        // Not connected, as it sends: macOS refuses `send_to` on one that is.
        let sock = client_socket(Duration::from_millis(300));
        let (_out, client) = motion_out_to(sock.local_addr().unwrap(), |_| true);
        let peer = Arc::new(PeerSlot {
            changed: AtomicBool::new(false),
            addr: Mutex::new(to),
        });
        let punchers = Punchers::default();
        lock(&punchers).insert(
            1,
            Puncher {
                ip: to.ip(),
                // The client's own keepalives, opened as the server does.
                filter: MotionFilter::new(client.udp_tx_key()),
                peer: peer.clone(),
                fine: Arc::default(),
                strokes: Arc::default(),
                notes: Arc::default(),
                late: Arc::default(),
                hub: mpsc::channel().0,
                pulse: Arc::default(),
                says: MotionFilter::new(client.input_rx_key()),
                input: Arc::default(),
                asks: mpsc::channel().0,
                aside: LastHeard::new(),
            },
        );
        let stop = Arc::new(AtomicBool::new(false));
        let (said, lines) = mpsc::channel();
        let thread = {
            let (punchers, peer, stop) = (punchers.clone(), peer.clone(), stop.clone());
            thread::spawn(move || {
                let held = punchers.clone();
                LOGGED.set(Some(Box::new(move || {
                    let free = try_lock(&peer.addr).is_some() && try_lock(&held).is_some();
                    let _ = said.send(free);
                })));
                punch_loop(udp, punchers, stop);
            })
        };
        let mut sender = client.motion_sender(sock.try_clone().unwrap(), to);
        let mut keepalive = || {
            sender
                .send(KEEPALIVE_FRACTIONS | KEEPALIVE_STROKES, 0)
                .unwrap();
        };
        keepalive();
        let free: Vec<bool> = (0..3)
            .map(|_| lines.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        stop.store(true, Ordering::Release);
        // Ends its wait.
        keepalive();
        thread.join().unwrap();
        assert_eq!(free, [true; 3]);
        assert_eq!(*lock(&peer.addr), sock.local_addr().unwrap());
    }

    #[test]
    fn the_hub_hears_of_a_helper_once_motion_gets_to_it() {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_read_timeout(Some(PUNCH_POLL)).unwrap();
        let to = udp.local_addr().unwrap();
        // Not connected, as it sends: macOS refuses `send_to` on one that is.
        let sock = client_socket(Duration::from_millis(300));
        let (_out, client) = motion_out_to(sock.local_addr().unwrap(), |_| true);
        let peer = Arc::new(PeerSlot {
            changed: AtomicBool::new(false),
            addr: Mutex::new(to),
        });
        let (hub, hears) = mpsc::channel();
        let punchers = Punchers::default();
        lock(&punchers).insert(
            1,
            Puncher {
                ip: to.ip(),
                filter: MotionFilter::new(client.udp_tx_key()),
                peer: peer.clone(),
                fine: Arc::default(),
                strokes: Arc::default(),
                notes: Arc::default(),
                late: Arc::default(),
                hub,
                pulse: Arc::default(),
                says: MotionFilter::new(client.input_rx_key()),
                input: Arc::default(),
                asks: mpsc::channel().0,
                aside: LastHeard::new(),
            },
        );
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            thread::spawn(move || punch_loop(udp, punchers, stop))
        };
        // Where its motion goes cannot be noted yet.
        let addr = lock(&peer.addr);
        let mut sender = client.motion_sender(sock.try_clone().unwrap(), to);
        sender.send(KEEPALIVE_HELPER, 0).unwrap();
        let early = hears.recv_timeout(Duration::from_millis(300));
        drop(addr);
        assert!(early.is_err(), "told before motion gets there");
        let told = hears.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(told, Event::HelperTaken(1)));
        assert_eq!(*lock(&peer.addr), sock.local_addr().unwrap());
        stop.store(true, Ordering::Release);
        // Ends its wait.
        sender.send(KEEPALIVE_HELPER, 0).unwrap();
        thread.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_keepalive_that_comes_as_a_wait_ends_is_not_lost() {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_read_timeout(Some(PUNCH_POLL)).unwrap();
        let to = udp.local_addr().unwrap();
        let sock = client_socket(Duration::from_millis(300));
        let (_out, client) = motion_out(&sock);
        let peer = Arc::new(PeerSlot {
            changed: AtomicBool::new(false),
            addr: Mutex::new(to),
        });
        let punchers = Punchers::default();
        lock(&punchers).insert(
            1,
            Puncher {
                ip: to.ip(),
                filter: MotionFilter::new(client.udp_tx_key()),
                peer: peer.clone(),
                fine: Arc::default(),
                strokes: Arc::default(),
                notes: Arc::default(),
                late: Arc::default(),
                hub: mpsc::channel().0,
                pulse: Arc::default(),
                says: MotionFilter::new(client.input_rx_key()),
                input: Arc::default(),
                asks: mpsc::channel().0,
                aside: LastHeard::new(),
            },
        );
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            thread::spawn(move || punch_loop(udp, punchers, stop))
        };
        // Each from another port than the one before, which tells that it
        // was heard.
        let ports = [(); 2].map(|_| UdpSocket::bind("127.0.0.1:0").unwrap());
        let key = client.udp_tx_key();
        proto::prio::raise_current_thread_aside("keepalives");
        let mut heard = 0;
        for i in 0..12 {
            let from = &ports[i % 2];
            from.send_to(&key.seal(i as u64, 0, 0, 0), to).unwrap();
            // Ends on the same tick as the wait, where a sleep has a finer
            // timer.
            thread::park_timeout(PUNCH_POLL);
            heard += usize::from(*lock(&peer.addr) == from.local_addr().unwrap());
        }
        stop.store(true, Ordering::Release);
        thread.join().unwrap();
        assert_eq!(heard, 12);
    }

    #[test]
    fn positions_dropped_before_they_went_out_go_with_the_next_ones() {
        let n = QUEUE_MAX as i32 + 30;
        for direct in [false, true] {
            let sock = client_socket(Duration::from_millis(300));
            let (mut out, client) = motion_out(&sock);
            if direct {
                out.set_direct();
            }
            take_strokes(&out, false);
            out.place(Msg::Enter { x: 0, y: 7 });
            button(&mut out, true);
            let targets = out.targets.clone();
            let held = lock(&targets.targets);
            for x in 1..=n {
                out.send(x, 7, (0, 0));
            }
            drop(held);
            out.flush();
            assert!(out.dropped() >= 29, "{}", out.dropped());
            let got = taken(&sock, &client, |_| true);
            assert_eq!(got, Vec::from_iter(1..=n), "direct {direct}");
        }
    }

    #[test]
    fn a_stroke_datagram_goes_back_no_further_than_the_reach() {
        let mut p = Pending {
            line: Some(Line {
                fine: Arc::default(),
                strokes: Arc::new(AtomicBool::new(true)),
                next: Arc::default(),
            }),
            buttons: 1,
            ..Pending::default()
        };
        let start = Instant::now();
        let mut back = |every: Duration| {
            p.trail.clear();
            let mut out = Vec::new();
            for i in 0..300 {
                let q = p.number(1, (i, 0), (0, 0), start + every * i as u32);
                p.trail_of(&q, &mut out);
            }
            assert_eq!(out.last().unwrap().x, 298);
            out.len()
        };
        assert_eq!(back(Duration::from_millis(2)), 32);
        assert_eq!(back(Duration::from_millis(8)), REACH.least);
        assert_eq!(back(Duration::from_micros(125)), REACH.most);
        assert_eq!(p.trail.len(), TRAIL_MOST);
        // A number not known to be of the stroke ends the trail.
        p.line
            .as_ref()
            .unwrap()
            .next
            .fetch_add(1, Ordering::Relaxed);
        let q = p.number(1, (300, 0), (0, 0), start);
        let mut out = Vec::new();
        p.trail_of(&q, &mut out);
        assert_eq!(out, []);
    }

    #[test]
    fn a_free_socket_is_writable() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(writable(&sock));
    }

    #[test]
    fn a_move_goes_out_on_the_calling_thread_when_nothing_can_wait() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        out.send(3, 7, (0, 0));
        assert_eq!(sent_now(&out), 1);
        assert_eq!(out.sent(), 1);
        assert!(lock(&out.shared.pending).queue.is_empty());
        let got = arrivals(&mut rx, &out, 0);
        // The thread still sends its re-sends.
        assert_eq!(got.len(), 1 + RESEND_AFTER.len(), "{got:?}");
        assert!(got.iter().all(|m| (m.x, m.y) == (3, 7)), "{got:?}");
        assert_eq!(out.send_errors(), 0);
    }

    #[test]
    fn a_move_goes_to_the_thread_when_the_socket_is_full() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        lock(&out.targets.targets).get_mut(&1).unwrap().full = true;
        out.send(4, 7, (0, 0));
        assert_eq!(sent_now(&out), 0);
        let got = arrivals(&mut rx, &out, 0);
        assert_eq!(xs(&got), [4], "{got:?}");
        assert_eq!(out.sent(), 1);

        // Once there is room again it goes out on the calling thread.
        lock(&out.targets.targets).get_mut(&1).unwrap().full = false;
        out.send(5, 7, (0, 0));
        assert_eq!(sent_now(&out), 1);
    }

    #[test]
    fn positions_still_waiting_do_not_follow_the_cursor_to_where_it_went() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        out.set_direct();
        out.send(1, 7, (0, 0));
        out.flush();
        let targets = out.targets.clone();
        let held = lock(&targets.targets);
        for x in 2..=40 {
            out.send(x, 7, (0, 0));
        }
        out.flush();
        // Home, and back to the same client elsewhere.
        out.select(1);
        drop(held);
        out.send(900, 7, (0, 0));
        out.flush();
        let got = xs(&arrivals(&mut rx, &out, 0));
        // The thread may have had one in hand.
        assert!(got.len() <= 3 && got.last() == Some(&900), "{got:?}");
    }

    #[test]
    fn a_flush_does_not_wait_for_the_socket() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        out.set_direct();
        out.send(1, 7, (0, 0));
        out.flush();
        assert_eq!(out.sent(), 1);
        // As the thread holds them while a send waits for room.
        let targets = out.targets.clone();
        let (go, wait) = mpsc::channel::<()>();
        let (stuck, is_stuck) = mpsc::channel();
        let sending = thread::spawn(move || {
            let _held = lock(&targets.targets);
            stuck.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(2));
        });
        is_stuck.recv().unwrap();
        let start = Instant::now();
        for x in 2..=4 {
            out.send(x, 7, (0, 0));
            out.flush();
        }
        let took = start.elapsed();
        go.send(()).unwrap();
        sending.join().unwrap();
        assert!(took < Duration::from_millis(500), "{took:?}");
        let got = arrivals(&mut rx, &out, 0);
        let mut order = xs(&got);
        order.dedup();
        assert_eq!(order, [1, 2, 3, 4], "{got:?}");
        assert_eq!(out.sent(), 4);
    }

    #[test]
    fn a_move_goes_to_the_thread_while_another_holds_the_sessions() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        let targets = out.targets.clone();
        let held = lock(&targets.targets);
        let start = Instant::now();
        out.send(1, 7, (0, 0));
        out.send(2, 7, (0, 0));
        assert!(start.elapsed() < Duration::from_millis(50));
        assert_eq!(sent_now(&out), 0);
        drop(held);
        let got = arrivals(&mut rx, &out, 0);
        assert_eq!(xs(&got), [1, 2], "{got:?}");
        assert_eq!(out.sent(), 2);
    }

    #[test]
    fn a_move_waits_behind_the_one_the_thread_is_sending() {
        let sock = client_socket(Duration::from_millis(300));
        let (mut out, client) = motion_out(&sock);
        let mut rx = client.motion_receiver(sock);
        // As the thread marks it while it sends with `pending` let go.
        lock(&out.shared.pending).sending = true;
        out.send(8, 7, (0, 0));
        assert_eq!(sent_now(&out), 0);
        lock(&out.shared.pending).sending = false;
        let got = arrivals(&mut rx, &out, 0);
        assert_eq!(xs(&got), [8], "{got:?}");
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// [`lock`] when no other thread holds `m`, else `None`.
fn try_lock<T>(m: &Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

/// The most characters of a client's name that are kept: longer than any
/// host name, and short enough for the log lines that have it.
const CLIENT_NAME_MAX: usize = 255;
/// The most of them the tray and the info window show of each client.
const SHOWN_NAME_MAX: usize = 64;

/// What a client's `Hello` said.
struct Greeting {
    size: edge::Size,
    name: String,
    scale_pct: u16,
    monitors: layout::Monitors,
    /// Its Floe version.
    app: String,
    /// It is the client's input helper.
    helper: bool,
}

/// Reads `Hello`, answers `Welcome` with session `id`, which the client's
/// file channel names, and returns what the client said of itself.
fn greet(conn: &mut Conn, id: u64) -> Result<Greeting, ServerError> {
    let (version, w, h, name, scale_pct, monitors, app, helper) = match conn.recv()? {
        Msg::Hello {
            version,
            screen_w,
            screen_h,
            name,
            scale_pct,
            monitors,
            app,
            helper,
        } => (
            version, screen_w, screen_h, name, scale_pct, monitors, app, helper,
        ),
        other => {
            return Err(ServerError::Protocol(format!(
                "expected Hello, got {}",
                msg_name(&other)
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
        session_id: id,
        app: proto::APP_VERSION.into(),
    })?;
    let scale_pct = if (50..=400).contains(&scale_pct) {
        scale_pct
    } else {
        100
    };
    let monitors = layout::Monitors::new(&monitors);
    let name: String = name.chars().take(CLIENT_NAME_MAX).collect();
    log!(
        "client {name:?}{} Floe {}, {}, screen {w}x{h}, scale {scale_pct}%, {} monitor(s)",
        if helper { " (its input helper)" } else { "" },
        clip::said(&app),
        conn.cipher(),
        monitors.len()
    );
    let app = proto::plain(&app, proto::APP_MAX);
    let size = edge::Size {
        w: w as i32,
        h: h as i32,
    };
    Ok(Greeting {
        size,
        name,
        scale_pct,
        monitors,
        app,
        helper,
    })
}

/// What [`punch_loop`] needs to learn one client's motion address, and
/// whether it takes positions with fractions, and strokes.
struct Puncher {
    ip: IpAddr,
    filter: MotionFilter,
    peer: Arc<PeerSlot>,
    fine: Arc<AtomicBool>,
    strokes: Arc<AtomicBool>,
    /// The connection takes `Msg::Helper` ([`KEEPALIVE_HELPER`]); the hub
    /// hears of a change ([`Event::HelperTaken`]).
    notes: Arc<AtomicBool>,
    /// The connection takes `Msg::Late` ([`KEEPALIVE_LATE`]).
    late: Arc<AtomicBool>,
    hub: mpsc::Sender<Event>,
    pulse: Arc<Mutex<Pulse>>,
    /// What it says of the control messages in datagrams, and where that
    /// goes ([`InputSender`]).
    says: MotionFilter,
    input: Arc<InputPeer>,
    /// To its session: what it asks there is answered as a ping over TCP is.
    asks: mpsc::Sender<Event>,
    /// When it was last heard in datagrams.
    aside: LastHeard,
}

type Punchers = Arc<Mutex<HashMap<u64, Puncher>>>;

/// Learns each client's motion address from authentic datagrams it sends to the
/// server port, for clients whose UDP port differs from the server port. One
/// thread reads them for every session, trying the keys of the sessions from
/// the sender's address. A client that takes positions with fractions says
/// so in these keepalives ([`KEEPALIVE_FRACTIONS`]), and so does one that
/// takes strokes ([`KEEPALIVE_STROKES`]) and a connection that takes
/// `Msg::Helper` ([`KEEPALIVE_HELPER`]). A client that takes the control
/// messages in datagrams says so, and what of them it has, from another port
/// and under another key.
fn punch_loop(socket: UdpSocket, punchers: Punchers, stop: Arc<AtomicBool>) {
    let mut buf = [0u8; MOTION_PACKET_LEN + 1];
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        // The receive timeout does the waiting elsewhere.
        #[cfg(windows)]
        if !proto::sock::readable_within(&socket, PUNCH_POLL) {
            continue;
        }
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
        // Logged once the locks are let go of: motion waits for `addr`.
        let mut said = Vec::new();
        let mut punchers = lock(&punchers);
        let Some((id, p, m)) = punchers
            .iter_mut()
            .filter(|(_, p)| p.ip == src.ip())
            .find_map(|(id, p)| p.filter.open(&buf[..n]).ok().map(|m| (*id, p, m)))
        else {
            let new = punchers
                .values_mut()
                .filter(|p| p.ip == src.ip())
                .find_map(|p| {
                    let m = p.says.open(&buf[..n]).ok()?;
                    p.aside.touch();
                    let (new, asks) = p.input.heard(src, &m);
                    if let Some(n) = asks {
                        let pong = Msg::Pong { t_us: n.into() };
                        let _ = p.asks.send(Event::Send(pong));
                    }
                    Some(new)
                });
            drop(punchers);
            if new == Some(true) {
                log!("keys and buttons go to {src} in datagrams too");
            }
            continue;
        };
        p.aside.touch();
        let fine = m.x & KEEPALIVE_FRACTIONS != 0;
        if p.fine.swap(fine, Ordering::Relaxed) != fine {
            said.push(format!(
                "motion to {src} goes with fractions of a pixel: {fine}"
            ));
        }
        let strokes = m.x & KEEPALIVE_STROKES != 0;
        if p.strokes.swap(strokes, Ordering::Relaxed) != strokes {
            said.push(format!(
                "buttons to {src} go with where the cursor is: {strokes}"
            ));
        }
        let notes = m.x & KEEPALIVE_HELPER != 0;
        let taken = p.notes.swap(notes, Ordering::AcqRel) != notes;
        p.late.store(m.x & KEEPALIVE_LATE != 0, Ordering::Release);
        let mut again = false;
        if m.y & (KEEPALIVE_BEAT | KEEPALIVE_OWN) != 0 {
            let (mut pulse, now) = (lock(&p.pulse), Instant::now());
            if m.y & KEEPALIVE_BEAT != 0 {
                pulse.beat = Some(now);
            }
            if m.y & KEEPALIVE_OWN != 0 {
                pulse.own_at = Some(now);
                again = std::mem::take(&mut pulse.own_lapsed);
            }
        }
        let mut addr = p.peer.addr.lock().unwrap_or_else(|e| e.into_inner());
        if *addr != src {
            *addr = src;
            p.peer.changed.store(true, Ordering::Release);
            said.push(format!("motion goes to {src}"));
        }
        drop(addr);
        // Once motion gets there: the hub sends some at once ([`Hub::probe`]).
        if taken {
            let _ = p.hub.send(Event::HelperTaken(id));
        }
        if again {
            let _ = p.hub.send(Event::VouchesAgain(id));
        }
        drop(punchers);
        for line in said {
            log!("{line}");
        }
    }
}

/// What every session shares.
pub(crate) struct Net {
    udp: UdpSocket,
    secret: String,
    identity: Arc<Identity>,
    /// The input helpers known, to ask one for its proof before the hub
    /// hears of it.
    pins: Option<HelperPins>,
    hub: mpsc::Sender<Event>,
    punchers: Punchers,
    /// The hub's ([`Hub::motions`]).
    motions: Motions,
}

/// Tells the hub that a connection is at its handshake, and when that ended
/// without a client having joined.
struct Coming<'a> {
    hub: &'a mpsc::Sender<Event>,
    from: Option<IpAddr>,
}

impl Coming<'_> {
    fn tell(hub: &mpsc::Sender<Event>, from: IpAddr) -> Coming<'_> {
        let _ = hub.send(Event::Coming(from));
        Coming {
            hub,
            from: Some(from),
        }
    }

    /// The hub hears of the client itself.
    fn joined(&mut self) {
        self.from = None;
    }
}

impl Drop for Coming<'_> {
    fn drop(&mut self) {
        if let Some(from) = self.from {
            let _ = self.hub.send(Event::CameNot(from));
        }
    }
}

/// Whether the connection `conn`, which said `Hello` under `name`, proved to
/// be that client's input helper; an error says why it is none, and is to be
/// closed. Where a helper's key is known for the name (`pins`), one that says
/// it is the helper has to prove so with its first message: a program of the
/// client's user holds the pairing secret too. Where none is known yet, the
/// hub takes the first proof that comes ([`Event::ProofFrom`]). That it was
/// taken is for the caller to say, through the [`Outlet`]: the client counts
/// it among the messages after `Welcome`.
fn proof_of(
    conn: &mut Conn,
    pins: Option<&HelperPins>,
    name: &str,
    helper: bool,
) -> Result<bool, String> {
    let Some(pins) = pins.filter(|_| helper) else {
        return Ok(false);
    };
    let known = match pins.expected(name) {
        Ok(Some(known)) => known,
        Ok(None) => return Ok(false),
        Err(e) => return Err(format!("cannot read the input helpers known ({e})")),
    };
    let _ = conn.set_read_timeout(Some(PROOF_WAIT));
    let proved = match conn.recv() {
        Ok(Msg::Helper(HelperNote::Proof { key, sig })) => {
            HelperProof { key, sig }.proves(&conn.binding(), name)
        }
        _ => return Err("it did not prove it, and the helper of that client does".into()),
    };
    if proved == Some(known) {
        return Ok(true);
    }
    let _ = conn.send(&Msg::Helper(HelperNote::Proven(false)));
    Err(match proved {
        Some(other) => format!(
            "its key is {other}, and the one known for that client is {known}. If Windows was \
             set up anew there, have this server forget the helper it knows"
        ),
        None => "its proof does not hold".into(),
    })
}

/// Serves one accepted connection until it ends, as one of the clients `hub`
/// keeps track of. `ticket` is finished once the client said Hello.
pub(crate) fn session(
    stream: TcpStream,
    net: &Net,
    ticket: filelink::Ticket,
) -> Result<(), ServerError> {
    let hub = &net.hub;
    let control = stream.try_clone_private()?;
    let mut coming = Coming::tell(hub, control.peer_addr()?.ip().to_canonical());
    proto::sock::expedite(&control);
    // The handshake reads from `stream`, and Hello comes through the reader
    // `conn` keeps: each gets the timeout on its own handle, as on Windows
    // every handle of a socket keeps a timeout of its own.
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut conn = Conn::server(stream, &net.secret, &net.identity)?;
    conn.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let id = clip::files::copy_id();
    let Greeting {
        size: client_size,
        name,
        scale_pct,
        monitors,
        app,
        helper,
    } = greet(&mut conn, id)?;
    let binding = conn.binding();
    let proven = match proof_of(&mut conn, net.pins.as_ref(), &name, helper) {
        Ok(proven) => proven,
        Err(why) => {
            ticket.finish();
            log!("client {name:?}: closed a connection that says it is its input helper: {why}");
            return Ok(());
        }
    };
    conn.set_read_timeout(None)?;
    if !ticket.finish() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "the handshake took too long").into());
    }

    if proven {
        lock(&net.motions.desk).asks(id, &name);
    }

    let client_ip = conn.peer_addr()?.ip();
    let default_peer = SocketAddr::new(client_ip, net.udp.local_addr()?.port());
    let peer = Arc::new(PeerSlot {
        changed: AtomicBool::new(false),
        addr: Mutex::new(default_peer),
    });
    let mut sender = conn.motion_sender(net.udp.try_clone_private()?, default_peer);
    let from = control.local_addr()?.ip();
    sender.set_source(from);
    let (inputs, input) = conn.input_sender(net.udp.try_clone_private()?, from);
    let fine = Arc::new(AtomicBool::new(false));
    let strokes = Arc::new(AtomicBool::new(false));
    let notes = Arc::new(AtomicBool::new(false));
    let late = Arc::new(AtomicBool::new(false));
    let pulse: Arc<Mutex<Pulse>> = Arc::default();
    let stays: Arc<AtomicBool> = Arc::default();
    let aside = LastHeard::new();
    let (tx, rx) = mpsc::channel();
    let out = Outlet {
        inputs: Arc::new(Mutex::new(inputs)),
        tx: tx.clone(),
        marks: Arc::default(),
    };
    if proven {
        out.send(Msg::Helper(HelperNote::Proven(true)));
    }
    let motion = MotionTarget {
        sender,
        peer: peer.clone(),
        fine: fine.clone(),
        strokes: strokes.clone(),
        socket: net.udp.try_clone_private()?,
        #[cfg(test)]
        full: false,
    };
    let punchers = net.punchers.clone();
    lock(&punchers).insert(
        id,
        Puncher {
            ip: client_ip,
            filter: MotionFilter::new(conn.udp_rx_key()),
            peer,
            fine,
            strokes,
            notes: notes.clone(),
            late: late.clone(),
            hub: hub.clone(),
            pulse: pulse.clone(),
            says: MotionFilter::new(conn.input_rx_key()),
            input,
            asks: tx.clone(),
            aside: aside.clone(),
        },
    );

    if helper {
        let (ready, is_ready) = mpsc::channel();
        if hub
            .send(Event::Comes(
                name.clone(),
                client_ip.to_canonical(),
                proven,
                ready,
            ))
            .is_ok()
        {
            let _ = is_ready.recv_timeout(COMES_WAIT);
        }
    }
    let (mut reader, mut writer) = conn.split();
    writer.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let heard = reader.last_heard();
    #[cfg(windows)]
    let reading = reader.raw_socket();
    let clip = Arc::new(ClipSlot::default());
    let joined = Event::Joined(Box::new(Joined {
        id,
        name: name.clone(),
        app,
        helper,
        proven,
        stays: stays.clone(),
        ip: client_ip.to_canonical(),
        size: client_size,
        scale_pct,
        monitors,
        out: out.clone(),
        clip: clip.clone(),
        motion,
        notes: notes.clone(),
        late,
        pulse: pulse.clone(),
        socket: Hangup(Some(control.try_clone_private()?)),
    }));
    coming.joined();
    if hub.send(joined).is_err() {
        // The run that accepted it is over (the settings were applied again,
        // say): the client connects to the next one.
        let _ = writer.shutdown();
        lock(&punchers).remove(&id);
        log!("client {name:?} finished its handshake after the server stopped; closed");
        return Ok(());
    }
    let reader_thread = {
        let (hub, name, answers) = (hub.clone(), name.clone(), pulse.clone());
        let motions = net.motions.clone();
        thread::spawn(move || {
            let mut joiner = ClipJoiner::new();
            let mut proves = proven;
            // It may have waited to join ([`Event::Comes`]).
            if proves {
                lock(&motions.desk).asks(id, &name);
            }
            loop {
                let event = match reader.recv() {
                    // Its place was behind another message ([`proto::Tail`]):
                    // it asks and answers nothing.
                    Ok(Msg::Ping { t_us } | Msg::Pong { t_us }) if t_us == proto::TAIL_PING => {
                        continue;
                    }
                    Ok(Msg::Pong { t_us }) => {
                        lock(&answers).pong(t_us, Instant::now());
                        if notes.load(Ordering::Acquire) {
                            let _ = hub.send(Event::Answered(id));
                        }
                        continue;
                    }
                    Ok(Msg::Bye) => {
                        lock(&answers).ended = true;
                        let _ = tx.send(Event::Closed("client said bye".into()));
                        break;
                    }
                    Ok(Msg::Ping { t_us }) => Event::Send(Msg::Pong { t_us }),
                    Ok(Msg::ClipOffer { seq, .. }) if joiner.cleared(seq) => {
                        log!(
                            "clipboard {seq} from {name:?}: emptied there before it came, dropped"
                        );
                        continue;
                    }
                    Ok(Msg::ClipOffer { seq, formats }) => {
                        let _ = hub.send(Event::ClipFrom(id, seq, formats));
                        continue;
                    }
                    Ok(Msg::ClipPart {
                        seq,
                        offset,
                        total,
                        data,
                    }) => match joiner.part(seq, offset, total, &data) {
                        Ok(whole) => {
                            if let Some(Msg::ClipOffer { seq, formats }) = whole {
                                let _ = hub.send(Event::ClipFrom(id, seq, formats));
                            }
                            Event::Send(Msg::ClipAck {
                                len: data.len() as u32,
                            })
                        }
                        Err(e) => Event::Closed(format!("bad clipboard part: {e}")),
                    },
                    Ok(Msg::ClipAck { len }) => Event::ClipAcked(len),
                    Ok(Msg::ClipClear { seq }) => {
                        if joiner.clear(seq) {
                            log!(
                                "clipboard {seq} from {name:?}: emptied there while coming, dropped"
                            );
                        } else {
                            let _ = hub.send(Event::ClipClearFrom(id, seq));
                        }
                        continue;
                    }
                    Ok(Msg::DragCancel { transfer_id }) => {
                        let _ = hub.send(Event::DragCancelFrom(id, transfer_id));
                        continue;
                    }
                    Ok(Msg::DragLanded { transfer_id, taken }) => {
                        let _ = hub.send(Event::DragLanded(Some(id), transfer_id, taken));
                        continue;
                    }
                    Ok(Msg::DragOver { side, names }) => {
                        let _ = hub.send(Event::DragOverFrom(id, side, names));
                        continue;
                    }
                    Ok(Msg::Turn { mine }) => {
                        let _ = hub.send(Event::TurnFrom(id, mine));
                        continue;
                    }
                    Ok(Msg::Helper(HelperNote::DragDone(n))) => {
                        let _ = hub.send(Event::DragDoneFrom(id, n));
                        continue;
                    }
                    Ok(Msg::Helper(HelperNote::Hears)) => {
                        let _ = hub.send(Event::Hears(id));
                        continue;
                    }
                    Ok(Msg::Helper(HelperNote::Proof { key, sig })) => {
                        // One that had to prove itself did before.
                        if helper && !proven {
                            let fp = HelperProof { key, sig }.proves(&binding, &name);
                            if fp.is_some() {
                                proves = true;
                                lock(&motions.desk).asks(id, &name);
                            }
                            let _ = hub.send(Event::ProofFrom(id, fp));
                        }
                        continue;
                    }
                    Ok(Msg::Helper(HelperNote::Own(own))) => {
                        lock(&answers).unheard += 1;
                        if proves {
                            let mut desk = lock(&motions.desk);
                            desk.asked.retain(|a| a.0 != id);
                            // What is typed goes out without the hub, which
                            // may be at something else.
                            if !own {
                                desk.other.push((id, name.clone()));
                            }
                        }
                        let _ = hub.send(Event::OwnFrom(id, own));
                        continue;
                    }
                    Ok(Msg::Helper(HelperNote::Leaves { forget })) => {
                        let _ = hub.send(Event::LeavesFrom(id, forget));
                        continue;
                    }
                    Ok(Msg::Helper(HelperNote::FilesIn(copy))) => {
                        let _ = hub.send(Event::FilesInFrom(id, copy));
                        continue;
                    }
                    Ok(Msg::Helper(HelperNote::Front { n, own_ms, only_ms })) => {
                        let own = [own_ms, only_ms].map(|ms| Duration::from_millis(ms.into()));
                        let _ = hub.send(Event::FrontFrom(id, n, own));
                        continue;
                    }
                    Ok(other) => {
                        log!("ignoring {}", msg_name(&other));
                        continue;
                    }
                    Err(e) => Event::Closed(format!("connection lost: {e}")),
                };
                let end = matches!(event, Event::Closed(_));
                if end {
                    lock(&answers).ended = true;
                }
                if tx.send(event).is_err() || end {
                    break;
                }
            }
            // Its socket stays open until this thread is joined.
            reader
        })
    };

    let result = pump(
        &rx,
        (&mut writer, &out.inputs),
        &clip,
        (&heard, &aside),
        (&pulse, &stays),
        (&name, helper),
    );
    let _ = writer.shutdown();
    lock(&punchers).remove(&id);
    lock(&pulse).ended = true;
    let _ = hub.send(Event::Gone(id));
    // On Windows a shutdown from another handle does not end a read blocked
    // in the socket: the join would wait for the client to send something or
    // for its connection to go.
    #[cfg(windows)]
    proto::sock::cancel_reads(reading);
    let _ = reader_thread.join();
    result
}

/// What the control channel takes next once nothing was queued for it: the
/// next part of the clipboard, which gets its number here, or what was queued
/// since, which got one before it. With `inputs` held, so that nothing gets a
/// number between the look and the part's: the client counts what the control
/// channel brings, and would take a key for the part and the part for a key.
fn queued_or_part(
    rx: &mpsc::Receiver<Event>,
    inputs: &Mutex<InputSender>,
    out: &mut ClipSender,
) -> Result<Event, RecvTimeoutError> {
    let mut inputs = lock(inputs);
    match rx.try_recv() {
        Ok(event) => return Ok(event),
        Err(mpsc::TryRecvError::Disconnected) => return Err(RecvTimeoutError::Disconnected),
        Err(mpsc::TryRecvError::Empty) => {}
    }
    let part = out.next().ok_or(RecvTimeoutError::Timeout)?;
    inputs.goes(&part, Instant::now(), true);
    Ok(Event::Write(part))
}

/// The client of a test whose sessions' threads are held up after each
/// `Enter` they wrote.
#[cfg(test)]
const HELD_UP: &str = "held-up";

/// Writes queued messages, the clipboard and pings until the session ends.
///
/// Messages from the hub go first; the clipboard goes in parts between them,
/// so a key never waits for more than [`proto::CLIP_WINDOW`] bytes of it. A
/// key, a button or the like with nothing after it gets a ping behind it (see
/// [`proto::Tail`]). A message with a number went through `inputs` as it was
/// queued ([`Outlet`]), for a client that takes them in datagrams; what is
/// sent again goes from here. The client is gone once [`SILENCE_TIMEOUT`] passes
/// without a byte from it, or [`HELD_UP_TIMEOUT`] while it is still heard
/// `aside`, in datagrams; but see `stays` ([`Member::stays`]).
fn pump(
    rx: &mpsc::Receiver<Event>,
    (writer, inputs): (&mut ConnWriter, &Mutex<InputSender>),
    clip: &ClipSlot,
    (heard, aside): (&LastHeard, &LastHeard),
    (pulse, stays): (&Mutex<Pulse>, &AtomicBool),
    (name, helper): (&str, bool),
) -> Result<(), ServerError> {
    proto::prio::raise_current_thread_aside("control out");
    let started = Instant::now();
    let mut every = PING_INTERVAL;
    let mut next_ping = started + every;
    let mut presses = 0;
    let mut out = ClipSender::new();
    let mut tail = proto::Tail::default();
    let mut fine = FineTimer::new(timer_period);
    loop {
        // A millisecond is one only with the fine timer.
        let now = Instant::now();
        let due = lock(inputs).due();
        let soon = due.filter(|at| *at < now + RESEND_COARSE);
        fine.hold(tail.due().is_some() || soon.is_some());
        let wait = if out.ready() {
            Duration::ZERO
        } else {
            let due = [tail.due(), due].into_iter().flatten().min();
            let next = due.map_or(next_ping, |at| at.min(next_ping));
            next.saturating_duration_since(now)
        };
        let mut event = rx.recv_timeout(wait);
        if out.ready() && matches!(event, Err(RecvTimeoutError::Timeout)) {
            event = queued_or_part(rx, inputs, &mut out);
        }
        match event {
            Ok(Event::Send(msg) | Event::Write(msg)) => {
                writer.send(&msg)?;
                // As on a busy computer: this thread gets on only after the
                // hub queued what follows, with a ping due by then.
                #[cfg(test)]
                if name == HELD_UP && matches!(msg, Msg::Enter { .. }) {
                    thread::sleep(PING_QUICK);
                }
                if matches!(msg, Msg::Pong { .. }) {
                    lock(inputs).aside(&msg);
                }
                tail.wrote(&msg, Instant::now());
                presses += match &msg {
                    // An input helper counts these as its own
                    // ([`Pressed::carries_on`]).
                    Msg::Late { presses, .. } if helper => presses.len() as u64,
                    m => u64::from(is_counted(m)),
                };
            }
            Ok(Event::PingEvery(d)) => {
                every = d;
                next_ping = next_ping.min(Instant::now() + every);
            }
            Ok(Event::PingNow) => next_ping = Instant::now(),
            Ok(Event::Clip) => {
                if let Some(offer) = clip.take() {
                    out.take_over(offer);
                }
            }
            Ok(Event::ClipAcked(len)) => out.acked(len),
            Ok(Event::Mark(n)) => lock(pulse).marked(n),
            Ok(Event::Closed(reason)) => {
                log!("client {name:?}: {reason}");
                return Ok(());
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        let now = Instant::now();
        lock(inputs).resend(now);
        if now >= next_ping {
            let silent = heard.since();
            let gone = aside.since() > SILENCE_TIMEOUT || silent > HELD_UP_TIMEOUT;
            // Not an input helper that proved itself while its client's
            // user's Floe is heard: it is kept from running, and a program
            // of the user that can do so is not given its place for it.
            if silent > SILENCE_TIMEOUT && gone && !stays.load(Ordering::Acquire) {
                log!(
                    "client {name:?} sent nothing for {:.1} s",
                    silent.as_secs_f64()
                );
                return Ok(());
            }
            let t_us = started.elapsed().as_micros() as u64;
            lock(pulse).ping(t_us, now, presses);
            let ping = Msg::Ping { t_us };
            writer.send(&ping)?;
            if silent > HELD_UP_AFTER {
                lock(inputs).aside(&ping);
            }
            tail.wrote(&ping, now);
            next_ping = now + every;
        }
        if let Some(ping) = tail.take(now) {
            writer.send(&ping)?;
        }
    }
}

/// The pings of a session and what of them was answered: whether it still
/// takes what it is sent.
#[derive(Default)]
struct Pulse {
    /// Those not answered yet, oldest first: what they said, when they went
    /// and how many keys and buttons went before them.
    waiting: VecDeque<(u64, Instant, u64)>,
    /// The newest one answered: when it went, and the keys and buttons
    /// before it.
    answered: Option<(Instant, u64)>,
    /// What the last one that went said, and the newest one answered.
    last: Option<u64>,
    newest: Option<u64>,
    /// The last [`Event::Mark`], and what the last ping before it said.
    mark: Option<(u64, Option<u64>)>,
    /// When its last answer came.
    heard: Option<Instant>,
    /// When one came after it had answered nothing for [`HANG`].
    back: Option<Instant>,
    /// When its last beat came ([`KEEPALIVE_BEAT`]).
    beat: Option<Instant>,
    /// When its last keepalive with [`KEEPALIVE_OWN`] came.
    own_at: Option<Instant>,
    /// The hub took that for too old: it is to hear of the next.
    own_lapsed: bool,
    /// How many [`HelperNote::Own`] came that the hub did not get to yet.
    unheard: u32,
    /// The client said `Bye`, or its connection ended; the hub hears of it
    /// ([`Event::Gone`]) a moment later. One that only stopped answering is
    /// still connected.
    ended: bool,
}

/// What one side tells of whether the other hangs: when the ping it answered
/// last went, its last beat, and whether it is [`Pulse::steady`].
type Answers = (Option<Instant>, Option<Instant>, bool);

impl Pulse {
    /// Until when what is typed is the user's Floe's, which is to have the
    /// input of an input helper that hangs since its last keepalive that
    /// vouches: as long as that one holds ([`QUIET`]), and not after it said
    /// something else of what is in front.
    fn covers_until(&self) -> Option<Instant> {
        self.own_at
            .map(|at| if self.unheard == 0 { at + QUIET } else { at })
    }

    fn ping(&mut self, t_us: u64, now: Instant, presses: u64) {
        self.waiting.push_back((t_us, now, presses));
        self.last = Some(t_us);
    }

    /// What the hub queued before its mark `n` is written: the pings that go
    /// from now on are behind it.
    fn marked(&mut self, n: u64) {
        self.mark = Some((n, self.last));
    }

    /// Whether the client answered a ping that went behind the hub's mark
    /// `n`: it took all that was queued before that. When a ping went does
    /// not tell: the session's thread may be at one as the hub queues more,
    /// and looks at the clock after that.
    fn past(&self, n: u64) -> bool {
        self.passed().is_some_and(|mark| mark >= n)
    }

    /// The last mark that a ping the client answered went behind, as far as
    /// is known: one before the last mark may be noted only with the next
    /// answer.
    fn passed(&self) -> Option<u64> {
        let (mark, before) = self.mark?;
        (self.newest > before).then_some(mark)
    }

    fn pong(&mut self, t_us: u64, now: Instant) {
        let long = |since: Instant| now.saturating_duration_since(since) >= HANG;
        let first = self.waiting.front().filter(|w| w.0 <= t_us);
        if let Some(&(_, at, _)) = first {
            if long(at) && self.heard.is_none_or(long) {
                self.back = Some(now);
            }
            self.heard = Some(now);
        }
        while let Some(&(t, at, presses)) = self.waiting.front()
            && t <= t_us
        {
            self.waiting.pop_front();
            self.answered = Some((at, presses));
            self.newest = Some(t);
        }
    }

    /// Whether its beats stopped while those of the client's other
    /// connection, the last of them at `other`, went on; also where one of
    /// the two sent none, which tells nothing.
    fn quiet(&self, other: Option<Instant>) -> bool {
        self.beat
            .zip(other)
            .is_none_or(|(at, o)| o.saturating_duration_since(at) >= QUIET)
    }

    /// Whether it has answered for [`HANG`], up to the ping it answered last,
    /// without a pause of that long. What held it up till then may have held
    /// the client's other connection up too, which is given as long to get on.
    fn steady(&self) -> bool {
        self.answered
            .zip(self.back)
            .is_none_or(|((at, _), back)| at.saturating_duration_since(back) >= HANG)
    }

    /// How long before the ping the client's other connection answered last,
    /// sent at `other`, one of this session's went that is unanswered. A
    /// network that is slow, or gone for a moment, holds both up alike and
    /// does not count.
    fn behind(&self, other: Option<Instant>) -> Duration {
        self.waiting
            .front()
            .zip(other)
            .map_or(Duration::ZERO, |(&(_, at, _), o)| {
                o.saturating_duration_since(at)
            })
    }
}

/// A key or button the server has a client press.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Press {
    Key(u32),
    Button(u8),
}

impl Press {
    /// The one `msg` presses (true) or lets go of.
    fn of(msg: &Msg) -> Option<(Press, bool)> {
        Some(match *msg {
            Msg::Key { code, down } => (Press::Key(code), down),
            Msg::Button { button, down } | Msg::ButtonAt { button, down, .. } => {
                (Press::Button(button), down)
            }
            _ => return None,
        })
    }

    /// [`HelperNote::HoldsKey`] or [`HelperNote::HoldsButton`].
    fn note(self, down: bool) -> Msg {
        Msg::Helper(match self {
            Press::Key(code) => HelperNote::HoldsKey { code, down },
            Press::Button(button) => HelperNote::HoldsButton { button, down },
        })
    }
}

/// Whether `msg` is one of those a session is sent in order that are counted,
/// there too: a key, a button or a wheel turn.
fn is_counted(msg: &Msg) -> bool {
    Press::of(msg).is_some() || matches!(msg, Msg::Wheel { .. })
}

/// What a session that takes `Msg::Helper` was sent down, for the client's
/// other connection to take over. Kept after the session ended until that
/// one had it: one that was killed let go of nothing.
#[derive(Clone, Default)]
struct Pressed {
    session: u64,
    /// The client.
    name: String,
    /// How many keys and buttons it was sent, up and down, and wheel turns
    /// (see [`is_counted`]), and how many of them are known to have gone in.
    sent: u64,
    known: u64,
    /// Each down, or let go of there with the `n`th of them but not known
    /// to have gone in yet.
    presses: Vec<(Press, bool, u64)>,
    /// Those not known to have gone in, oldest first (see
    /// [`Pressed::late`]).
    waiting: VecDeque<Waits>,
    /// The last that waits no more as it was too old, or there was no room:
    /// what came after it may go on without it, unlike what came after one
    /// that was for another window.
    aged: u64,
    /// The user's Floe could take them: what is typed for an administrator's
    /// window, a UAC prompt or the lock screen is for the next input helper
    /// alone ([`Hub::holds_seat`]).
    keeps: bool,
    /// The last [`HelperNote::Word`] of an input helper. The user's Floe is
    /// asked for what came after that with this one and never with an earlier
    /// one: the helper may not have heard of the last, and then none of it went
    /// in, and the user's Floe would put in twice what did by the one before.
    word: Option<u64>,
    /// How many it was sent before that: nobody else is told of those.
    base: u64,
    /// The [`Outlet::mark`] behind the word, when it got that as the input
    /// was there already: until it is known to have it, what it puts in is
    /// told by the one before.
    worded: Option<u64>,
    /// It is known to be the user's Floe's.
    user: bool,
    /// It was told that the input leaves with what is held there
    /// ([`HelperNote::Kept`]): where that comes back without having got
    /// anywhere, it is told of that again.
    kept: bool,
    /// A drag of files is on there.
    dragging: bool,
    /// The last of them sent during a drag of files: Windows may not have
    /// heard of those, though they went in (see [`Pressed::went_in`]). 0 for
    /// none.
    doubted: u64,
    /// When the input left it, until more goes there.
    left: Option<Instant>,
    /// When each of `presses` was pressed.
    began: BTreeMap<Press, Instant>,
    /// Those of them that an earlier session was sent, which the user's Floe may
    /// be told of: it had them itself, or the helper that did vouched for what
    /// was in front then ([`Hub::vouched`]). That one's word is gone with it.
    users: BTreeSet<Press>,
    /// Since when the next input helper is waited for in place of this one,
    /// which is gone ([`SeatHeld`]), and for how long those before it were:
    /// what waits gets no older meanwhile.
    held: Option<Instant>,
    waited: Duration,
    /// This one is gone, and what waits is the next input helper's alone: its
    /// user's Floe may not have it ([`Hub::left_to_helper`]).
    for_next: bool,
}

/// What the next input helper goes on with in place of one that is gone: its
/// word and those of [`Pressed::waiting`], the first of them that number as
/// the helper counts.
struct Carried {
    word: u64,
    first: u64,
    waiting: VecDeque<Waits>,
    waited: Duration,
}

/// One of [`Pressed::waiting`].
#[derive(Clone)]
struct Waits {
    /// It is the `n`th of them.
    n: u64,
    press: LatePress,
    at: Instant,
}

/// Longest ago a key or a button was made for the client's other connection
/// to put it in all the same: a side that hangs is known within
/// [`HANG`] and a ping or two, and what is under the cursor may not be what
/// it was much later.
const LATE_MOST: Duration = Duration::from_secs(1);

impl Pressed {
    /// It was sent `msg`, one that [`is_counted`], with the cursor at `at` if
    /// that is known.
    fn takes(&mut self, msg: &Msg, at: Option<(i32, i32)>) {
        self.takes_of(msg, at, Instant::now());
    }

    /// [`Pressed::takes`] of one the capture sent at `made`.
    fn takes_of(&mut self, msg: &Msg, at: Option<(i32, i32)>, made: Instant) {
        if !is_counted(msg) {
            return;
        }
        self.sent += 1;
        self.left = None;
        if self.dragging {
            self.doubted = self.sent;
        }
        let mut late = LatePress {
            code: 0,
            button: None,
            wheel: None,
            down: false,
            ago_ms: 0,
        };
        let press = Press::of(msg);
        // Whether it is known what it was made for.
        let mut placed = true;
        match (press, msg) {
            (Some((Press::Key(code), down)), _) => (late.code, late.down) = (code, down),
            (Some((Press::Button(b), down)), Msg::ButtonAt { at, .. }) => {
                late.button = Some((b, (at.x, at.y)));
                late.down = down;
            }
            (_, &Msg::Wheel { dx, dy }) => late.wheel = Some(LateWheel { dx, dy, at }),
            _ => placed = false,
        }
        if self.word.is_none() || !placed {
            self.waiting.clear();
        }
        // One of them too old, none goes to the other connection, unless the
        // rest can do without ([`Pressed::drops_old`]).
        while let Some(w) = self.waiting.front()
            && self.too_old(w)
        {
            self.aged = w.n;
            self.waiting.pop_front();
        }
        if self.waiting.is_empty() {
            self.waited = Duration::ZERO;
        }
        if self.word.is_some() && placed {
            // Each of the two has its own room: no wheel that runs on leaves
            // none for a key.
            let wheel = late.wheel.is_some();
            let most = if wheel { MAX_LATE_WHEEL } else { MAX_LATE };
            let alike = |w: &&Waits| w.press.wheel.is_some() == wheel;
            if self.waiting.iter().filter(alike).count() >= most {
                while let Some(w) = self.waiting.pop_front() {
                    self.aged = w.n;
                    if alike(&&w) {
                        break;
                    }
                }
            }
            self.waiting.push_back(Waits {
                n: self.sent,
                press: late,
                at: made,
            });
        }
        let Some((press, down)) = press else {
            return;
        };
        let was = self.presses.iter().position(|p| p.0 == press);
        if down && !was.is_some_and(|i| self.presses[i].1) {
            self.began.insert(press, made);
            self.users.remove(&press);
        }
        match was {
            Some(i) => self.presses[i] = (press, down, self.sent),
            None if down => self.presses.push((press, down, self.sent)),
            None => {}
        }
    }

    /// Whether `w` was made too long ago to go in elsewhere, not counting the
    /// time the next input helper was waited for.
    fn too_old(&self, w: &Waits) -> bool {
        w.at.elapsed() > self.old_at()
    }

    /// From what age on it is.
    fn old_at(&self) -> Duration {
        LATE_MOST + self.waited + self.held.map_or(Duration::ZERO, |since| since.elapsed())
    }

    /// The client lets go of all of it on its own. What was typed is not for
    /// the next input helper then: releases that come now do not go there.
    fn left(&mut self) {
        if !self.keeps {
            self.waiting.clear();
        }
        for p in &mut self.presses {
            p.1 = false;
        }
        self.left = Some(Instant::now());
    }

    /// The first `n` of those counted went in. What was let go of during a
    /// drag of files is kept for the input helper, which has the input next,
    /// unless more goes in there before, however the drag ended by now:
    /// Windows drops what the user's Floe puts in while a window of more
    /// rights is in front, and tells it nothing of that.
    fn went_in(&mut self, n: u64) {
        // What was left out ([`Pressed::drops_old`]) is not waited for again.
        let n = n.max(self.known);
        self.known = n;
        if n > self.doubted {
            self.doubted = 0;
        }
        let doubted = self.doubted;
        (self.presses).retain(|&(_, down, at)| down || at > n || at <= doubted);
        let presses = &self.presses;
        let there = |press: &Press| presses.iter().any(|p| p.0 == *press);
        self.began.retain(|press, _| there(press));
        self.users.retain(there);
        while self.waiting.front().is_some_and(|w| w.n <= n) {
            self.waiting.pop_front();
        }
    }

    /// It answered a ping that went behind the mark `passed`
    /// ([`Pulse::passed`]).
    fn heard(&mut self, passed: Option<u64>) {
        self.worded.take_if(|worded| passed >= Some(*worded));
    }

    /// The input helper counts from here on, with `word`.
    fn counts_anew(&mut self, word: Option<u64>, out: &Outlet) {
        self.waiting.clear();
        self.held = None;
        self.word = word;
        self.base = self.sent;
        self.keeps &= word.is_some();
        if let Some(word) = word {
            out.send(Msg::Helper(HelperNote::Word { word, sent: 0 }));
        }
    }

    /// [`Pressed::late`] when all are known to have gone in.
    fn none_late(&self) -> Option<Msg> {
        let word = self.word.filter(|_| self.worded.is_none())?;
        (self.known == self.sent).then(|| Msg::Late {
            word,
            // The base may be behind 0 ([`Pressed::carries_on`]).
            first: (self.sent + 1).wrapping_sub(self.base),
            presses: Vec::new(),
        })
    }

    /// When the first of [`Pressed::late`] was sent, if there are any that
    /// the user's Floe could take.
    fn late_since(&self) -> Option<Instant> {
        self.late_at().filter(|_| self.keeps)
    }

    /// The same for the next input helper, which could take any.
    fn late_at(&self) -> Option<Instant> {
        self.word.filter(|_| self.worded.is_none())?;
        let first = self.waiting.front()?;
        let all = first.n == self.known + 1 && self.waiting.back()?.n == self.sent;
        (all && !self.too_old(first)).then_some(first.at)
    }

    /// The input helper is gone, or hangs: of those not known to have gone in,
    /// the first were made longer than `most` ago or there was no room for
    /// them, and the rest goes on without them. What is held since is told as
    /// that, and its release goes along. The other keys and buttons left out,
    /// which may be down.
    fn drops_old(&mut self, most: Duration) -> Vec<Press> {
        if self.word.is_none() || self.worded.is_some() || self.known >= self.sent {
            return Vec::new();
        }
        let first = self.waiting.iter().find(|w| w.at.elapsed() <= most);
        let Some(n) = first.map(|w| w.n - 1).filter(|n| *n > self.known) else {
            return Vec::new();
        };
        if (self.waiting.front()).is_some_and(|w| w.n > self.known.max(self.aged) + 1) {
            return Vec::new();
        }
        let known = self.known;
        let out = |&&(_, down, at): &&(Press, bool, u64)| !down && at > known && at <= n;
        let left = self.presses.iter().filter(out).map(|p| p.0).collect();
        self.went_in(n);
        left
    }

    /// [`Pressed::late`] for the next input helper, which is to go on with
    /// the word: what the one that is gone put in of them, the next one knows
    /// alone.
    fn carried(&mut self) -> Option<Carried> {
        let word = self.word?;
        self.late_at()?;
        let waited = self.waited + self.held.map_or(Duration::ZERO, |since| since.elapsed());
        let waiting = std::mem::take(&mut self.waiting);
        let first = waiting.front()?.n.wrapping_sub(self.base);
        Some(Carried {
            word,
            first,
            waiting,
            waited,
        })
    }

    /// The input helper of this session goes on where the one before it
    /// stopped, with its word and its numbers: what it is to look at, as many
    /// `Msg::Late` as it takes. They stay here until it answers for them, for
    /// the one after it, should it be gone before.
    fn carries_on(&mut self, c: Carried) -> Vec<Msg> {
        self.word = Some(c.word);
        self.worded = None;
        self.keeps = false;
        self.held = None;
        self.waited = c.waited;
        // The first of them is the next this session is sent.
        self.base = self.sent.wrapping_sub(c.first.wrapping_sub(1));
        self.waiting.clear();
        for w in c.waiting {
            self.sent += 1;
            self.waiting.push_back(Waits { n: self.sent, ..w });
        }
        lates(c.word, self.base, &self.waiting, LATE_AT_ONCE)
    }

    /// The keys, buttons and wheel turns not known to have gone in, for the
    /// client's other connection, or its next input helper, to put in what
    /// did not: all of them or none, as a key may be another without the one
    /// held down before it.
    fn late(&mut self) -> Option<Msg> {
        let word = self.word?;
        self.late_at()?;
        // All of them fit ([`MAX_LATE`]): what the user's Floe cannot tell
        // of some, it cannot of what came after.
        let waiting = std::mem::take(&mut self.waiting);
        lates(word, self.base, &waiting, MAX_LATE).pop()
    }

    /// Whether the user's Floe may be told that `press` is held: it was pressed
    /// with none but the user's own windows in front, as `front` says now or as
    /// was known before.
    fn is_users(&self, press: &Press, front: Option<&Front>) -> bool {
        let only = || {
            let front = front.filter(|f| f.helper == self.session);
            (front.zip(self.began.get(press))).is_some_and(|(f, at)| f.was_only_own(*at))
        };
        matches!(press, Press::Button(_)) || self.users.contains(press) || only()
    }

    /// Whether all that is not known to have gone in, if there is any, goes to
    /// the user's Floe: it was typed for the user's own window, as `front`
    /// says, while the input helper vouched for that if it proved itself
    /// (`said`), and nothing is down that is not to be told there. The rule for
    /// every way the input goes on: all of it, in order, or the input does not
    /// go there before.
    fn goes_to_user(&self, front: Option<&Front>, said: Option<Vouched>) -> bool {
        let Some((first, last)) = self.late_since().zip(self.waiting.back()) else {
            return false;
        };
        let own = |at| front.is_some_and(|f| f.helper == self.session && f.was_own(at));
        own(first)
            && own(last.at)
            && said.is_none_or(|v| v.covers(last.at))
            && (self.presses.iter()).all(|(press, ..)| self.is_users(press, front))
    }

    fn button(&self) -> bool {
        self.presses
            .iter()
            .any(|&(p, down, _)| down && matches!(p, Press::Button(_)))
    }
}

/// Most keys and buttons in a `Msg::Late` to the next input helper, which puts
/// in those of one at once: of more, one that ends meanwhile could not tell
/// how many went in.
const LATE_AT_ONCE: usize = 64;

/// `waiting`, numbered from `base` on, with `word`, as `Msg::Late` with at most
/// `keys` keys and buttons each, and [`MAX_LATE_WHEEL`] wheel turns.
fn lates(word: u64, base: u64, waiting: &VecDeque<Waits>, keys: usize) -> Vec<Msg> {
    let mut lates: Vec<(u64, Vec<LatePress>)> = Vec::new();
    for w in waiting {
        let wheel = w.press.wheel.is_some();
        let most = if wheel { MAX_LATE_WHEEL } else { keys };
        let alike = |p: &&LatePress| p.wheel.is_some() == wheel;
        let room =
            |(_, some): &&mut (u64, Vec<LatePress>)| some.iter().filter(alike).count() < most;
        if lates.last_mut().filter(room).is_none() {
            lates.push((w.n.wrapping_sub(base), Vec::new()));
        }
        let ago_ms = w.at.elapsed().as_millis() as u32;
        if let Some((_, some)) = lates.last_mut() {
            some.push(LatePress { ago_ms, ..w.press });
        }
    }
    let late = |(first, presses)| Msg::Late {
        word,
        first,
        presses,
    };
    lates.into_iter().map(late).collect()
}

/// What a side that hung, or is slow, was sent and may put in only once it gets
/// on again, long after the client's other connection took the input over: a
/// press of a key let go of there since would stay down. Told to the side
/// that has the input then (see [`Hub::tell_overdue`]).
struct Overdue {
    /// The client, and which of its two connections.
    name: String,
    helper: bool,
    /// Its session, and how many that had been sent by then.
    upto: (u64, u64),
    presses: Vec<Press>,
}

/// What a client may have down with nobody to let go of it (see
/// [`Hub::tell_left`]).
struct LeftDown {
    /// The client.
    name: String,
    press: Press,
    /// The session that was told, an input helper's or the user's Floe's as
    /// it took the input, and when: until it answers after that it may not
    /// have heard, and [`LOOKS_BY`] after that it may not have looked.
    told: Option<(u64, Instant)>,
}

/// What an input helper held as the input went to its client's user's Floe,
/// which it is told ([`HelperNote::Kept`]). When its connection is lost
/// before that gets there, its next one is told: else it lets go of keys and
/// buttons the user's Floe holds since (see [`Hub::tell_kept`]).
struct Forgets {
    /// The client.
    name: String,
    /// The session of the helper then, and that of the user's Floe.
    from: u64,
    to: u64,
    at: Instant,
}

/// An input helper hangs or is gone, and its client's user's Floe was asked what is in
/// front there before it gets what that one had yet to answer for: what was
/// typed for an administrator's window is none of its.
#[derive(Clone)]
struct Front {
    helper: u64,
    user: u64,
    /// The question's number.
    n: u32,
    asked: Instant,
    /// Once it answered: since when the window in front there is, at the
    /// latest; `None` in it for longer than this can tell.
    own_since: Option<Option<Instant>>,
    /// The same for since when only the user's own windows were there.
    only_since: Option<Option<Instant>>,
    /// When it last said so.
    told: Option<Instant>,
    /// Another window came to the front since then, if it was the user's own
    /// at all: when is not known, so that holds only for what was typed until
    /// `told`.
    past: bool,
    /// The helper's connection ended meanwhile: [`Hub::gone`] is for after
    /// the answer.
    gone: bool,
}

impl Front {
    /// It answered the question: the window in front is the user's own for
    /// `own`, and there were only such ones for `only`; zero when it is not.
    fn answers(&mut self, own: Duration, only: Duration, now: Instant) {
        self.own_since = Some(now.checked_sub(own));
        self.only_since = (!only.is_zero()).then(|| now.checked_sub(only));
        self.told = Some(now);
        self.past = own.is_zero();
    }

    /// It says after that that the window in front is the user's own now, or
    /// that it is not.
    fn changes(&mut self, own: bool, now: Instant) {
        if self.told.is_none() || own != self.past {
            return;
        }
        self.past = !own;
        if own {
            (self.own_since, self.only_since) = (Some(Some(now)), Some(Some(now)));
            self.told = Some(now);
        }
    }

    /// Whether what was typed at `at` was for a window of the user's own.
    fn was_own(&self, at: Instant) -> bool {
        self.holds(self.own_since, at)
    }

    /// Whether there were only such ones in front as it was typed.
    fn was_only_own(&self, at: Instant) -> bool {
        self.holds(self.only_since, at)
    }

    /// Whether what was typed at `at` came after it last said so: that another
    /// window was in front by then may be on its way.
    fn is_past(&self, at: Instant) -> bool {
        self.told.is_none_or(|told| at > told)
    }

    fn holds(&self, since: Option<Option<Instant>>, at: Instant) -> bool {
        since.is_some_and(|since| since.is_none_or(|s| s <= at))
            && (!self.past || self.told.is_some_and(|told| at <= told))
    }
}

/// The input of a client stays with its input helper though that hangs or is
/// gone: an administrator's window is in front there, or the user's desktop
/// is not, and its user's Floe could put in nothing, or what the helper has
/// yet to put in cannot go on there ([`Hub::left_to_helper`]). A helper that gets on
/// puts in all that came meanwhile, and the next one what is kept of it
/// ([`Pressed::waiting`]).
struct SeatHeld {
    slot: usize,
    helper: u64,
    /// The client's user's Floe, when the helper is gone.
    gone: Option<u64>,
    /// Until when the next one is waited for then, and longer while it is
    /// seen to come ([`Hub::waits_until`]). One that hangs keeps the input
    /// until it gets on, its connection is given up, or the user's Floe may
    /// have it, which is looked at again then ([`Hub::drops_hung`]): what it is
    /// sent meanwhile it puts in as it gets on.
    until: Option<Instant>,
    /// The input goes on without that helper.
    over: bool,
}

/// How long the next input helper is waited for once it joined, until it
/// takes the input: it has to hear the motion and say that it can.
const NEXT_READY: Duration = Duration::from_secs(1);

/// What an input helper that proved itself says of its client: since when
/// the input desktop was the user's with none but the user's own windows in
/// front (`None`: it is not), and until when that is known. What was typed
/// between the two may go to the client's user's Floe, and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Vouched {
    since: Option<Instant>,
    through: Option<Instant>,
    /// It held still as that helper was gone: also for what was sent there
    /// until the input went on.
    last: bool,
}

impl Vouched {
    /// The same by what it said itself, before and after.
    fn said(&self, at: Instant) -> bool {
        Vouched {
            last: false,
            ..*self
        }
        .covers(at)
    }

    /// Whether what was typed at `at` may go to the user's Floe.
    fn covers(&self, at: Instant) -> bool {
        self.since.is_some_and(|s| s <= at) && (self.last || self.through.is_some_and(|t| at <= t))
    }

    /// `front`, as the user's Floe told it, held to that: what the user's
    /// Floe says alone is what any program of the user can say.
    fn holds(&self, front: &mut Front) {
        let held = |told: Option<Option<Instant>>| match (told, self.since) {
            (Some(told), Some(since)) => Some(Some(told.map_or(since, |t| t.max(since)))),
            _ => None,
        };
        front.own_since = held(front.own_since);
        front.only_since = held(front.only_since);
    }
}

/// The connection of an input helper that proved itself ended, `at` then, and
/// it did not say that it goes ([`HelperNote::Leaves`]). When the network was
/// gone, which a program of the client's user can bring about, that program may
/// be back first, in the place of the client's user's Floe: what connects there
/// gets the input once the helper had time to be back.
struct LostHelper {
    slot: usize,
    at: Instant,
}

/// The evdev code of Escape.
const KEY_ESC: u32 = 1;

/// How long the input waits for that answer.
const FRONT_WAIT: Duration = Duration::from_millis(50);

/// How long an input helper that connects waits at most until what the one
/// before it had yet to put in went to the user's Floe ([`Event::Comes`]):
/// that one is asked first, and the capture goes along then.
const COMES_WAIT: Duration = Duration::from_millis(200);

/// A drag of files whose buttons and moves the input helper puts in for the
/// user's Floe ([`Hub::helps_drag`]).
struct Helps {
    /// The user's Floe and the helper.
    pair: (u64, u64),
    /// The buttons the helper was told are down.
    down: Vec<Press>,
    /// It was told of any: it has the input, as far as it knows.
    told: bool,
}

/// The drag of files from here a user's Floe has the input for, or whose
/// files it still waits for.
struct Dragging {
    /// How many keys and buttons its session was sent before it: the next is
    /// the press it begins with.
    from: u64,
    /// Counted from 1, the `DragFiles` that went to it.
    n: u32,
    transfer: u64,
    /// Its files are all in there, or do not come any more.
    ended: bool,
    /// Since when nothing but the client holds it up: the files are there
    /// and its buttons up.
    since: Option<Instant>,
    /// How far its files are, and since when, with its buttons up.
    still: Option<(Moved, Instant)>,
    /// The input went from there to the input helper, as it did not answer
    /// or its desktop was not the one in front, and stays there. Its files
    /// may still be on their way for the drop.
    passed: bool,
}

/// How far the files of a drag are on their way to the client it went to, as
/// the server sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Moved {
    /// Coming in from the client the drag came from ([`Stage::Coming`]).
    Coming,
    /// Not all written to the client: [`clip::files::Files::sending`].
    Writing(u64),
    /// All written.
    Written,
    /// They do not go there any more: the drag went on with the cursor.
    Elsewhere,
}

/// A connected client as the hub keeps it.
struct Member {
    id: u64,
    name: String,
    /// Its Floe version.
    app: String,
    /// The connection is the client's input helper's: one of two
    /// connections of the client, next to its user's Floe's (see
    /// [`turn_holder`]). Neither the clipboard nor files go to it.
    helper: bool,
    /// An input helper that proved to hold the key known for its client
    /// ([`HelperNote::Proof`]): no program of the client's user is it. While
    /// one is connected, what is typed goes to the client's user's Floe only
    /// as long as this one says it may ([`Hub::vouches`]).
    proven: bool,
    /// It said so last ([`HelperNote::Own`]), and since when.
    vouch_own: bool,
    own_since: Option<Instant>,
    /// When it proved itself, until it first said whether they are.
    vouch_due: Option<Instant>,
    /// Since when it is pinged often.
    quick_since: Option<Instant>,
    /// It said that it goes ([`HelperNote::Leaves`]).
    leaves: bool,
    /// Its connection is not ended for its silence: it proved itself, and
    /// its client's user's Floe is connected (see [`pump`]).
    stays: Arc<AtomicBool>,
    /// Where it comes from: a helper's connection, and a file channel,
    /// come from where the client's user's Floe does.
    ip: IpAddr,
    size: edge::Size,
    /// What its placement holds while this connection has the client's
    /// input.
    present: layout::Present,
    /// It says it has the turn (`Msg::Turn`): a user's Floe until it says
    /// otherwise, a helper once it says so.
    claims: bool,
    /// An input helper that proved itself and has yet to say whether it has the
    /// turn: until when that is waited for ([`NEXT_READY`]).
    turn_due: Option<Instant>,
    /// When it last said it has the turn, as [`Hub::turns`] counts.
    claimed: Option<u64>,
    /// When it last let go of the turn, counted the same way.
    released: Option<u64>,
    /// It takes `Msg::Helper` (see [`Puncher::notes`]).
    notes: Arc<AtomicBool>,
    /// It takes `Msg::Late` (see [`Puncher::late`]).
    late: Arc<AtomicBool>,
    /// A user's Floe: it said that the window in front there is the user's
    /// own ([`HelperNote::Front`]). Until then it is taken for an
    /// administrator's.
    own: bool,
    /// The input would go to the client's other connection, and waits for what
    /// this one has yet to answer for, since then ([`Hub::in_flight`]).
    passing: Option<Instant>,
    /// It was asked what is in front (`HelperNote::AskFront(0)`) and did not
    /// answer yet: what it says next is no news of another window.
    asked_front: bool,
    /// When it was sent `Msg::Late` and has yet to answer that all went in,
    /// with the keys and buttons that came behind it meanwhile: the helper
    /// gets the input back after that, as two that put some in at once keep
    /// no order.
    catches_up: Option<Instant>,
    /// The [`Outlet::mark`] behind what it is to catch up with.
    marks: u64,
    /// It was told that the helper takes the client's input
    /// ([`HelperNote::On`]).
    helped: bool,
    /// Motion gets to it, an input helper that takes `Msg::Helper`
    /// ([`HelperNote::Hears`]).
    hears: bool,
    pulse: Arc<Mutex<Pulse>>,
    /// It does not answer ([`Pulse::behind`]): its client's other connection
    /// has the input meanwhile.
    hangs: bool,
    /// An input helper that proved itself hangs, and its word did not hold
    /// any more meanwhile ([`Hub::vouches`]): what it was sent goes in by it
    /// alone, so it has the input until it answers again, whatever its
    /// keepalives say before that.
    lapsed: bool,
    /// An input helper that proved itself and hangs: the user's Floe has the
    /// input from it, given as all it was sent was vouched for.
    handed: bool,
    /// A keepalive that vouches just came from it ([`Hub::vouches_again`]).
    vouched_now: bool,
    /// It is [`BEHIND`] the other, and does not hang yet.
    behind: bool,
    /// How often it is pinged.
    pinged: Duration,
    /// How many `DragFiles` went to it, and the last of them while its drag
    /// goes on there.
    drags: u32,
    dragging: Option<Dragging>,
    /// The rate it was told last ([`HelperNote::Rate`]).
    rate: Option<HelperNote>,
    /// Its placement; `None` when its name is not placed.
    slot: Option<usize>,
    out: Outlet,
    clip: Arc<ClipSlot>,
    /// The offer put in its slot last, for a `ClipClear` of it: from a
    /// client (`Some` session) or the server's own, its `seq` there, and
    /// the `seq` it went to this client as.
    clip_last: Option<(Option<u64>, u32, u32)>,
    /// When it connected: what it offers of the time before says how old it
    /// was then ([`clip::age`]).
    met: Moment,
    joined: Instant,
    socket: TcpStream,
    /// The `DragExits` it was sent last.
    edges: Option<Vec<proto::DragExit>>,
}

impl Member {
    /// A drag of files goes on there, and has the input.
    fn drags_here(&self) -> bool {
        self.helped && self.dragging.as_ref().is_some_and(|d| !d.passed)
    }

    /// It says it can inject, and answers.
    fn can_take(&self) -> bool {
        self.claims && !self.hangs
    }

    /// The user's Floe says itself that what is in front is not the user's own:
    /// that holds whatever the input helper says, as either may know it first.
    fn says_not_own(&self) -> bool {
        let tells = self.helped && self.late.load(Ordering::Acquire) && !self.asked_front;
        !self.helper && tells && !self.own
    }

    /// A user's Floe that could take what an input helper that hangs was
    /// sent: the input desktop is its own, and so is the window in front.
    fn keeps(&self) -> bool {
        self.claims && self.own
    }
}

/// A file drag carried off a client, to the server or to another client.
/// The source client sends its files here as the copy of the drag's id;
/// the hub takes the copy off the clipboard's way and passes it on.
#[derive(Debug, Clone, Copy)]
struct Relay {
    /// The session of the client the drag came from.
    source: u64,
    /// The session of the client the drag went to; `None` = the server.
    /// A drag to a client is known by the `DragFiles` the capture sends
    /// along with its `DragSend`, long before the source can have sent a
    /// byte of the copy.
    to: Option<u64>,
    stage: Stage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The copy is coming in from the source.
    Coming,
    /// The copy is in and on its way to the client the drag went to.
    Going,
    /// Called off before the copy was in: it is removed when it comes.
    Dropped,
}

/// The copy of the drag relayed to a client last, kept on the server once
/// it is in while that drag may still go on with the cursor (see
/// [`Hub::hand_on`]).
struct Kept {
    id: u64,
    /// The session of the client the drag came from.
    source: u64,
    /// The session of the client it was passed on to.
    to: u64,
    paths: Vec<PathBuf>,
    /// All of it reached that client.
    sent: bool,
}

/// The sessions whose file channel the hub took in, for tests to wait on:
/// a drag or relay that comes first finds none.
#[cfg(test)]
static FILES_TAKEN: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// A file channel that came before its session joined the hub.
struct EarlyFiles {
    session: u64,
    at: Instant,
    conn: Conn,
    socket: TcpStream,
}

/// Most drags carried off clients the hub keeps the source of
/// ([`Hub::drag_landed`]); the oldest goes first.
const SOURCES_MAX: usize = 64;

/// How long [`EarlyFiles`] waits for its session, and how many wait at most.
const EARLY_FILES_WAIT: Duration = Duration::from_secs(10);
const MAX_EARLY_FILES: usize = 16;

/// When a hub acted on the news that another window than the user's own is in
/// front at a client, with the file it keeps the input helpers' keys in.
#[cfg(test)]
static HEARD: Mutex<Vec<(std::path::PathBuf, Instant)>> = Mutex::new(Vec::new());

/// Where a test stops a hub: as a keepalive vouches again
/// ([`Event::VouchesAgain`]), or before it hears that a helper said that another
/// window is in front ([`Hub::own_from`]), or as it waited long enough for a
/// helper to say that it has the turn ([`Hub::turn_over`]).
#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
enum StopsAt {
    Vouches,
    Other,
    Turn,
}

/// Hubs to stop once, by the file each keeps the input helpers' keys in: it
/// tells the first that it is there, and goes on once the other is told or gone.
#[cfg(test)]
type Stops = Vec<(
    std::path::PathBuf,
    StopsAt,
    mpsc::Sender<()>,
    mpsc::Receiver<()>,
)>;
#[cfg(test)]
static STOPS: Mutex<Stops> = Mutex::new(Vec::new());

/// Keeps track of the connected clients: which placement each takes, which one
/// gets the captured input, the input capture and the clipboard.
struct Hub<F, C> {
    shared: layout::Shared,
    /// The file drag the source reports, shared with the engine.
    drag: Arc<drag::DragState>,
    /// The file drags clients report, shared with the engine.
    remote: Arc<drag::RemoteDrag>,
    /// Drags carried off a client, by copy id; read by the file channels'
    /// watcher, which takes their copies in.
    relays: Arc<Mutex<HashMap<u64, Relay>>>,
    /// The drags carried off a client last, newest last, as (copy id,
    /// session of the client): told how their drops ended, long after
    /// their relays may be over.
    sources: VecDeque<(u64, u64)>,
    /// Where files dragged over from a client to the server go, shared with
    /// the capture.
    sink: SinkSlot,
    /// The drag source, while the capture runs.
    source: Option<Box<dyn dnd::source::DragSource>>,
    motions: Motions,
    members: Vec<Member>,
    target: Option<u64>,
    /// The client of the last one, which may be gone.
    target_name: String,
    /// The input leaves it, with what is held ([`HelperNote::Kept`]).
    leaving: bool,
    capture: Option<Box<dyn Capture>>,
    /// Counts the captures started, to tell the end of this one.
    capture_run: u64,
    recovery: Recovery,
    clip: Option<Arc<cliplink::ClipLink>>,
    /// The [`ClipJob`]s, done on a thread of their own.
    clip_jobs: ClipJobs,
    /// The client offer put on the local clipboard last (session, seq),
    /// for a `ClipClear` of it.
    clip_local: Option<(u64, u32)>,
    /// Whose offer went to the clients last (a client's session, or `None`
    /// for the server's own) and its `seq` there, for a `ClipClear` of it
    /// to reach a client that got it as it connected.
    clip_origin: Option<(Option<u64>, u32)>,
    /// When what the clients were offered last was copied.
    clip_at: Option<Moment>,
    /// The milliseconds this computer slept, in a test.
    #[cfg(test)]
    slept: Arc<AtomicU64>,
    /// The session and the name of the client whose offer came last, which
    /// may empty it on a later connection.
    clip_by: Option<(u64, String)>,
    /// The `seq` of the next clipboard change the clients hear of from
    /// here: the server's own, a copy of files sent to them, and a client's
    /// offer passed on to the others, numbered anew. Each client numbers
    /// its own; passed on as they are, those of two clients would not tell
    /// which came first (see `Msg::ClipOffer`).
    clip_seq: Arc<AtomicU32>,
    /// Where received files go; `None` turns file copy off.
    files_root: Option<PathBuf>,
    /// File copy with the clients, while any is connected; apart from the
    /// clipboard, so file drags work without one.
    files: Option<Arc<filelink::FileShare>>,
    /// What the clients that went left unfinished: kept while none is there.
    unfinished: filelink::Left,
    /// File channels that came before their session joined.
    early_files: Vec<EarlyFiles>,
    /// The files of the drag that crossed last, by transfer, until its
    /// `DragFiles` goes to a client.
    dragged: Option<(u64, Vec<PathBuf>)>,
    /// The files of the drag that crossed last, by transfer, once they went
    /// to a client and while its local drag lives on: the drag may go on
    /// to another client with the cursor (see [`Hub::hand_on`]).
    own_drag: Option<(u64, Vec<PathBuf>)>,
    /// The relayed copy handed to the drop on the server last (its id,
    /// source session and paths): its drag may still go on to a client
    /// with the cursor (see [`Hub::relay_on_from_server`]).
    sunk: Option<(u64, u64, Vec<PathBuf>)>,
    /// See [`Kept`].
    kept: Option<Kept>,
    /// The drags relayed to a client that went on from it with the cursor
    /// last, newest last, as (copy id, session of that client): what it
    /// says of them after, as it lets go of its drag, is not passed on.
    left: VecDeque<(u64, u64)>,
    /// A copy whose sending to the client its drag went on from was
    /// stopped, and the session of that client: the end told of it from
    /// there, failed or, when it was all sent just before, done, is that
    /// sending's. The same copy sent on to where the drag went may end
    /// first.
    stale_send: Option<(u64, u64)>,
    /// A drag that went on to a client whose `DragFiles` is still to go
    /// there, and its copy's source and paths when they are here: sent on
    /// to it once that went, else called off there.
    handing: Option<(u64, Option<(u64, Vec<PathBuf>)>)>,
    /// Counts the `Turn`s that claimed the turn, to tell which came last.
    turns: u64,
    /// The user's Floe told last that the input goes to its client's other
    /// connection, until the cursor enters a client again.
    passed: Option<u64>,
    overdue: Vec<Overdue>,
    /// What the input helpers of clients may have left down as both their
    /// connections were lost, or as the input went to the user's Floe, which
    /// was not told of it, and what the user's Floe held as it was gone (see
    /// [`Hub::tell_left`]).
    left_down: Vec<LeftDown>,
    forgets: Vec<Forgets>,
    front: Option<Front>,
    seat_held: Option<SeatHeld>,
    /// The connections that are at their handshake: where from, and since
    /// when.
    coming: Vec<(IpAddr, Instant)>,
    /// The input helpers known ([`ServerConfig::helpers`]).
    pins: Option<HelperPins>,
    /// What the input helpers that proved themselves and are gone said last
    /// of what was in front there, by their session.
    vouch_left: Vec<(u64, Vouched)>,
    lost_helpers: Vec<LostHelper>,
    /// What [`Desk::mute`] holds.
    muted: Vec<u64>,
    helps: Option<Helps>,
    /// How many [`Front`] there were.
    fronts: u32,
    /// An input helper that waits to join until this session, its client's
    /// user's Floe, was entered ([`Event::Comes`]).
    comes: Option<(u64, mpsc::Sender<()>)>,
    /// What the capture sent since something was typed that waits for the word
    /// of an input helper ([`Desk::asked`]), or since the input was to go over
    /// to the client's other connection ([`Hub::goes_over_later`]), in order, and
    /// when.
    waiting: VecDeque<(Event, Instant)>,
    /// Since when that has the first of them wait.
    over_since: Option<Instant>,
    /// The session the capture is at, which its buttons are numbered for: not
    /// the target where the input did not go along ([`Hub::goes_to`]).
    capture_at: Option<u64>,
    /// An input helper that was gone before the input got there, with something
    /// else in front than the user's own: what the capture sends it is the next
    /// one's.
    owed: Option<u64>,
    /// When the capture sent what is passed on now, if that waited: what was
    /// in front then counts.
    made: Option<Instant>,
    /// The hub is at one of those.
    waited: bool,
    /// What was typed for a user's Floe, the session, that is not for it, as
    /// the input helper said, and when: that one's, once it has the input,
    /// which it is about to.
    for_helper: Vec<(u64, Msg, Instant)>,
    tx: mpsc::Sender<Event>,
    watch: Arc<layout::Watch>,
    status: Arc<Status>,
    start_capture: F,
    open_clipboard: C,
}

impl<F, C> Hub<F, C>
where
    F: Fn(CaptureParams) -> Result<Box<dyn Capture>, ServerError>,
    C: Fn() -> Result<Box<dyn Clipboard + Send>, ClipError>,
{
    fn new(
        plan: Plan,
        tx: mpsc::Sender<Event>,
        watch: Arc<layout::Watch>,
        status: Arc<Status>,
        start_capture: F,
        open_clipboard: C,
    ) -> Self {
        let live = Arc::new(layout::Live::new(plan.len()));
        let drag = drag::DragState::new();
        let sinking = drag.clone();
        let remote = drag::RemoteDrag::new();
        // A test gives the hub a fake sink, or none: never the session's own.
        let sink = if cfg!(test) {
            None
        } else {
            let (off, drops) = (Mutex::new(tx.clone()), Mutex::new(tx.clone()));
            let landed = Mutex::new(tx.clone());
            sink::open_server_sink(
                log_line,
                Box::new(move |on| sinking.set_sinking(on)),
                Arc::new(move |id| {
                    let _ = lock(&off).send(Event::SinkCalledOff(id));
                }),
                Arc::new(move |id, taken| {
                    let _ = lock(&landed).send(Event::DragLanded(None, id, taken));
                }),
                Arc::new(move || {
                    let _ = lock(&drops).send(Event::SinkDrops);
                }),
                {
                    let remote = remote.clone();
                    Arc::new(move |id| remote.carried_on(id))
                },
            )
        };
        Hub {
            shared: layout::Shared {
                plan: Arc::new(plan),
                live,
            },
            drag,
            remote,
            relays: Arc::default(),
            sources: VecDeque::new(),
            sink: Arc::new(Mutex::new(sink)),
            source: None,
            motions: Arc::default(),
            members: Vec::new(),
            target: None,
            target_name: String::new(),
            leaving: false,
            capture: None,
            capture_run: 0,
            recovery: Recovery::default(),
            clip: None,
            clip_jobs: ClipJobs::start(),
            clip_local: None,
            clip_origin: None,
            clip_at: None,
            #[cfg(test)]
            slept: Arc::default(),
            clip_by: None,
            clip_seq: Arc::default(),
            files_root: None,
            files: None,
            unfinished: filelink::Left::default(),
            early_files: Vec::new(),
            dragged: None,
            own_drag: None,
            sunk: None,
            kept: None,
            left: VecDeque::new(),
            stale_send: None,
            handing: None,
            turns: 0,
            passed: None,
            overdue: Vec::new(),
            left_down: Vec::new(),
            forgets: Vec::new(),
            front: None,
            seat_held: None,
            coming: Vec::new(),
            pins: None,
            vouch_left: Vec::new(),
            lost_helpers: Vec::new(),
            muted: Vec::new(),
            helps: None,
            fronts: 0,
            comes: None,
            waiting: VecDeque::new(),
            over_since: None,
            capture_at: None,
            owed: None,
            made: None,
            waited: false,
            for_helper: Vec::new(),
            tx,
            watch,
            status,
            start_capture,
            open_clipboard,
        }
    }

    /// An input helper of client `name` is about to join. When its network
    /// dropped the connection of the one before, that may be there still:
    /// with keys, buttons or wheel turns left, or any held, it is over like
    /// one that was killed, and the new one joins once the user's Floe has them
    /// ([`Hub::pass_pressed`]). It would have the input back before that.
    /// What is left for no user's Floe, as typed for an administrator's
    /// window, the new one goes on with itself ([`Pressed::carries_on`]).
    fn comes(&mut self, name: &str, ip: IpAddr, proven: bool, ready: mpsc::Sender<()>) {
        let of = |m: &&Member| m.name.eq_ignore_ascii_case(name);
        // One that did not prove itself ends none that did, whatever the
        // key known by now: it is not let in either ([`Hub::join`]).
        if !proven && self.proven_helper(name).is_some() {
            return;
        }
        let Some(user) = self.members.iter().filter(of).find(|m| !m.helper) else {
            return;
        };
        if user.ip != ip {
            return;
        }
        let user = user.id;
        let old = self.members.iter().filter(of).find(|m| m.helper);
        if let Some(old) = old {
            let id = old.id;
            let for_user = self.leaves_some(id);
            if !for_user && !self.leaves_for_next(id) && !self.holds_some(id) {
                return;
            }
            log!("client {name:?} connected again: closing its older input helper's connection");
            let _ = old.socket.shutdown(std::net::Shutdown::Both);
            // Also for keys that are only held: which of them go on is told by
            // what is in front there.
            if !self.asks_for_gone(id) {
                self.gone(id);
                if !self.leaves_some_of(name) {
                    return;
                }
            }
        } else if !self.leaves_some_of(name) {
            return;
        }
        self.comes = Some((user, ready));
    }

    /// The connection of session `id` ended.
    fn gone(&mut self, id: u64) {
        self.remote.forget(id);
        if let Some(h) = self.helper_of(id) {
            self.remote.forget(h);
        }
        if self.kept.as_ref().is_some_and(|k| k.to == id) {
            self.let_go_of_kept();
        }
        if let Some(i) = self.members.iter().position(|m| m.id == id) {
            let name = self.members[i].name.clone();
            self.remove(i);
            self.relays_gone(id);
            self.settle();
            // Nothing the user's Floe is to have before the next one joins.
            let left = self.leaves_some_of(&name);
            let of = |user| self.name_of(user).eq_ignore_ascii_case(&name);
            if !left && self.comes.as_ref().is_some_and(|(user, _)| of(*user)) {
                self.comes = None;
            }
        }
    }

    /// Until when what is typed waits for the first word of an input helper that
    /// just proved itself, while its client's user's Floe has the input.
    fn awaits_word(&self) -> Option<Instant> {
        lock(&self.motions.desk).waits_until(self.target?, &self.target_name)
    }

    /// Whether `event`, which just came, waits for that: what is typed, and all
    /// of the capture that comes after it. Or for what is on the way to the other
    /// connection.
    fn waits(&self, event: &Event) -> bool {
        match event {
            Event::Send(msg) if self.waiting.is_empty() => {
                is_counted(msg) && self.awaits_word().is_some()
            }
            Event::Target(to) if self.waiting.is_empty() => self.goes_over_later(*to),
            Event::Send(_) | Event::Target(_) => !self.waiting.is_empty(),
            _ => false,
        }
    }

    /// The next of what waited, once it does not any more.
    fn next_waited(&mut self) -> Option<(Event, Instant)> {
        if self.awaits_word().is_some() {
            return None;
        }
        self.stays_till_it_leaves();
        if let Some(&(Event::Target(to), _)) = self.waiting.front()
            && self.goes_over_later(to)
        {
            if self.over_since.is_none() {
                self.over_since = Some(Instant::now());
                self.quicken();
                if let Some(at) = self.members.iter().find(|m| Some(m.id) == self.target) {
                    let _ = at.out.tx.send(Event::PingNow);
                }
            }
            // No longer than one that hangs has.
            if self.over_since.is_some_and(|at| at.elapsed() < HANG) {
                return None;
            }
        }
        self.over_since = None;
        self.waiting.pop_front()
    }

    /// The cursor left the client while the input waited to go over to its other
    /// connection: it does not go there any more. What was held is let go of
    /// where it is down, behind what is on the way there, and nothing waits, such
    /// as another client that the cursor is on by now. Not where something was
    /// typed since that the user's Floe is not to have.
    fn stays_till_it_leaves(&mut self) {
        let leaves = |w: &(Event, Instant)| matches!(w.0, Event::Send(Msg::Leave));
        let (Some(&(Event::Target(to), _)), Some(n), Some(at)) = (
            self.waiting.front(),
            self.waiting.iter().position(leaves),
            self.target,
        ) else {
            return;
        };
        if !self.leaving || !self.goes_over_later(to) {
            return;
        }
        let until = || self.waiting.iter().take(n).skip(1).map(|w| &w.0);
        let again = until().any(|e| matches!(e, Event::Target(_)));
        let typed = until().any(|e| match e {
            Event::Send(msg @ Msg::Wheel { .. }) => is_counted(msg),
            Event::Send(msg) => matches!(Press::of(msg), Some((_, true))),
            _ => false,
        });
        let desk = lock(&self.motions.desk);
        let muted = desk.mute.contains(&at) || desk.says_other(at, &self.target_name);
        drop(desk);
        if again || typed && muted {
            return;
        }
        self.leaving = false;
        self.capture_at = Some(to);
        self.waiting.pop_front();
        if let Some((Event::Send(Msg::Enter { .. }), _)) = self.waiting.front() {
            self.waiting.pop_front();
            self.motions.behind.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Whether the capture went to session `id`, and the input waits to.
    fn goes_soon(&self, id: u64) -> bool {
        let to = |w: &(Event, Instant)| match w.0 {
            Event::Target(to) => Some(to),
            _ => None,
        };
        self.waiting.iter().rev().find_map(to) == Some(id)
    }

    /// Whether what the capture sends, which `user` gets now, is for the input
    /// helper that is to come ([`Hub::owed`]).
    fn owes(&self, user: u64) -> bool {
        self.owed.is_some() && self.owed == self.capture_at && self.target == Some(user)
    }

    /// `msg` for session `id`, which is not the one it was numbered for, or has
    /// it late: a button where it was made, with all of the motion that `id` was
    /// sent after it.
    fn placed_anew(&self, msg: Msg, id: Option<u64>) -> Msg {
        match msg {
            Msg::ButtonAt {
                button,
                down,
                count,
                at,
                ..
            } if id.is_some_and(|id| self.shared.live.takes_places(id)) => Msg::ButtonAt {
                button,
                down,
                count,
                at,
                before: 0,
                trail: Vec::new(),
            },
            Msg::ButtonAt { button, down, .. } => Msg::Button { button, down },
            m => m,
        }
    }

    /// Whether the input, which is to go to session `to`, the other connection of
    /// the client it is at, is not to yet: the one it leaves, which answers, has
    /// keys, buttons or wheel turns on the way, and what the other one is sent
    /// would go in before those, one let go of there stay down. The capture sends
    /// right up to the moment it goes along, after [`Hub::in_flight`] looked. A
    /// user's Floe off the desktop in front puts none of them in.
    fn goes_over_later(&self, to: u64) -> bool {
        let of = |id| self.members.iter().find(|m| m.id == id);
        let Some((at, to)) = self.target.and_then(of).zip(of(to)) else {
            return false;
        };
        at.helper != to.helper
            && at.slot.is_some()
            && at.slot == to.slot
            && at.can_take()
            && !at.drags_here()
            && !to.drags_here()
            && at.notes.load(Ordering::Acquire)
            && lock(&self.motions.desk)
                .pressed
                .iter()
                .any(|p| p.session == at.id && p.known < p.sent)
    }

    /// `msg` is not for the user's Floe `user`, which has the input yet, by the
    /// word of the input helper there: keeps it for that one.
    fn keeps_for_helper(&mut self, user: Option<u64>, msg: Msg) {
        let full = self.for_helper.len() == MAX_LATE;
        let Some(user) = user.filter(|&u| !full && (self.helper_takes(u) || self.owes(u))) else {
            self.drops_for_helper();
            return;
        };
        // Let go of, and pressed neither since nor before: nobody has that one.
        let pressed = |press| {
            (self.for_helper.iter()).any(|k| Press::of(&k.1) == Some((press, true)))
                || lock(&self.motions.desk).has_down(user, press)
        };
        if matches!(Press::of(&msg), Some((press, false)) if !pressed(press)) {
            return;
        }
        let made = self.made.unwrap_or_else(Instant::now);
        self.for_helper.push((user, msg, made));
        // The input may be that one's by now, with the mouse at rest.
        self.shared.live.goes_now();
    }

    /// No helper gets what was kept for one: what was pressed goes nowhere, and
    /// what was down before is let go of where it is down.
    fn drops_for_helper(&mut self) {
        for (_, msg, _) in std::mem::take(&mut self.for_helper) {
            let Some((press, false)) = Press::of(&msg) else {
                continue;
            };
            let down = |id| lock(&self.motions.desk).has_down(id, press);
            if self.target.is_some_and(down) {
                self.to_target(self.placed_anew(msg, self.target));
            }
        }
    }

    /// The input goes on without what is held: of what was kept for the helper,
    /// what lets go of something that is down here is for here.
    fn lets_go_where_down(&mut self) {
        let mut kept = Vec::new();
        for (user, msg, made) in std::mem::take(&mut self.for_helper) {
            let press = Press::of(&msg);
            let again =
                |k: &(u64, Msg, Instant)| Press::of(&k.1).map(|p| p.0) == press.map(|p| p.0);
            let down = |p| {
                self.target
                    .is_some_and(|t| lock(&self.motions.desk).has_down(t, p))
            };
            match press {
                Some((p, false)) if !kept.iter().any(again) && down(p) => {
                    self.to_target(self.placed_anew(msg, self.target));
                }
                _ => kept.push((user, msg, made)),
            }
        }
        self.for_helper = kept;
    }

    /// When what is kept for the helper is too old.
    fn kept_until(&self) -> Option<Instant> {
        self.for_helper.first().map(|k| k.2 + LATE_MOST)
    }

    /// An input helper is there to get what is typed for the user's Floe `user`,
    /// which has no drag of files.
    fn helper_takes(&self, user: u64) -> bool {
        let name = &self.target_name;
        let of = |m: &&Member| m.name.eq_ignore_ascii_case(name);
        let its = |m: &Member| m.helper && m.proven && !m.hangs;
        self.members.iter().filter(of).any(its)
            && (self.members.iter()).any(|m| m.id == user && !m.helper && !m.drags_here())
    }

    /// Whether `msg` for session `to` does not go there, as
    /// [`Hub::keeps_for_helper`] has it: a key that is not for it, all that
    /// waited for the word that says so, and what comes after those.
    fn is_for_helper(&self, to: Option<u64>, msg: &Msg) -> bool {
        let mut desk = lock(&self.motions.desk);
        let dropped = desk.drops(to, &self.target_name, msg);
        let Some(to) = to.filter(|&t| {
            let muted = desk.mute.contains(&t) || desk.says_other(t, &self.target_name);
            let owed = self.owes(t);
            (!self.for_helper.is_empty() || self.waited && muted || owed)
                && desk.users.contains(&t)
                && (self.helper_takes(t) || owed)
        }) else {
            return dropped;
        };
        let let_go =
            |press| (self.for_helper.iter()).any(|k| Press::of(&k.1) == Some((press, false)));
        match Press::of(msg) {
            Some((press, true)) if !dropped && !(desk.has_down(to, press) && !let_go(press)) => {
                desk.dead.push((self.target_name.clone(), press));
                true
            }
            // In its turn: what was typed before it may not be.
            Some((press, false)) if desk.has_down(to, press) => !self.for_helper.is_empty(),
            None => matches!(msg, Msg::Wheel { .. }),
            _ => dropped,
        }
    }

    /// The input helper that has the input now gets what was kept for it.
    fn tell_kept_for_helper(&mut self, id: u64) {
        // The two may not have been told of each other yet ([`Hub::beside`]).
        let of = |id: u64| self.members.iter().find(|m| m.id == id);
        let its = |(user, _, at): &(u64, Msg, Instant)| {
            let both = of(id).filter(|h| h.helper).zip(of(*user));
            both.is_some_and(|(h, u)| h.name.eq_ignore_ascii_case(&u.name))
                && at.elapsed() <= LATE_MOST
        };
        if !self.for_helper.first().is_some_and(its) {
            // Here again without having left: it is for the helper still.
            if !self.for_helper.first().is_some_and(|k| k.0 == id) {
                self.drops_for_helper();
            }
            return;
        }
        let kept = std::mem::take(&mut self.for_helper);
        self.sends_kept(kept, id);
    }

    /// Session `id`, which has the input, gets what was `kept`.
    fn sends_kept(&mut self, kept: Vec<(u64, Msg, Instant)>, id: u64) {
        let name = self.target_name.clone();
        let its = |press: &Press| kept.iter().any(|k| Press::of(&k.1) == Some((*press, true)));
        (lock(&self.motions.desk).dead)
            .retain(|(n, press)| !(n.eq_ignore_ascii_case(&name) && its(press)));
        let mut placed = false;
        for (_, msg, made) in kept {
            self.made = Some(made);
            let msg = self.placed_anew(msg, Some(id));
            placed |= matches!(msg, Msg::ButtonAt { .. });
            self.to_target(msg);
        }
        if placed {
            // The cursor may be elsewhere by now, and at rest.
            self.shared.live.moves_again();
        }
        self.made = None;
    }

    /// Now, for how old what was copied is.
    fn moment(&self) -> Moment {
        let now = Moment::now();
        #[cfg(test)]
        let now = now.after(Duration::from_millis(self.slept.load(Ordering::Relaxed)));
        now
    }

    fn run(mut self, rx: &mpsc::Receiver<Event>) {
        // Open before any client: one connecting later is sent what was
        // copied here before it came.
        self.open_clip();
        let mut passed_on = false;
        loop {
            self.open_desk(std::mem::take(&mut passed_on));
            self.gone_unanswered();
            self.seat_held_over();
            self.hold_proven();
            self.vouch_over();
            self.mutes();
            self.helps_drag();
            self.lost_over();
            self.turn_over();
            self.tell_left_now();
            if self.kept_until().is_some_and(|t| t <= Instant::now()) {
                self.drops_for_helper();
            }
            let (waited, made) = self.next_waited().unzip();
            self.waited = waited.is_some();
            let event = match (waited, self.retry_in()) {
                (Some(e), _) => Some(e),
                (None, None) => rx.recv().ok(),
                (None, Some(wait)) => match rx.recv_timeout(wait) {
                    Ok(e) => Some(e),
                    Err(RecvTimeoutError::Timeout) => {
                        self.settle();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => None,
                },
            };
            let Some(event) = event else {
                break;
            };
            if !self.waited && self.waits(&event) {
                self.waiting.push_back((event, Instant::now()));
                continue;
            }
            match event {
                Event::Quit => {
                    self.quit(rx);
                    return;
                }
                Event::Send(msg) => {
                    self.made = made;
                    self.passes(msg);
                    self.made = None;
                    passed_on = true;
                }
                Event::Target(id) => self.goes_to(id),
                Event::Comes(name, ip, proven, ready) => self.comes(&name, ip, proven, ready),
                Event::Coming(from) => self.coming.push((from, Instant::now())),
                Event::CameNot(from) => self.came(from),
                Event::Joined(j) => {
                    self.came(j.ip);
                    self.join(*j);
                }
                Event::Gone(id) => {
                    if !self.asks_for_gone(id) {
                        self.gone(id);
                    }
                }
                Event::TurnFrom(id, mine) => self.turn_from(id, mine),
                Event::HelperTaken(id) => {
                    self.probe(id);
                    self.seat_of(id);
                }
                Event::Answered(id) => self.answered(id),
                Event::Hears(id) => {
                    if let Some(m) = self.members.iter_mut().find(|m| m.id == id) {
                        m.hears = true;
                        self.tell_kept();
                        self.seat_of(id);
                    }
                }
                Event::ProofFrom(id, key) => self.proof_from(id, key),
                Event::OwnFrom(id, own) => self.own_from(id, own),
                Event::VouchesAgain(id) => {
                    #[cfg(test)]
                    self.stops(StopsAt::Vouches);
                    self.vouches_again(id)
                }
                Event::LeavesFrom(id, forget) => self.leaves_from(id, forget),
                Event::DragDoneFrom(id, n) => {
                    if let Some(m) = self.members.iter_mut().find(|m| m.id == id)
                        && m.dragging.as_ref().is_some_and(|d| d.n <= n)
                    {
                        m.dragging = None;
                        self.motions.drags(id, None);
                        self.seat_of(id);
                    }
                }
                Event::FrontFrom(id, 0, own) => {
                    if let Some(f) = self.front.as_mut().filter(|f| f.user == id) {
                        f.changes(!own[0].is_zero(), Instant::now());
                    }
                    // Another window came to the front there since the helper
                    // is gone: what was typed before is not for what the next
                    // one finds. The user's Floe is taken at its word only for
                    // what goes in nowhere. Its answer once the next helper is
                    // there is no such news.
                    let of = |m: &&mut Member| m.id == id;
                    let answers = (self.members.iter_mut().find(of))
                        .is_some_and(|m| std::mem::take(&mut m.asked_front));
                    if let Some(h) =
                        (self.seat_held.as_ref()).filter(|h| h.gone == Some(id) && !answers)
                    {
                        self.motions.spoils(h.helper);
                    }
                    if let Some(m) = self.members.iter_mut().find(|m| m.id == id && m.helped) {
                        m.own = !own[0].is_zero();
                        let (name, keeps) = (m.name.clone(), m.keeps());
                        let keeps = keeps && self.proven_helper(&name).is_none_or(|h| h.vouch_own);
                        self.motions.keeps(&name, keeps);
                        self.seat_of(id);
                    }
                    self.owed_goes(id, own[0]);
                    #[cfg(test)]
                    self.heard(!own[0].is_zero());
                }
                Event::FrontFrom(id, n, own) => {
                    if let Some(f) = &mut self.front
                        && (f.user, f.n) == (id, n)
                    {
                        f.answers(own[0], own[1], Instant::now());
                        match std::mem::take(&mut f.gone).then_some(f.helper) {
                            Some(helper) => self.gone(helper),
                            None => self.answered(id),
                        }
                    }
                }
                Event::FilesInFrom(id, copy) => {
                    for m in self.members.iter_mut().filter(|m| m.id == id) {
                        if let Some(d) = m.dragging.as_mut().filter(|d| d.transfer == copy) {
                            d.ended = true;
                        }
                    }
                }
                Event::ClipLocal(Msg::ClipOffer { seq, formats }) => {
                    self.clip_local = None;
                    self.clip_origin = Some((None, seq));
                    self.clip_at = Some(self.moment());
                    let to = self.clip_to(None, seq, (None, seq));
                    // Newer than the clients' offers not put here yet.
                    self.clip_jobs.changed_here();
                    if let Some(link) = &self.clip {
                        link.heard();
                    }
                    self.send_clip(seq, to, Arc::new(formats), None, None);
                }
                Event::ClipLocal(Msg::ClipClear { seq }) => self.clear_members(None, seq),
                Event::ClipLocal(_) => {}
                Event::ClipFrom(id, seq, formats) => self.clip_from(id, seq, formats),
                Event::ClipClearFrom(id, seq) => self.clip_clear_from(id, seq),
                Event::DragCrossed(id, paths) => {
                    log!("files dragged to the client as copy {id:016x}");
                    self.dragged = Some((id, paths));
                    if let Some(s) = &mut self.source {
                        s.crossed();
                    }
                }
                Event::Files(session, conn, socket) => self.files_from(session, conn, socket),
                Event::DragEnded(id) => {
                    log!("drag of copy {id:016x} over: ending the local drag");
                    if self.own_drag.as_ref().is_some_and(|(o, _)| *o == id) {
                        self.own_drag = None;
                    }
                    if let Some(s) = &mut self.source {
                        s.end_drag();
                    }
                }
                Event::DragBack(id, paths) => {
                    log!("drag of copy {id:016x} is back: it goes on here");
                    if self.own_drag.as_ref().is_some_and(|(o, _)| *o == id) {
                        self.own_drag = None;
                    }
                    if let Some(s) = &mut self.source {
                        s.goes_on(paths);
                    }
                }
                Event::DragUnsent => {
                    if let Some(s) = &mut self.source {
                        s.end_unsent();
                    }
                }
                Event::DragSent(session, id, r) => self.drag_sent(session, id, r),
                Event::DragCancelFrom(session, id) => {
                    if self.left.contains(&(id, session)) {
                        continue;
                    }
                    if self
                        .kept
                        .as_ref()
                        .is_some_and(|k| k.id == id && k.to == session)
                    {
                        self.let_go_of_kept();
                    }
                    if let Some(r) = self.relay(id) {
                        let by_source = session == r.source;
                        if by_source || r.to == Some(session) {
                            log!(
                                "client {:?} called off the drag of copy {id:016x}",
                                self.name_of(session)
                            );
                            self.call_off_relay(id, !by_source, by_source);
                        }
                    } else if self.drag.end(id) {
                        log!(
                            "client {:?} called off the drag of copy {id:016x}",
                            self.name_of(session)
                        );
                        if self.dragged.as_ref().is_some_and(|(d, _)| *d == id) {
                            self.dragged = None;
                        }
                        if let Some(f) = &self.files {
                            f.cancel_sending(id);
                        }
                        self.drag.end_local();
                    }
                }
                Event::DragOverFrom(session, side, names) => {
                    let n = names.len();
                    // While its helper has the input, the cursor is on that
                    // one's connection.
                    let taken = self.remote.set_over(session, side, names.clone())
                        || self
                            .helper_of(session)
                            .is_some_and(|h| self.remote.set_over(h, side, names));
                    if taken {
                        if n > 0 {
                            #[cfg(target_os = "linux")]
                            remote_desktop::need();
                            self.drag.tell();
                        }
                        log!(
                            "client {:?}: file drag of {n} item(s) at side {side}",
                            self.name_of(session)
                        );
                    } else {
                        log!(
                            "ignoring DragOver from client {:?}: the cursor is not on it",
                            self.name_of(session)
                        );
                    }
                }
                Event::RelayIn(id, r) => self.relay_in(id, r),
                Event::RelayComing(f) => self.relay_coming(f),
                Event::SinkCalledOff(id) => {
                    if self.relay(id).is_some() {
                        log!(
                            "the drop of copy {id:016x} on the server was called off: \
                             stopping its copy"
                        );
                        self.call_off_relay(id, true, false);
                    }
                }
                Event::DragLanded(from, id, taken) => self.drag_landed(from, id, taken),
                Event::SinkDrops => self.send_edges(),
                Event::CaptureEnded(run, why) => self.capture_ended(run, &why),
                Event::CaptureAnswered => {
                    // A new session of the desktop: the clipboard of the one
                    // before went with it.
                    if self.recovery.down.is_some() {
                        if let Some(link) = self.clip.take() {
                            link.close();
                        }
                        self.clip_jobs.changed_here();
                        self.clip_local = None;
                    }
                    self.recovery.answered(Instant::now());
                    self.settle();
                }
                Event::Clip
                | Event::ClipAcked(_)
                | Event::Mark(_)
                | Event::Closed(_)
                | Event::PingEvery(_)
                | Event::PingNow
                | Event::Write(_) => {}
            }
        }
        self.members.clear();
        self.settle();
    }

    fn relay(&self, id: u64) -> Option<Relay> {
        lock(&self.relays).get(&id).copied()
    }

    fn set_stage(&self, id: u64, stage: Stage) {
        if let Some(r) = lock(&self.relays).get_mut(&id) {
            r.stage = stage;
        }
    }

    fn forget_relay(&self, id: u64) {
        lock(&self.relays).remove(&id);
    }

    /// Sends `msg` to the client of `session`, if it is connected.
    fn send_to(&self, session: u64, msg: Msg) {
        if let Some(m) = self.members.iter().find(|m| m.id == session) {
            m.out.send(msg);
        }
    }

    /// Removes the received copy `id`, on a thread of its own; once
    /// nothing keeps it (a drop whose target still reads it, see
    /// [`clip::files::keep`]).
    fn remove_copy(&self, id: u64) {
        let Some(root) = &self.files_root else {
            return;
        };
        let dir = root.join(clip::files::dir_name(id));
        thread::spawn(move || clip::files::remove_dir(&dir));
    }

    /// `DragSend` of copy `id` went to the client of `session`: the drag
    /// is carried off it, and its files come here as that copy.
    fn relay_from(&mut self, session: u64, id: u64) {
        log!(
            "files dragged off client {:?} as copy {id:016x}",
            self.name_of(session)
        );
        self.sources.retain(|&(i, _)| i != id);
        if self.sources.len() == SOURCES_MAX {
            self.sources.pop_front();
        }
        self.sources.push_back((id, session));
        lock(&self.relays).insert(
            id,
            Relay {
                source: session,
                to: None,
                stage: Stage::Coming,
            },
        );
    }

    /// The `DragFiles` of relayed copy `id` went to the client of
    /// `session`: the copy goes there once it is in. Called off at once
    /// when the source has no file channel to send it on.
    fn relay_to(&self, session: u64, id: u64) {
        let source = {
            let mut relays = lock(&self.relays);
            let Some(r) = relays.get_mut(&id) else {
                return;
            };
            r.to = Some(session);
            r.source
        };
        let attached = self
            .files
            .as_ref()
            .and_then(|f| f.of(source))
            .is_some_and(|f| f.attached());
        if !attached {
            let why = format!("client {:?} has no file channel", self.name_of(source));
            // Behind what the capture sent with the drag, as `drag_not_sent`.
            let _ = self.tx.send(Event::RelayIn(id, Err(why)));
        }
    }

    /// Relayed copy `id` came in from its source, or did not.
    fn relay_in(&mut self, id: u64, r: Result<Vec<PathBuf>, String>) {
        let Some(relay) = self.relay(id) else {
            // Taken by the watcher just as the relay was forgotten.
            if r.is_ok() {
                self.remove_copy(id);
            }
            return;
        };
        match (r, relay.stage) {
            (Ok(_), Stage::Dropped) => {
                log!(
                    "dragged files (copy {id:016x}) came in after the drag was called off; removed"
                );
                self.forget_relay(id);
                self.remove_copy(id);
            }
            (Err(_), Stage::Dropped) => self.forget_relay(id),
            (_, Stage::Going) => {}
            (Err(why), Stage::Coming) => {
                log!("dragged files (copy {id:016x}) not received: {why}; drag called off");
                self.forget_relay(id);
                self.call_off_receiver(id, relay.to);
            }
            (Ok(paths), Stage::Coming) => match relay.to {
                Some(session) => self.relay_on(id, session, paths),
                None => self.relay_to_server(id, relay.source, paths),
            },
        }
    }

    /// Relayed copy `id` is coming in: a drop on the server hears how, so
    /// that it can go before the copy is in. A drag to a client is known
    /// here by then (see [`Relay::to`]).
    fn relay_coming(&mut self, f: clip::files::Finished) {
        let clip::files::Finished::Receiving { id, .. } = &f else {
            return;
        };
        for d in self.members.iter_mut().filter_map(|m| m.dragging.as_mut()) {
            if d.transfer == *id {
                d.still = None;
            }
        }
        let Some(relay) = self.relay(*id) else {
            return;
        };
        if relay.to.is_some() || relay.stage != Stage::Coming {
            return;
        }
        let sink = lock(&self.sink).clone();
        if let Some(sink) = sink {
            sink.coming(f);
        }
    }

    /// Tells the side relayed copy `id` went to that it is not coming.
    fn call_off_receiver(&self, id: u64, to: Option<u64>) {
        match to {
            Some(session) => self.send_to(session, Msg::DragCancel { transfer_id: id }),
            None => {
                let sink = lock(&self.sink).clone();
                if let Some(sink) = sink {
                    sink.cancel(id);
                }
            }
        }
    }

    /// Sends relayed copy `id`, now in, on to the client of `session` under
    /// the same id (store and forward); the drag there drops it once in.
    /// The copy stays here meanwhile, as [`Kept`].
    fn relay_on(&mut self, id: u64, session: u64, paths: Vec<PathBuf>) {
        let sent = self
            .files
            .as_ref()
            .and_then(|f| f.of(session))
            .is_some_and(|f| f.send_as(id, paths.clone()));
        if sent {
            log!(
                "dragged files (copy {id:016x}) in: passing them on to client {:?}",
                self.name_of(session)
            );
            self.set_stage(id, Stage::Going);
            if self.kept.as_ref().is_some_and(|k| k.id != id) {
                self.let_go_of_kept();
            }
            let source = self.relay(id).map_or(session, |r| r.source);
            self.kept = Some(Kept {
                id,
                source,
                to: session,
                paths,
                sent: false,
            });
            return;
        }
        log!(
            "dragged files (copy {id:016x}) not passed on: client {:?} has no file channel; drag called off",
            self.name_of(session)
        );
        self.forget_relay(id);
        self.send_to(session, Msg::DragCancel { transfer_id: id });
        self.remove_copy(id);
    }

    /// Relayed copy `id`, now in, is for a drop on the server: it goes to
    /// the sink, or is removed without one.
    fn relay_to_server(&mut self, id: u64, source: u64, paths: Vec<PathBuf>) {
        self.forget_relay(id);
        let sink = lock(&self.sink).clone();
        match sink {
            Some(sink) => {
                log!("dragged files (copy {id:016x}) in: handing them to the drop on the server");
                self.sunk = Some((id, source, paths.clone()));
                sink.files(id, paths);
            }
            None => {
                log!(
                    "dragged files (copy {id:016x}) in, but this server cannot drop them; removed"
                );
                self.remove_copy(id);
            }
        }
    }

    /// The drag of the [`Kept`] copy is over where it went: the copy goes
    /// once all of it is there, else once its sending ends (see
    /// [`Hub::drag_sent`]).
    fn let_go_of_kept(&mut self) {
        if let Some(k) = self.kept.take()
            && k.sent
        {
            self.remove_copy(k.id);
        }
    }

    /// The drag of copy `id`, relayed to the client of `from`, went on from
    /// there with the cursor, its button still held: to the client of
    /// session `to`, or to the server (`None`). `from` was sent the
    /// `DragCancel` that lets go of its drag of it, and its word on that
    /// drag from now on is not passed on. The copy goes on as it comes
    /// from its source: where the drag went gets it once it is in, or at
    /// once when it is in here already. A drag whose copy is called off or
    /// gone is called off where it went. A drag from the server's own
    /// source (see [`Hub::own_drag`]) has its files sent anew from here to
    /// the client it went to, as when it first crossed.
    fn hand_on(&mut self, from: u64, id: u64, to: Option<u64>) {
        let where_to = match to {
            Some(s) => format!("client {:?}", self.name_of(s)),
            None => "the server".to_string(),
        };
        log!(
            "drag of copy {id:016x} went on from client {:?} to {where_to} with the cursor",
            self.name_of(from)
        );
        self.left.retain(|&(i, _)| i != id);
        if self.left.len() == SOURCES_MAX {
            self.left.pop_front();
        }
        self.left.push_back((id, from));
        if let Some((_, paths)) = self.own_drag.as_ref().filter(|(o, _)| *o == id) {
            let paths = paths.clone();
            if self.drag.hand_on(id) {
                // Still being sent to `from`: stopped there.
                if let Some(f) = self.files.as_ref().and_then(|f| f.of(from)) {
                    f.cancel_sending(id);
                }
                self.stale_send = Some((id, from));
            }
            self.dragged = Some((id, paths));
            return;
        }
        let kept = match self.kept.take() {
            Some(k) if k.id == id => Some(k),
            other => {
                self.kept = other;
                None
            }
        };
        let relay = self.relay(id).filter(|r| r.to == Some(from));
        let copy = match relay.map(|r| r.stage) {
            Some(Stage::Coming) => {
                if let Some(r) = lock(&self.relays).get_mut(&id) {
                    r.to = to;
                }
                // A client is known by its `DragFiles` too (`relay_to`).
                return;
            }
            Some(Stage::Going) => {
                // Still being sent to `from`: stopped there.
                self.forget_relay(id);
                if let Some(f) = self.files.as_ref().and_then(|f| f.of(from)) {
                    f.cancel_sending(id);
                }
                self.stale_send = Some((id, from));
                kept.map(|k| (k.source, k.paths))
            }
            Some(Stage::Dropped) => None,
            None => match kept {
                Some(k) if k.sent && k.to == from => Some((k.source, k.paths)),
                Some(k) => {
                    if k.sent {
                        self.remove_copy(k.id);
                    }
                    None
                }
                None => None,
            },
        };
        match (to, copy) {
            (Some(_), copy) => self.handing = Some((id, copy)),
            (None, Some((source, paths))) => self.relay_to_server(id, source, paths),
            (None, None) => {
                log!(
                    "dragged files (copy {id:016x}) are not coming: drop on the server called off"
                );
                let sink = lock(&self.sink).clone();
                if let Some(sink) = sink {
                    sink.cancel(id);
                }
            }
        }
    }

    /// The `DragFiles` of copy `id`, whose drag went on to the client of
    /// `session` from another client (see [`Hub::hand_on`]), went there:
    /// its copy, in here, goes on to it, or the drag is called off there.
    fn handed_to(&mut self, session: u64, id: u64, copy: Option<(u64, Vec<PathBuf>)>) {
        match copy {
            Some((source, paths)) => {
                lock(&self.relays).insert(
                    id,
                    Relay {
                        source,
                        to: Some(session),
                        stage: Stage::Coming,
                    },
                );
                self.relay_on(id, session, paths);
            }
            None => {
                log!(
                    "dragged files (copy {id:016x}) are not coming: drag called off on client {:?}",
                    self.name_of(session)
                );
                self.send_to(session, Msg::DragCancel { transfer_id: id });
            }
        }
    }

    /// Relayed copy `id` is called off: tells its source and the side it
    /// went to, as asked, and lets go of the copy.
    fn call_off_relay(&self, id: u64, tell_source: bool, tell_receiver: bool) {
        let Some(r) = self.relay(id) else {
            return;
        };
        if tell_source {
            self.send_to(r.source, Msg::DragCancel { transfer_id: id });
        }
        if tell_receiver {
            self.call_off_receiver(id, r.to);
        }
        match r.stage {
            Stage::Coming => self.set_stage(id, Stage::Dropped),
            Stage::Going => {
                self.forget_relay(id);
                if let Some(f) = r.to.and_then(|s| self.files.as_ref()?.of(s)) {
                    f.cancel_sending(id);
                }
                self.remove_copy(id);
            }
            Stage::Dropped => {}
        }
    }

    /// Client `session` went away: drags relayed from it whose copy is not
    /// all in are called off where they went, and drags relayed to it at
    /// their source.
    fn relays_gone(&self, session: u64) {
        let ids: Vec<(u64, Relay)> = lock(&self.relays)
            .iter()
            .filter(|(_, r)| r.source == session || r.to == Some(session))
            .map(|(id, r)| (*id, *r))
            .collect();
        for (id, r) in ids {
            if r.source == session {
                // A copy all in still goes on.
                if r.stage != Stage::Going {
                    self.call_off_relay(id, false, true);
                    self.forget_relay(id);
                }
            } else {
                self.call_off_relay(id, true, false);
            }
        }
    }

    /// The drop of copy `id` ended where it went, on the client of `from`
    /// or on the server (`None`), `taken` or not: the client the drag came
    /// from hears, else it came from here and what is told of its copy
    /// goes or not (see `clip::files::notice`).
    fn drag_landed(&mut self, from: Option<u64>, id: u64, taken: bool) {
        if let Some(session) = from {
            if self.left.contains(&(id, session)) {
                // It let go of the drag that went on from it.
                return;
            }
            if self
                .kept
                .as_ref()
                .is_some_and(|k| k.id == id && k.to == session)
            {
                self.let_go_of_kept();
            }
        }
        let how = if taken { "taken" } else { "not taken" };
        match self.sources.iter().position(|&(i, _)| i == id) {
            Some(i) => {
                let source = self.sources[i].1;
                if from == Some(source) {
                    return;
                }
                self.sources.remove(i);
                log!(
                    "drop of copy {id:016x} {how}: telling client {:?}",
                    self.name_of(source)
                );
                self.send_to(
                    source,
                    Msg::DragLanded {
                        transfer_id: id,
                        taken,
                    },
                );
            }
            None if from.is_some() => {
                log!("drop of copy {id:016x} {how} on the client");
                if taken {
                    clip::files::notice::drop_taken(id);
                } else {
                    clip::files::notice::drop_not_taken(id);
                }
            }
            None => {}
        }
    }

    /// The copy of a dragged file list to the client of `session` ended: a
    /// failed one calls the drag off on the client, which would otherwise
    /// wait for it.
    fn drag_sent(&mut self, session: Option<u64>, id: u64, r: Result<(), String>) {
        let stale = session.is_some_and(|s| self.stale_send == Some((id, s)));
        // Sent, they may still be on their way for long.
        for m in self.members.iter_mut().filter(|_| !stale && r.is_err()) {
            if let Some(d) = m.dragging.as_mut().filter(|d| d.transfer == id) {
                d.ended = true;
            }
        }
        if stale {
            self.stale_send = None;
            if r.is_err() {
                log!(
                    "passing dragged files (copy {id:016x}) on to the client its drag left stopped"
                );
            }
            return;
        }
        if let Some(relay) = self.relay(id) {
            if relay.stage != Stage::Going {
                return;
            }
            self.forget_relay(id);
            let kept = self.kept.as_ref().is_some_and(|k| k.id == id);
            match r {
                Ok(()) => {
                    log!("dragged files (copy {id:016x}) passed on");
                    if let Some(k) = self.kept.as_mut().filter(|_| kept) {
                        // Kept while its drag may go on.
                        k.sent = true;
                        return;
                    }
                }
                Err(why) => {
                    log!("dragged files (copy {id:016x}) not passed on: {why}; drag called off");
                    if kept {
                        self.kept = None;
                    }
                    if let Some(to) = relay.to {
                        self.send_to(to, Msg::DragCancel { transfer_id: id });
                    }
                }
            }
            self.remove_copy(id);
            return;
        }
        if !self.drag.end(id) {
            return;
        }
        if let Err(why) = r {
            log!("dragged files (copy {id:016x}) not sent: {why}; drag called off");
            self.to_target(Msg::DragCancel { transfer_id: id });
            self.drag.end_local();
        }
    }

    /// Releases local input, passes on what the capture sent on its way out
    /// (key releases and Leave), says Bye to every client and forgets them.
    /// The file channels close meanwhile: neither the input nor Bye waits for
    /// one that is held up.
    fn quit(&mut self, rx: &mpsc::Receiver<Event>) {
        self.goes_on();
        if let Some(c) = self.capture.take() {
            c.ask_to_stop();
            // It may take long to end after it let go of the input: what is
            // held on the client is let go of meanwhile.
            while !c.stopped() {
                if let Ok(event) = rx.recv_timeout(Duration::from_millis(10)) {
                    self.at_quit(event);
                }
            }
            c.stop();
        }
        // Copies on their way are told as dropped for the quit.
        let files = self.files.as_ref().map(|f| f.quit_all());
        self.stop_source();
        let closed = files.as_ref().is_none_or(|f| f.wait(QUIT_FILES_SOON));
        for event in rx.try_iter() {
            self.at_quit(event);
        }
        for m in &self.members {
            m.out.send(Msg::Bye);
        }
        // Each session writes Bye before it sees its socket close.
        thread::sleep(Duration::from_millis(200));
        for m in &self.members {
            let _ = m.socket.shutdown(std::net::Shutdown::Both);
        }
        if !closed && files.is_some_and(|f| !f.wait(QUIT_FILES)) {
            log!(
                "a file channel did not close in {} s; not waited for",
                QUIT_FILES.as_secs()
            );
        }
        self.members.clear();
        self.settle();
    }

    /// What waits goes on.
    fn goes_on(&mut self) {
        while let Some((event, made)) = self.waiting.pop_front() {
            self.made = Some(made);
            self.at_quit(event);
        }
        (self.made, self.over_since) = (None, None);
    }

    /// What came while the server quits.
    fn at_quit(&mut self, event: Event) {
        let passed_on = matches!(event, Event::Send(_));
        match event {
            Event::Send(msg) => self.passes(msg),
            Event::Target(id) => self.goes_to(id),
            // Too late to join: dropping it shuts its socket down, which
            // ends its session. So does dropping one still queued when
            // the hub ends.
            Event::Joined(j) => drop(j),
            _ => {}
        }
        self.open_desk(passed_on);
    }

    /// Has the capture send keys, buttons and wheel turns to the session its
    /// messages go to now by itself; with `passed_on`, one more of those it
    /// left to the hub is on its way.
    fn open_desk(&self, passed_on: bool) {
        let placed = |m: &&Member| Some(m.id) == self.target && m.slot.is_some();
        let to = self.members.iter().find(placed);
        let mut desk = lock(&self.motions.desk);
        if desk.open.as_ref().map(|o| o.id) != to.map(|m| m.id) {
            desk.open = to.map(|m| Open {
                id: m.id,
                name: m.name.clone(),
                out: m.out.clone(),
            });
        }
        drop(desk);
        if passed_on {
            self.motions.behind.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn name_of(&self, id: u64) -> &str {
        self.members
            .iter()
            .find(|m| m.id == id)
            .map_or("?", |m| m.name.as_str())
    }

    /// The capture sent `msg`. What it says of what is held goes once it is
    /// known where the input goes ([`Hub::goes_to`]), which comes next.
    fn passes(&mut self, msg: Msg) {
        match msg {
            Msg::Helper(HelperNote::Kept) => self.leaving = true,
            msg if self.capture_at != self.target => {
                self.to_target(self.placed_anew(msg, self.target));
            }
            msg => self.to_target(msg),
        }
    }

    /// The input goes to session `id`. Where that is gone by now and the client's
    /// other connection, which has the input, is not, it stays there, with what
    /// is held: what was typed since is for that one, or the next helper's
    /// ([`Hub::owed`]).
    fn goes_to(&mut self, id: u64) {
        self.capture_at = Some(id);
        let there = |id| self.members.iter().any(|m| m.id == id);
        let stays = |at: u64| {
            at == id && self.leaving
                || !there(id) && there(at) && (self.leaving || self.shared.live.succeeds(at, id))
        };
        if self.target.is_some_and(stays) {
            self.leaving = false;
            return;
        }
        if std::mem::take(&mut self.leaving) {
            if let Some(from) = self.target {
                self.withhold(from, id);
                let mut desk = lock(&self.motions.desk);
                if let Some(p) = desk.pressed.iter_mut().find(|p| p.session == from) {
                    p.kept = true;
                }
            }
            self.to_target(Msg::Helper(HelperNote::Kept));
        } else {
            self.nothing_held(id);
        }
        self.target = Some(id);
        if let Some(m) = self.members.iter().find(|m| m.id == id) {
            self.target_name = m.name.clone();
        }
    }

    /// The cursor comes to the client of session `id` with nothing held, and
    /// what is let go of from now on is not told there: nor is anything held that
    /// a connection of it that is gone had down.
    fn nothing_held(&mut self, id: u64) {
        let Some(m) = self.members.iter().find(|m| m.id == id) else {
            return;
        };
        let gone = |p: &Pressed| !self.members.iter().any(|o| o.id == p.session);
        for p in &mut lock(&self.motions.desk).pressed {
            if !p.name.eq_ignore_ascii_case(&m.name) || !gone(p) {
                continue;
            }
            if p.button() || p.presses.iter().any(|p| p.1) {
                // Nobody would let go of what goes in now.
                p.waiting.clear();
            }
            for p in &mut p.presses {
                p.1 = false;
            }
        }
    }

    fn to_target(&mut self, msg: Msg) {
        let target = match (&msg, self.target) {
            // A drag is the user's Floe's, whichever has the input. A
            // `DragFiles` the engine sends the helper is one the user's Floe
            // cannot take now; the helper refuses it.
            (Msg::DragCancel { .. } | Msg::DragSend { .. }, Some(t)) => self.user_of(t).or(Some(t)),
            (_, t) => t,
        };
        if self.is_for_helper(target, &msg) {
            self.keeps_for_helper(target, msg);
            return;
        }
        match msg {
            Msg::Leave => self.drops_for_helper(),
            Msg::Turn { mine: false } => self.lets_go_where_down(),
            _ => {}
        }
        let (mut dragged, mut relayed, mut called_off) = (None, None, None);
        let (mut sunk, mut handed) = (None, None);
        // A drag that went on to a server with nothing to drop it is
        // called off, as before it could go on.
        let handed_on = match &msg {
            Msg::DragCancel { transfer_id } => self
                .remote
                .take_handed_on(*transfer_id)
                .filter(|to| to.is_some() || lock(&self.sink).is_some())
                .map(|to| (*transfer_id, to)),
            _ => None,
        };
        match &msg {
            Msg::DragFiles { transfer_id, .. }
                if self.handing.as_ref().is_some_and(|(h, _)| h == transfer_id) =>
            {
                handed = self.handing.take();
            }
            Msg::DragFiles { transfer_id, .. } if self.relay(*transfer_id).is_some() => {
                relayed = Some(*transfer_id);
            }
            Msg::DragFiles { transfer_id, .. }
                if self.sunk.as_ref().is_some_and(|(s, ..)| s == transfer_id) =>
            {
                sunk = Some(*transfer_id);
            }
            Msg::DragFiles { transfer_id, .. } => dragged = Some(*transfer_id),
            Msg::DragCancel { transfer_id }
                if handed_on.is_none() && self.relay(*transfer_id).is_some() =>
            {
                called_off = Some(*transfer_id);
            }
            Msg::DragSend { transfer_id } => {
                if let Some(session) = target {
                    self.relay_from(session, *transfer_id);
                }
            }
            _ => {}
        }
        // The capture called off the relayed drag where it went (the
        // cursor left with its button held): so is it at its source.
        if let Some(id) = called_off {
            self.call_off_relay(id, true, false);
        }
        if let (Some((id, to)), Some(from)) = (handed_on, target) {
            self.hand_on(from, id, to);
        }
        if let (Msg::DragFiles { transfer_id, .. }, Some(id)) = (&msg, target) {
            self.drag_starts(id, *transfer_id);
        }
        // Called off where the input does not stay: nothing to wait for.
        if let Msg::DragCancel { transfer_id } = &msg {
            for m in self.members.iter_mut().filter(|m| Some(m.id) == target) {
                if (m.hangs || !m.claims)
                    && (m.dragging.take_if(|d| d.transfer == *transfer_id)).is_some()
                {
                    self.motions.drags(m.id, None);
                }
            }
        }
        if let Some(t) = target {
            self.note_pressed(t, &msg);
        }
        // What the client's user's Floe hears of a cursor that goes to the
        // helper, and the helper of input that comes from there.
        let note = match (&msg, target) {
            (Msg::Enter { .. }, Some(t)) => {
                let user = self.user_of(t);
                let passed = self.passed.take();
                if user.is_some() && user == passed {
                    self.send_to(t, Msg::Helper(HelperNote::Here));
                }
                user.map(|u| (u, HelperNote::Here))
            }
            (Msg::Leave, Some(t)) => self.user_of(t).map(|u| (u, HelperNote::Away)),
            (Msg::Turn { mine: false } | Msg::Helper(HelperNote::Kept), _) => {
                self.passed = target;
                self.drag_passed(target);
                None
            }
            _ => None,
        };
        if let Some((user, note)) = note {
            self.send_to(user, Msg::Helper(note));
        }
        let Some(m) = self.members.iter().find(|m| Some(m.id) == target) else {
            if let Some(t) = target {
                self.shared.live.caught_up(t);
            }
            if let Some(id) = dragged {
                self.drag_not_sent(None, id, "no client to send them to".into());
            }
            if let Some(id) = relayed {
                log!("dragged files (copy {id:016x}) have no client to go to; drag called off");
                self.call_off_relay(id, true, false);
            }
            if sunk.is_some()
                && let Some((id, ..)) = self.sunk.take()
            {
                log!("dragged files (copy {id:016x}) have no client to go to; removed");
                self.remove_copy(id);
            }
            if let Some((id, Some(_))) = handed {
                log!("dragged files (copy {id:016x}) have no client to go to; removed");
                self.remove_copy(id);
            }
            return;
        };
        let msg = match msg {
            Msg::DragFiles { transfer_id, names }
                if relayed.is_some() || sunk.is_some() || handed.is_some() =>
            {
                Msg::DragFiles {
                    transfer_id,
                    names: relayed_names(names),
                }
            }
            m => m,
        };
        let cursor = match &msg {
            Msg::Enter { .. } => Some(layout::Cursor::Client(m.name.clone())),
            Msg::Leave => Some(layout::Cursor::Server),
            _ => None,
        };
        if let Msg::Enter { x, y } = &msg {
            log!("cursor on client {:?} at ({x}, {y})", m.name);
        }
        let entered = matches!(msg, Msg::Enter { .. });
        m.out.send(msg);
        let id = m.id;
        if entered {
            self.pass_pressed(id);
            self.comes.take_if(|(user, _)| *user == id);
            self.tell_left(id);
            self.tell_kept_for_helper(id);
        }
        if let Some(c) = cursor {
            self.cursor_to(c);
            self.quicken();
        }
        if let Some(transfer) = dragged {
            self.send_dragged(id, transfer);
        }
        if let Some(transfer) = relayed {
            self.relay_to(id, transfer);
        }
        if sunk.is_some() {
            self.relay_on_from_server(id);
        }
        if let Some((transfer, copy)) = handed {
            self.handed_to(id, transfer, copy);
        }
    }

    /// The `DragFiles` of the relayed copy handed to the drop on the server
    /// went to the client of `session`: that drag went on there with the
    /// cursor (the sink let go of it, see `sink::CarriedOn`), and the copy,
    /// in here already, goes on to it as a relayed one.
    fn relay_on_from_server(&mut self, session: u64) {
        let Some((id, source, paths)) = self.sunk.take() else {
            return;
        };
        lock(&self.relays).insert(
            id,
            Relay {
                source,
                to: Some(session),
                stage: Stage::Coming,
            },
        );
        self.relay_on(id, session, paths);
    }

    /// The `DragFiles` of transfer `id` went to the client of `session`:
    /// sends the dragged files to that client, and only to it.
    fn send_dragged(&mut self, session: u64, id: u64) {
        let paths = match self.dragged.take() {
            Some((d, paths)) if d == id => paths,
            other => {
                self.dragged = other;
                return self.drag_not_sent(Some(session), id, "its files are not known".into());
            }
        };
        let sent = self
            .files
            .as_ref()
            .and_then(|f| f.of(session))
            .is_some_and(|f| f.send_as(id, paths.clone()));
        if !sent {
            let why = format!("client {:?} has no file channel", self.name_of(session));
            self.drag_not_sent(Some(session), id, why);
            return;
        }
        self.own_drag = Some((id, paths));
    }

    /// The files of drag `id` cannot go. Queued behind what the capture sent
    /// with the drag, so the client hears `DragCancel` after `DragFiles`.
    fn drag_not_sent(&self, session: Option<u64>, id: u64, why: String) {
        let _ = self.tx.send(Event::DragSent(session, id, Err(why)));
    }

    /// A file channel for `session`: its client's from now on, or kept until
    /// the session joins. Closed when it comes from elsewhere than the
    /// session.
    fn files_from(&mut self, session: u64, conn: Conn, socket: TcpStream) {
        if let Some(m) = self.members.iter().find(|m| m.id == session) {
            let from = socket.peer_addr().map(|a| a.ip().to_canonical());
            if from.as_ref().ok() != Some(&m.ip) {
                log!(
                    "file channel of session {session} closed: it came from {}, client {:?} from {}",
                    from.map_or_else(|e| e.to_string(), |ip| ip.to_string()),
                    m.name,
                    m.ip
                );
                return;
            }
            match &self.files {
                Some(f) => {
                    f.attach(session, conn, socket);
                    f.back(session, &m.name);
                }
                None => log!("file channel of session {session} closed: file copy is off"),
            }
            #[cfg(test)]
            lock(&FILES_TAKEN).push(session);
            return;
        }
        self.early_files
            .retain(|e| e.at.elapsed() < EARLY_FILES_WAIT);
        if self.early_files.len() >= MAX_EARLY_FILES {
            log!("file channel of session {session} closed: too many wait for their session");
            return;
        }
        self.early_files.push(EarlyFiles {
            session,
            at: Instant::now(),
            conn,
            socket,
        });
    }

    fn join(&mut self, j: Joined) {
        // One that has yet to prove itself takes the place of none that did,
        // nor any where a helper's key is known by now: it had none to prove
        // as it said `Hello`, and connects again.
        if j.helper && !j.proven {
            let known = self.pins.as_ref().map(|p| p.expected(&j.name));
            let proven = self.proven_helper(&j.name).is_some();
            if proven || !matches!(known, None | Some(Ok(None))) {
                log!(
                    "client {:?}: closed a connection that says it is its input helper, and did not prove it",
                    j.name
                );
                return;
            }
        }
        if j.helper
            && !j.proven
            && let Some(user) = self
                .members
                .iter()
                .find(|m| !m.helper && m.name.eq_ignore_ascii_case(&j.name))
            && user.ip != j.ip
        {
            log!(
                "client {:?}: closed an input helper's connection from {}: its user's Floe is connected from {}",
                j.name,
                j.ip,
                user.ip
            );
            return;
        }
        let plan = self.shared.plan.clone();
        let slot = plan.slot_for(&j.name);
        // Nor does one of another name, which a placement for any client has
        // the place of: any program there can say that name. But for a helper
        // that was known before that one. The client there, were it pushed out,
        // would be back in two seconds and push this one out.
        let place = |m: &&Member| slot.is_some() && m.slot == slot && m.proven;
        let its = self.members.iter().filter(place);
        if let Some(h) = its.clone().find(|m| {
            let known = |p: &HelperPins| p.known_before(&j.name, &m.name);
            let before = j.proven
                && self
                    .pins
                    .as_ref()
                    .is_some_and(|p| known(p).unwrap_or(false));
            !m.name.eq_ignore_ascii_case(&j.name) && !lock(&m.pulse).ended && !before
        }) {
            log!(
                "client {:?}: closed: client {:?} has its place, and its input helper is connected. Name the clients in the layout to have both",
                j.name,
                h.name
            );
            return;
        }
        // The older connection of this very client, of the same kind (its
        // user's Floe, or its input helper), its input helper's from
        // elsewhere than its user's Floe, and any other client in the same
        // place, are closed. A connection of the other kind stays: the
        // client's two connections take turns with its input.
        let mut from = None;
        while let Some(i) = self.members.iter().position(|m| {
            let same = m.name.eq_ignore_ascii_case(&j.name);
            // Not one that proved itself: whoever holds the pairing secret
            // can connect as the user's Floe from another address.
            let stray = !j.helper && m.helper && m.ip != j.ip && !m.proven;
            (same && (m.helper == j.helper || stray)) || (!same && slot.is_some() && m.slot == slot)
        }) {
            let old = &self.members[i];
            let again = old.name.eq_ignore_ascii_case(&j.name);
            let pushed_out = if again {
                !old.helper && !j.helper
            } else {
                !lock(&old.pulse).ended
            };
            if pushed_out && old.ip != j.ip {
                from = Some((old.ip, old.name.clone()));
            }
            if again && old.helper != j.helper {
                log!(
                    "client {:?}: closing its input helper's connection from {}: its user's Floe connected from {}",
                    j.name,
                    old.ip,
                    j.ip
                );
            } else if again {
                log!(
                    "client {:?} connected again: closing its older {}connection",
                    j.name,
                    if j.helper { "input helper's " } else { "" }
                );
            } else {
                log!(
                    "client {:?} takes the place of client {:?}: closing that one",
                    j.name,
                    old.name
                );
            }
            let _ = old.socket.shutdown(std::net::Shutdown::Both);
            // Its place, and the cursor on it, are left for the newer
            // connection ([`Hub::seat`]). A drag of files is not: its
            // `Event::Gone` finds it taken out already.
            let old = old.id;
            self.take_out(i, again);
            self.relays_gone(old);
        }
        let on_takeover = lock(&ON_TAKEOVER).clone();
        if let (Some((from, old_name)), Some(tell)) = (from, on_takeover) {
            tell(Takeover {
                name: j.name.clone(),
                old_name,
                from,
                to: j.ip,
            });
        }
        match slot {
            Some(s) => {
                let p = &plan.placements()[s];
                log!(
                    "client {:?} is the screen {} of {}",
                    j.name,
                    p.side,
                    p.of.as_deref().unwrap_or("the server")
                );
            }
            None => log!(
                "client {:?} is not in the layout: connected, but the cursor does not go there",
                j.name
            ),
        }
        (self.shared.live).tells_places(j.id, &j.motion.strokes);
        if !j.helper {
            lock(&self.motions.desk).users.push(j.id);
        }
        self.motions.insert(j.id, j.motion);
        let socket = j.socket.keep();
        // A client refused for its version before came back updated.
        if let Ok(a) = socket.peer_addr() {
            self.status.clear_mismatch(&a.ip().to_string());
        }
        if !j.monitors.list().is_empty() {
            self.status.set_screen(&j.name, j.monitors.list());
        }
        let met = self.moment();
        let joined = Instant::now();
        self.members.push(Member {
            id: j.id,
            name: j.name,
            app: j.app,
            helper: j.helper,
            proven: j.proven,
            vouch_own: false,
            own_since: None,
            vouch_due: j.proven.then(Instant::now),
            quick_since: None,
            leaves: false,
            stays: j.stays,
            ip: j.ip,
            joined,
            size: j.size,
            present: layout::Present {
                id: j.id,
                size: j.size,
                scale_pct: j.scale_pct,
                monitors: j.monitors,
            },
            claims: !j.helper,
            turn_due: (j.helper && j.proven).then(|| joined + NEXT_READY),
            claimed: None,
            released: None,
            notes: j.notes,
            late: j.late,
            own: false,
            passing: None,
            asked_front: false,
            catches_up: None,
            marks: 0,
            helped: false,
            hears: false,
            pulse: j.pulse,
            hangs: false,
            lapsed: false,
            handed: false,
            vouched_now: false,
            behind: false,
            pinged: PING_INTERVAL,
            drags: 0,
            dragging: None,
            rate: None,
            slot,
            out: j.out,
            clip: j.clip,
            clip_last: None,
            met,
            socket,
            edges: None,
        });
        // Its first keepalive may have come before it joined, with nobody
        // here to hear of it: the next chance is its first ping, a second on.
        self.probe(j.id);
        if let Some(s) = slot {
            if self.members.last().is_some_and(|m| m.proven) {
                self.lost_helpers.retain(|l| l.slot != s);
            }
            self.seat(s);
            self.home_if_gone(s);
            self.recovery.joined(Instant::now());
            #[cfg(target_os = "linux")]
            remote_desktop::may_ask();
        }
        // Before anyone hears of the client: what is copied again once it
        // is there goes to it.
        self.clip_by_joined(j.id);
        self.clip_to_joined(j.id);
        self.settle();
        let (early, rest) = std::mem::take(&mut self.early_files)
            .into_iter()
            .partition(|e| e.session == j.id);
        self.early_files = rest;
        for e in early {
            self.files_from(e.session, e.conn, e.socket);
        }
    }

    /// Forgets member `i`; its session ends on its own. The other
    /// connection of the same client, if it has one, takes its place.
    fn remove(&mut self, i: usize) {
        let m = &self.members[i];
        let (slot, id) = (m.slot, m.id);
        let twin = self
            .members
            .iter()
            .any(|o| o.id != id && o.slot.is_some() && o.slot == slot);
        self.holds_gone_seat(i);
        let m = &self.members[i];
        if let Some(slot) = slot.filter(|_| m.proven && !m.leaves) {
            self.lost_helpers.retain(|l| l.slot != slot);
            let at = Instant::now();
            self.lost_helpers.push(LostHelper { slot, at });
        }
        self.take_out(i, twin);
        if twin && let Some(s) = slot {
            self.seat(s);
            self.shared.live.caught_up(id);
            self.home_if_gone(s);
        }
    }

    /// The other connection of the client of session `id`, of the kind
    /// `helper` says, when its helper takes the input: both were told.
    fn beside(&self, id: u64, helper: bool) -> Option<u64> {
        let m = self
            .members
            .iter()
            .find(|m| m.id == id && m.helped && m.helper != helper)?;
        self.members
            .iter()
            .find(|o| o.helper == helper && o.helped && o.slot.is_some() && o.slot == m.slot)
            .map(|o| o.id)
    }

    /// The input helper that takes the input of the client whose user's
    /// Floe is session `user`.
    fn helper_of(&self, user: u64) -> Option<u64> {
        self.beside(user, true)
    }

    /// The user's Floe of the client whose input session `helper` takes.
    fn user_of(&self, helper: u64) -> Option<u64> {
        self.beside(helper, false)
    }

    /// [`Hub::seat`] for the client of session `id`.
    fn seat_of(&mut self, id: u64) {
        let slot = self
            .members
            .iter()
            .find(|m| m.id == id)
            .and_then(|m| m.slot);
        if let Some(s) = slot
            && self.seat(s)
        {
            self.settle();
        }
    }

    /// Tells session `id`, when it is the user's Floe of a client whose
    /// helper takes the input, the rate of the motion that goes to that one,
    /// if it changed.
    fn tell_rate(&mut self, id: u64) {
        let Some(helper) = self.helper_of(id) else {
            return;
        };
        let here = self.target == Some(helper);
        let now = self.status.snapshot().rate;
        let Some(m) = self.members.iter_mut().find(|m| m.id == id) else {
            return;
        };
        let rate = match (here, now, m.rate) {
            (true, Rate::Live(hz), _) => HelperNote::Rate { hz, live: true },
            (true, Rate::Last(hz), _) | (false, _, Some(HelperNote::Rate { hz, .. })) => {
                HelperNote::Rate { hz, live: false }
            }
            _ => return,
        };
        if m.rate != Some(rate) {
            m.rate = Some(rate);
            m.out.send(Msg::Helper(rate));
        }
    }

    /// `msg` goes to session `id`: keeps what is down there.
    fn note_pressed(&mut self, id: u64, msg: &Msg) {
        let counted = is_counted(msg);
        let left = matches!(msg, Msg::Leave | Msg::Turn { mine: false });
        if !counted && !left {
            return;
        }
        let mut desk = lock(&self.motions.desk);
        let known = desk.pressed.iter().any(|p| p.session == id);
        let placed = |m: &Member| m.id == id && m.slot.is_some();
        if !known && (!counted || !self.members.iter().any(placed)) {
            return;
        }
        if let Some((helper, press)) = desk.presses_anew(id, self.name_of(id), msg) {
            (desk.unheard).retain(|u| u.helper != helper || Press::Button(u.button) != press);
            self.send_to(helper, press.note(true));
        }
        let p = desk.of(id, self.name_of(id));
        if counted {
            p.takes_of(msg, None, self.made.unwrap_or_else(Instant::now));
        } else {
            p.left();
        }
    }

    /// The input leaves session `from`, which may be gone, for the client's
    /// other connection `to`: see [`Desk::withholds`].
    fn withhold(&mut self, from: u64, to: u64) {
        if self.members.iter().any(|m| m.id == to && m.helper) {
            return;
        }
        let mut desk = lock(&self.motions.desk);
        let of = |p: &&Pressed| p.session == from && !p.user;
        let Some(name) = desk.pressed.iter().find(of).map(|p| p.name.clone()) else {
            return;
        };
        let members = &self.members;
        let of = |id| members.iter().find(|m| m.id == id);
        let mut front = self.front.clone();
        if let Some(f) = &mut front
            && let Some(v) = self.vouched(f.helper)
        {
            v.holds(f);
        }
        let (left, told) =
            desk.withholds(&name, front.as_ref(), of, |id| self.vouched_till_now(id));
        drop(desk);
        self.leaves_down(&name, left);
        lets_go(&mut self.left_down, &name, told);
    }

    /// The cursor entered session `id`: what the server had the client's
    /// other connection, there or gone, press and that is down, or may be,
    /// is this one's now.
    fn pass_pressed(&mut self, id: u64) {
        let Some(m) = self.members.iter().find(|m| m.id == id) else {
            return;
        };
        if !m.notes.load(Ordering::Acquire) {
            if m.helper {
                self.pass_pressed_later(id);
            }
            return;
        }
        // The input is here again, or went on: what was to be forgotten here
        // is not any more.
        let (name, helper) = (m.name.clone(), m.helper);
        self.forgets.retain(|f| !f.name.eq_ignore_ascii_case(&name));
        let mut passed = Vec::new();
        // The user's Floe only while it is on the desktop in front: keys typed
        // on a UAC prompt or the lock screen are not for it.
        let takes_late = m.late.load(Ordering::Acquire) && (helper || m.claims);
        let mut front = self.front.take().filter(|f| f.user == id);
        // What the client's helper that proved itself said, it there or gone.
        let vouched = front.as_ref().and_then(|f| self.vouched(f.helper));
        if let (Some(f), Some(v)) = (&mut front, &vouched) {
            v.holds(f);
        }
        let (mut late, mut none_late) = (None, None);
        let mut catches_up = None;
        let mut desk = lock(&self.motions.desk);
        // What the helper before this one, which is gone, was sent for an
        // administrator's window or a UAC prompt and did not answer for:
        // this one goes on with its word, as it alone sees how many of them
        // that one put in.
        let gone = |p: &Pressed| !self.members.iter().any(|o| o.id == p.session);
        // What came after that one was gone goes on without what was too old
        // by then.
        for p in &mut desk.pressed {
            if p.session != id && !p.user && p.name.eq_ignore_ascii_case(&name) && gone(p) {
                let left = p.drops_old(p.old_at());
                leaves_down(&mut self.left_down, &name, left, None);
            }
        }
        let left = |p: &Pressed| {
            p.session != id
                && p.name.eq_ignore_ascii_case(&m.name)
                && (!p.keeps && !p.user && gone(p) && p.late_at().is_some())
        };
        let carries = helper && takes_late && desk.pressed.iter().any(left);
        let mut carried = None;
        let counts_anew = |desk: &mut Desk| {
            // None without one it could not have guessed.
            let word = proto::random_word().ok();
            let same = |o: &&Member| !o.helper && o.name.eq_ignore_ascii_case(&m.name);
            let user = self.members.iter().find(same);
            let p = desk.of(id, &m.name);
            p.keeps = user.is_some_and(Member::keeps) && (!m.proven || m.vouch_own);
            p.counts_anew(word, &m.out);
            p.worded = None;
        };
        if helper && takes_late && !carries {
            counts_anew(&mut desk);
        }
        if !helper {
            desk.of(id, &m.name).user = true;
            let members = &self.members;
            let of = |id| members.iter().find(|m| m.id == id);
            let said = |id| self.vouched_till_now(id);
            let (left, told) = desk.withholds(&m.name, front.as_ref(), of, said);
            leaves_down(&mut self.left_down, &m.name, left, None);
            lets_go(&mut self.left_down, &m.name, told);
        }
        if let Some(p) = desk.pressed.iter_mut().find(|p| p.session == id)
            && std::mem::take(&mut p.kept)
        {
            passed.extend(p.presses.extract_if(.., |p| p.1));
        }
        let (mut began, mut users) = (BTreeMap::new(), BTreeSet::new());
        for p in &mut desk.pressed {
            if p.session != id
                && p.name.eq_ignore_ascii_case(&m.name)
                && (m.helped || self.shared.live.paired(p.session, id) || helper && gone(p))
            {
                let other = self.members.iter().find(|o| o.id == p.session);
                if let Some(o) = other.filter(|o| o.hangs || p.known < p.sent) {
                    let known = p.known;
                    let late = p.presses.iter().filter(|&&(.., at)| at > known);
                    self.overdue.push(Overdue {
                        name: o.name.clone(),
                        helper: o.helper,
                        upto: (p.session, p.sent),
                        presses: late.map(|p| p.0).collect(),
                    });
                }
                // One that gets on puts them in itself. A drag of files has
                // the button. Nor is any for the user's Floe that was made for
                // another window than the one in front, or an administrator's.
                // What was not for the user's Floe is for the next helper, which
                // looks itself at what is in front.
                let next = carries && carried.is_none() && left(p);
                // Nor what came after a helper that proved itself last said
                // that the user's own windows are in front.
                let said = self.vouched_till_now(p.session);
                let user = !helper
                    && m.dragging.is_none()
                    && other.is_none_or(|o| o.hangs)
                    && p.goes_to_user(front.as_ref(), said);
                if takes_late && (next || user) {
                    let first = p.waiting.front().map(|w| w.n);
                    if next {
                        carried = p.carried();
                    } else {
                        late = p.late();
                    }
                    // How many are typed on a UAC prompt is nobody's to see.
                    if user && let Some(Msg::Late { presses, .. }) = &late {
                        let wheel = presses.iter().filter(|p| p.wheel.is_some()).count();
                        log!(
                            "client {:?}: {} key(s) and button(s) and {wheel} wheel turn(s) go there",
                            m.name,
                            presses.len() - wheel
                        );
                    }
                    if let Some(first) = first {
                        // What it says of them is said there.
                        p.presses.retain(|&(.., at)| at < first);
                    }
                } else if !helper
                    && takes_late
                    && m.dragging.is_none()
                    && other.map_or_else(|| p.presses.iter().any(|p| p.1), |o| o.hangs)
                {
                    // One that is gone for the server may be there with what
                    // it holds all the same: it sees that by this.
                    none_late = p.none_late();
                }
                if !helper && p.presses.iter().any(|p| p.1) {
                    self.forgets.push(Forgets {
                        name: name.clone(),
                        from: p.session,
                        to: id,
                        at: Instant::now(),
                    });
                }
                // What it says of the keys it has is known here alone.
                let vouched = self.vouched(p.session);
                for (press, ..) in &p.presses {
                    let said = vouched
                        .zip(p.began.get(press))
                        .is_some_and(|(v, at)| v.said(*at));
                    if p.user || said || p.is_users(press, front.as_ref()) {
                        users.insert(*press);
                    }
                }
                p.users.clear();
                passed.append(&mut p.presses);
                began.append(&mut p.began);
                p.waiting.clear();
                p.held = None;
            }
        }
        let mut lates = match carried {
            Some(c) => desk.of(id, &m.name).carries_on(c),
            None => Vec::new(),
        };
        if carries && lates.is_empty() {
            counts_anew(&mut desk);
        }
        if late.is_some() {
            catches_up = Some(Instant::now());
        }
        lates.extend(late);
        for &(press, down, _) in &passed {
            m.out.send(press.note(down));
        }
        // It may hang or be gone before it heard, or before it looked: the
        // user's Floe looks at them as a helper does.
        let told = Some((id, Instant::now()));
        let up: Vec<Press> = passed.iter().filter(|p| !p.1).map(|p| p.0).collect();
        desk.told_up(m, &up);
        leaves_down(&mut self.left_down, &name, up, told);
        // By then it has what is held there.
        if let Some(none_late) = none_late {
            m.out.send(none_late);
        }
        if passed.is_empty() && lates.is_empty() {
            return;
        }
        let mut down: Vec<_> = passed.iter().filter(|p| p.1).map(|p| p.0).collect();
        let mut up = Vec::new();
        for late in lates {
            if let Msg::Late { presses, .. } = &late {
                for p in presses.iter().filter(|p| p.wheel.is_none()) {
                    let press = p.button.map_or(Press::Key(p.code), |b| Press::Button(b.0));
                    down.retain(|&d| d != press);
                    up.retain(|&u| u != press);
                    if p.down { &mut down } else { &mut up }.push(press);
                }
            }
            m.out.send(late);
        }
        if !helper {
            // None of them goes in where it does not know which did: the next
            // helper looks.
            leaves_down(&mut self.left_down, &name, up, None);
        }
        let down = down.into_iter().map(|p| (p, true, 0));
        let p = desk.of(id, &m.name);
        p.presses.extend(down);
        p.began.append(&mut began);
        p.users.append(&mut users);
        let members = &self.members;
        desk.pressed
            .retain(|p| !p.presses.is_empty() || members.iter().any(|m| m.id == p.session));
        drop(desk);
        if catches_up.is_some()
            && let Some(m) = self.members.iter_mut().find(|m| m.id == id)
        {
            m.catches_up = catches_up;
            // Behind the `Msg::Late`: what it answers after this, it answers
            // after that.
            m.marks = m.out.mark();
        }
    }

    /// [`Hub::pass_pressed`] to the input helper `id`, which is not known yet to
    /// take what it says: what the one before it, which is gone, had down is told
    /// once it is.
    fn pass_pressed_later(&mut self, id: u64) {
        let name = self.name_of(id).to_owned();
        let mut desk = lock(&self.motions.desk);
        let gone = |p: &Pressed| !self.members.iter().any(|o| o.id == p.session);
        let (mut up, mut down, mut began) = (Vec::new(), Vec::new(), BTreeMap::new());
        for p in &mut desk.pressed {
            if p.name.eq_ignore_ascii_case(&name) && gone(p) {
                for (press, held, _) in p.presses.drain(..) {
                    if held { &mut down } else { &mut up }.push(press);
                }
                began.append(&mut p.began);
            }
        }
        if !down.is_empty() {
            // It is let go of there as the rest is.
            let p = desk.of(id, &name);
            p.presses.extend(down.into_iter().map(|p| (p, true, 0)));
            p.began.append(&mut began);
        }
        drop(desk);
        self.leaves_down(&name, up);
    }

    /// See [`Hub::tell_left`].
    fn leaves_down(&mut self, name: &str, presses: Vec<Press>) {
        leaves_down(&mut self.left_down, name, presses, None);
    }

    /// [`Hub::tell_left`] for each input helper that is there and answers:
    /// nothing stays down until the cursor is there again. Not while the
    /// user's Floe has the input, which may press the same again before the
    /// helper looks. One that is gone before it answered may not have heard.
    fn tell_left_now(&mut self) {
        if self.left_down.is_empty() {
            return;
        }
        let members = &self.members;
        self.left_down.retain_mut(|l| {
            let Some((id, at)) = l.told else {
                return true;
            };
            let Some(m) = members.iter().find(|m| m.id == id) else {
                l.told = None;
                return true;
            };
            let answered = lock(&m.pulse).answered;
            !answered.is_some_and(|(sent, _)| sent > at + LOOKS_BY)
        });
        // One whose client's user's Floe is not there is to take all there is.
        let alone = |m: &Member| {
            let user = |u: &Member| !u.helper && u.name.eq_ignore_ascii_case(&m.name);
            !members.iter().any(user)
        };
        let to = |m: &&Member| m.helper && (m.helped || alone(m)) && !m.hangs;
        let cursor = self.watch.get().cursor;
        let user = |m: &&Member| {
            self.target.is_some()
                && self.target == self.user_of(m.id)
                && cursor == layout::Cursor::Client(m.name.clone())
        };
        let ids = members.iter().filter(to).filter(|m| !user(m)).map(|m| m.id);
        for id in ids.collect::<Vec<u64>>() {
            self.tell_left(id);
        }
    }

    /// What the client of the input helper `id` had down as both its
    /// connections were lost, as the user's Floe was, or as
    /// [`Desk::withholds`] had the helper let go of it, is not any more, unless
    /// it is held by now. One that was still there let go of it on its own, but
    /// one killed meanwhile did not. It looks which of them are down. A newer
    /// one knows by itself what the helper before it left, but not what the
    /// user's Floe did, nor what was let go of after that.
    fn tell_left(&mut self, id: u64) {
        let Some(m) = self.members.iter().find(|m| m.id == id && m.helper) else {
            return;
        };
        if !m.notes.load(Ordering::Acquire) {
            return;
        }
        let mut desk = lock(&self.motions.desk);
        let held = |press: Press| {
            let its = |&(p, down, _): &(Press, bool, u64), of| p == press && (down || of == id);
            let of = |p: &&Pressed| p.name.eq_ignore_ascii_case(&m.name);
            let mut of = desk.pressed.iter().filter(of);
            of.any(|p| p.presses.iter().any(|q| its(q, p.session)))
        };
        let mut left = Vec::new();
        for l in &self.left_down {
            if l.told.is_none() && l.name.eq_ignore_ascii_case(&m.name) && !held(l.press) {
                left.push(l.press);
            }
        }
        left.sort_unstable();
        for press in &left {
            m.out.send(press.note(false));
        }
        desk.told_up(m, &left);
        // After they were sent: a ping from before that says nothing of them.
        let told = Some((id, Instant::now()));
        for l in &mut self.left_down {
            if l.name.eq_ignore_ascii_case(&m.name) && left.contains(&l.press) {
                l.told = told;
            }
        }
    }

    /// Has the input helpers that are there in place of one that may not have
    /// heard it forget what the user's Floe holds now, once that one is known
    /// to have been told: until then nobody else would let go of it.
    fn tell_kept(&mut self) {
        let (members, target) = (&self.members, self.target);
        self.forgets.retain(|f| {
            let has_it = members.iter().any(|m| {
                let answered = lock(&m.pulse).answered;
                m.id == f.to && answered.is_some_and(|(sent, _)| sent > f.at)
            });
            let new = members.iter().find(|m| {
                m.helper && m.hears && m.id != f.from && m.name.eq_ignore_ascii_case(&f.name)
            });
            let Some(new) = new.filter(|_| has_it) else {
                return true;
            };
            // Not with the input there by now: it would take that for the
            // input leaving. It forgot all of it as the cursor entered.
            if target != Some(new.id) {
                new.out.send(Msg::Helper(HelperNote::Kept));
            }
            false
        });
    }

    /// Session `id` answered: once it put in all that was on the way there as
    /// the input went on without it, the other one is told of that. Not with the
    /// input there again, which may have one of those down since.
    fn is_in(&mut self, id: u64) {
        let known = (lock(&self.motions.desk).pressed.iter())
            .find(|p| p.session == id)
            .map(|p| p.known);
        let by_now = |o: &Overdue| o.upto.0 == id && known.is_some_and(|n| n >= o.upto.1);
        if !self.overdue.iter().any(by_now) {
            return;
        }
        if self.target == Some(id) {
            self.overdue.retain(|o| !by_now(o));
        } else {
            self.tell_overdue(id);
        }
    }

    /// Session `back` hung and gets on again, or put in all it was sent before
    /// the input went on without it, or a new one is there in its place: what it had yet to put in as the input went elsewhere
    /// ([`Overdue`]) may have gone in now. The side that has the input looks
    /// at those keys and buttons, and so does this one should it get the
    /// input back.
    fn tell_overdue(&mut self, back: u64) {
        let Some(m) = self.members.iter().find(|m| m.id == back) else {
            return;
        };
        let of = |o: &Overdue| o.helper == m.helper && o.name.eq_ignore_ascii_case(&m.name);
        let mut late: Vec<Press> = Vec::new();
        for o in self.overdue.iter().filter(|o| of(o)) {
            late.extend(&o.presses);
        }
        self.overdue.retain(|o| !of(o));
        late.sort_unstable();
        late.dedup();
        if late.is_empty() {
            return;
        }
        let to = self.beside(back, !m.helper).unwrap_or(back);
        let mut desk = lock(&self.motions.desk);
        let p = desk.of(to, self.name_of(to));
        let mut notes = Vec::new();
        for press in late {
            let was = p.presses.iter().find(|p| p.0 == press);
            notes.push(press.note(was.is_some_and(|p| p.1)));
            if was.is_none() {
                p.presses.push((press, false, p.sent + 1));
            }
        }
        drop(desk);
        for note in notes {
            self.send_to(to, note);
        }
        // The user's Floe lets go of one that is down there and not held: the
        // helper that got on presses nothing before that is over.
        if to != back
            && let Some(u) = self.members.iter_mut().find(|m| m.id == to && !m.helper)
            && u.late.load(Ordering::Acquire)
        {
            u.catches_up = Some(Instant::now());
            // Behind those notes, as behind a `Msg::Late`.
            u.marks = u.out.mark();
        }
    }

    /// The input left the user's Floe of the client of session `id`, which
    /// knows, and nothing is on its way to its input helper: that one lets go
    /// now of what the user's Floe let go of in a drag and is down still
    /// ([`Pressed::went_in`]). The cursor may not go there again for long, and
    /// as it does, a button down is a new one. Kept all the same, for the next
    /// helper.
    fn tell_doubted(&self, id: u64) {
        let of = |id: Option<u64>| self.members.iter().find(|m| Some(m.id) == id);
        let (Some(h), Some(u)) = (
            of(self.beside(id, true)).or(of(Some(id)).filter(|m| m.helper)),
            of(self.beside(id, false)).or(of(Some(id)).filter(|m| !m.helper)),
        ) else {
            return;
        };
        let there = matches!(self.watch.get().cursor, layout::Cursor::Client(_))
            && self.target == Some(u.id);
        if h.hangs || !h.hears || !h.late.load(Ordering::Acquire) || there {
            return;
        }
        let answered = lock(&u.pulse).answered;
        if !lock(&h.pulse).waiting.is_empty() {
            return;
        }
        let mut desk = lock(&self.motions.desk);
        let Some(p) = desk.pressed.iter_mut().find(|p| p.session == u.id) else {
            return;
        };
        let knows = |left: Instant| answered.is_some_and(|(at, _)| at > left);
        if p.known < p.doubted || !p.left.is_some_and(knows) {
            return;
        }
        p.left = None;
        let to = p.doubted;
        let up = p.presses.iter().filter(|p| !p.1 && p.2 <= to);
        let up: Vec<Press> = up.map(|p| p.0).collect();
        for press in &up {
            h.out.send(press.note(false));
        }
        if !up.is_empty() {
            h.out.send(Msg::Helper(HelperNote::Kept));
        }
        desk.told_up(h, &up);
    }

    /// Client `id`, which takes `Msg::Helper`, answered a ping: what it was
    /// sent before that went in. Looks whether its client's other
    /// connection still answers too, and whether a drag there is held up.
    fn answered(&mut self, id: u64) {
        self.probe(id);
        self.tell_kept();
        self.tell_rate(id);
        let Some(m) = self.members.iter().find(|m| m.id == id) else {
            return;
        };
        let (answered, passed) = {
            let pulse = lock(&m.pulse);
            (pulse.answered, pulse.passed())
        };
        if let Some((sent, _)) = answered {
            let mut desk = lock(&self.motions.desk);
            desk.unheard.retain_mut(|u| {
                u.heard |= u.helper == id && u.at < sent;
                !u.heard || u.at.elapsed() < LOOKED
            });
        }
        if let Some((_, presses)) = answered
            && let Some(p) = lock(&self.motions.desk)
                .pressed
                .iter_mut()
                .find(|p| p.session == id)
        {
            p.heard(passed);
            p.went_in(presses);
        }
        self.tell_doubted(id);
        let helper = m.helper;
        self.is_in(id);
        let Some(other) = self.beside(id, !helper) else {
            return;
        };
        let pulse = |id: u64| {
            let m = self.members.iter().find(|m| m.id == id);
            m.map_or((None, None, true), |m| {
                let p = lock(&m.pulse);
                (p.answered.map(|(at, _)| at), p.beat, p.steady())
            })
        };
        let (this, that) = (pulse(id), pulse(other));
        let behind_none = |id: u64| {
            let desk = lock(&self.motions.desk);
            let its = desk.pressed.iter().find(|p| p.session == id);
            its.is_none_or(|p| p.known >= p.sent)
        };
        let all_in = [id, other].map(|id| (id, behind_none(id)));
        let asks = self.asks_front([(id, that), (other, this)]);
        let mut seat = self.members.iter().any(|m| {
            m.passing.is_some_and(|since| {
                all_in.contains(&(m.id, true)) || m.id == id && since.elapsed() >= HANG
            })
        });
        let mut back = None;
        for (id, (answered, beat, steady)) in [(id, that), (other, this)] {
            let Some(m) = self.members.iter_mut().find(|m| m.id == id) else {
                continue;
            };
            let pulse = lock(&m.pulse);
            let (behind, quiet) = (pulse.behind(answered), pulse.quiet(beat));
            let caught_up = pulse.past(m.marks);
            drop(pulse);
            if m.catches_up.is_some() && caught_up && all_in.contains(&(id, true)) {
                m.catches_up = None;
                seat = true;
            }
            // One that hung gets on again once it answers.
            let hangs = behind >= HANG && (m.hangs || quiet && steady) && asks != Some(id);
            m.behind = behind >= BEHIND && !hangs;
            if hangs != m.hangs {
                m.hangs = hangs;
                seat = true;
                if !hangs {
                    back = Some(id);
                }
                log!(
                    "client {:?}: its {} {}",
                    m.name,
                    if m.helper {
                        "input helper"
                    } else {
                        "user's Floe"
                    },
                    if hangs {
                        "does not answer while the other does"
                    } else {
                        "answers again"
                    }
                );
            }
        }
        self.lapse();
        self.quicken();
        if let Some(id) = back {
            self.tell_overdue(id);
        }
        for id in [id, other] {
            seat |= self.drag_held_up(id);
            self.drag_dropped(id);
        }
        if seat {
            self.seat_of(id);
        }
    }

    /// See [`Member::lapsed`].
    fn lapse(&mut self) {
        let lapsed = |h: &Member| h.hangs && h.proven && (h.lapsed || !self.vouches(h));
        let lapsed: Vec<bool> = self.members.iter().map(lapsed).collect();
        for (m, lapsed) in self.members.iter_mut().zip(lapsed) {
            m.lapsed = lapsed;
        }
    }

    /// The input helper of `sides` (each with what the other answered) that
    /// is found to hang, while its client's user's Floe has yet to answer
    /// what is in front there ([`Front`]).
    fn asks_front(&mut self, sides: [(u64, Answers); 2]) -> Option<u64> {
        let side = |helper: bool| {
            let of = |&(id, that): &(u64, _)| {
                let m = self.members.iter().find(|m| m.id == id)?;
                (m.helper == helper).then_some((m, that))
            };
            sides.iter().find_map(of)
        };
        if let Some(f) = self.front.as_ref().filter(|f| f.gone) {
            return Some(f.helper);
        }
        let ((h, (answered, beat, steady)), (u, _)) = (side(true)?, side(false)?);
        let hangs = {
            let pulse = lock(&h.pulse);
            steady && pulse.behind(answered) >= HANG && pulse.quiet(beat)
        };
        if h.hangs || !hangs {
            if !h.hangs {
                self.front = None;
            }
            return None;
        }
        let asked = self
            .front
            .as_ref()
            .filter(|f| (f.helper, f.user) == (h.id, u.id));
        if let Some(f) = asked {
            return (f.own_since.is_none() && f.asked.elapsed() < FRONT_WAIT).then_some(h.id);
        }
        let (helper, user) = (h.id, u.id);
        self.asks(helper, user, false).then_some(helper)
    }

    /// Whether session `id` holds keys, or may: whether its client's user's
    /// Floe is to be told of them goes by what was in front there.
    fn leaves_keys(&self, id: u64) -> bool {
        let key = |p: &(Press, bool, u64)| matches!(p.0, Press::Key(_));
        let desk = lock(&self.motions.desk);
        let mut of = desk.pressed.iter().filter(|p| p.session == id);
        of.any(|p| p.presses.iter().any(key))
    }

    /// Whether session `id`, an input helper's, was sent anything not known to
    /// have gone in that only the next one could take.
    fn leaves_for_next(&self, id: u64) -> bool {
        let left = |p: &Pressed| p.session == id && !p.keeps && p.late_at().is_some();
        lock(&self.motions.desk).pressed.iter().any(left)
    }

    /// Whether session `id` was sent keys or buttons not known to have gone
    /// in that its client's other connection could still take.
    fn leaves_some(&self, id: u64) -> bool {
        lock(&self.motions.desk)
            .pressed
            .iter()
            .any(|p| p.session == id && p.late_since().is_some())
    }

    /// Whether a key or a button is down by session `id`.
    fn holds_some(&self, id: u64) -> bool {
        lock(&self.motions.desk)
            .pressed
            .iter()
            .any(|p| p.session == id && p.presses.iter().any(|&(_, down, _)| down))
    }

    /// [`Hub::leaves_some`] of an input helper of client `name` that is gone.
    fn leaves_some_of(&self, name: &str) -> bool {
        lock(&self.motions.desk)
            .pressed
            .iter()
            .any(|p| !p.user && p.name.eq_ignore_ascii_case(name) && p.late_since().is_some())
    }

    /// Asks the user's Floe `user` what is in front there, for what `helper`
    /// had yet to answer for; false when there is none of that for it. Of one
    /// that is `gone` with the input there is always: what is typed until the
    /// capture goes on goes to that one still.
    fn asks(&mut self, helper: u64, user: u64, gone: bool) -> bool {
        let takes = |u: &&Member| {
            u.id == user && u.late.load(Ordering::Acquire) && u.keeps() && u.dragging.is_none()
        };
        let Some(u) = self.members.iter().find(takes) else {
            return false;
        };
        let has_input = || {
            let seated = self.shared.live.read();
            seated.iter().flatten().any(|p| p.id == helper)
        };
        if !(gone && has_input()) && !self.leaves_some(helper) && !self.leaves_keys(helper) {
            return false;
        }
        self.fronts = self.fronts.wrapping_add(1).max(1);
        u.out.send(Msg::Helper(HelperNote::AskFront(self.fronts)));
        self.front = Some(Front {
            helper,
            user,
            n: self.fronts,
            asked: Instant::now(),
            own_since: None,
            only_since: None,
            told: None,
            past: false,
            gone: false,
        });
        true
    }

    /// Session `id` is gone. When that was an input helper killed with keys or
    /// buttons it had yet to answer for, its client's user's Floe is asked
    /// first, and [`Hub::gone`] is for after that: whether it is so.
    fn asks_for_gone(&mut self, id: u64) -> bool {
        let Some(user) = self.user_of(id) else {
            return false;
        };
        self.drops_old(id);
        let asked = self.front.as_ref().is_some_and(|f| f.helper == id);
        if !asked && !self.asks(id, user, true) {
            return false;
        }
        let Some(f) = &mut self.front else {
            return false;
        };
        f.gone = f.own_since.is_none();
        f.gone
    }

    /// [`Pressed::drops_old`] of session `id`, which is gone.
    fn drops_old(&mut self, id: u64) {
        let mut desk = lock(&self.motions.desk);
        let Some(p) = desk.pressed.iter_mut().find(|p| p.session == id) else {
            return;
        };
        let (name, most) = (p.name.clone(), p.old_at());
        let presses = p.drops_old(most);
        drop(desk);
        self.leaves_down(&name, presses);
    }

    /// A helper that is gone is not waited for any longer than [`FRONT_WAIT`].
    fn gone_unanswered(&mut self) {
        if let Some(f) = &mut self.front
            && f.gone
            && f.asked.elapsed() >= FRONT_WAIT
        {
            f.gone = false;
            let helper = f.helper;
            self.gone(helper);
        }
    }

    /// The drag of files that went to session `id`, a user's Floe, was let go
    /// of there, and the client's input helper, which proved itself, does not
    /// vouch for what is in front: the drop needs no more input, and what is
    /// typed now is the helper's. Any program of the user can say that it has
    /// such a drag, and never that it is over.
    fn drag_dropped(&mut self, id: u64) {
        let Some(m) = self.members.iter().find(|m| m.id == id) else {
            return;
        };
        let from = m.dragging.as_ref().map_or(0, |d| d.from);
        // Once the button it begins with went there and is up again.
        let up = |p: &Pressed| p.session == id && p.sent != from && !p.button();
        if m.drags_here()
            && self
                .proven_helper(&m.name)
                .is_some_and(|h| !self.vouches(h))
            && lock(&self.motions.desk).pressed.iter().any(up)
        {
            self.drag_passed(Some(id));
        }
    }

    /// Calls the drag of files off that went to session `id`, once its
    /// files are there and its buttons up for [`DRAG_END_WAIT`] and it is
    /// not over all the same, or once its files did not get on for
    /// [`DRAG_STILL`] ([`DRAG_TAIL`]) with its buttons up; whether it did.
    fn drag_held_up(&mut self, id: u64) -> bool {
        let holds = lock(&self.motions.desk)
            .pressed
            .iter()
            .any(|p| p.session == id && p.button());
        let drag = self.members.iter().find(|m| m.id == id);
        let Some(moved) = drag
            .and_then(|m| m.dragging.as_ref())
            .map(|d| self.moved(id, d.transfer))
        else {
            return false;
        };
        let Some(m) = self.members.iter_mut().find(|m| m.id == id) else {
            return false;
        };
        let Some(d) = &mut m.dragging else {
            return false;
        };
        if holds {
            d.since = None;
            d.still = None;
            return false;
        }
        let (transfer_id, ended) = (d.transfer, d.ended);
        if ended {
            // One that hangs cannot say that it is over.
            if m.hangs {
                d.since = None;
                return false;
            }
            if d.since.get_or_insert_with(Instant::now).elapsed() < DRAG_END_WAIT {
                return false;
            }
            log!(
                "client {:?}: the drag of copy {transfer_id:016x} does not end there: called off",
                m.name
            );
        } else {
            let most = match moved {
                Moved::Written => DRAG_TAIL,
                _ => DRAG_STILL,
            };
            match d.still {
                Some((was, at)) if was == moved => {
                    if at.elapsed() < most {
                        return false;
                    }
                }
                _ => {
                    d.still = Some((moved, Instant::now()));
                    return false;
                }
            }
            log!(
                "client {:?}: the files of dragged copy {transfer_id:016x} did not get on for {} s ({moved:?}): called off",
                m.name,
                most.as_secs()
            );
        }
        self.call_drag_off(id);
        true
    }

    /// Calls the drag of files off that went to session `id`, if one did.
    fn call_drag_off(&mut self, id: u64) {
        let Some(m) = self.members.iter_mut().find(|m| m.id == id) else {
            return;
        };
        let Some(d) = m.dragging.take() else {
            return;
        };
        let transfer_id = d.transfer;
        self.motions.drags(id, None);
        m.out.send(Msg::DragCancel { transfer_id });
        if !d.ended {
            self.stop_dragged(id, transfer_id);
        }
    }

    /// How far the files of the drag of copy `id` are on their way to the
    /// client of `session`.
    fn moved(&self, session: u64, id: u64) -> Moved {
        if self.left.contains(&(id, session)) {
            return Moved::Elsewhere;
        }
        if self
            .relay(id)
            .is_some_and(|r| r.to == Some(session) && r.stage == Stage::Coming)
        {
            return Moved::Coming;
        }
        match self.files.as_ref().and_then(|f| f.sending(session, id)) {
            Some(n) => Moved::Writing(n),
            None => Moved::Written,
        }
    }

    /// Stops the files of the drag of copy `id`, called off on the client of
    /// `session` it went to, where they come from. One that went on from
    /// there with the cursor has them go where it went: they stay.
    fn stop_dragged(&mut self, session: u64, id: u64) {
        if self.left.contains(&(id, session)) {
            return;
        }
        if self
            .kept
            .as_ref()
            .is_some_and(|k| k.id == id && k.to == session)
        {
            self.let_go_of_kept();
        }
        if self.relay(id).is_some_and(|r| r.to == Some(session)) {
            self.call_off_relay(id, true, false);
        } else if self.drag.end(id) {
            if let Some(f) = self.files.as_ref().and_then(|f| f.of(session)) {
                f.cancel_sending(id);
            }
            self.drag.end_local();
        }
    }

    /// Sends a motion that moves nothing to session `id`, an input helper
    /// that takes `Msg::Helper` and is not known to get motion yet: with the
    /// input on its turn, too, or it would have no more than turns for good.
    fn probe(&self, id: u64) {
        let wanted = self
            .members
            .iter()
            .any(|m| m.id == id && m.helper && !m.hears && m.notes.load(Ordering::Acquire));
        if wanted {
            self.motions.probe(id);
        }
    }

    /// Has the two connections of a client whose helper takes its input
    /// pinged more often while the cursor is there, and more so while one of
    /// them is behind the other.
    fn quicken(&mut self) {
        let on_client = matches!(self.watch.get().cursor, layout::Cursor::Client(_));
        let slot = self
            .members
            .iter()
            .find(|m| on_client && Some(m.id) == self.target)
            .and_then(|m| m.slot);
        // One that proved itself also while the two take turns: its word is
        // looked at as closely then ([`Hub::vouches`]).
        let there = |m: &Member| (m.helped || m.proven) && slot.is_some() && m.slot == slot;
        let goes_over = self.over_since.is_some();
        let late = |m: &Member| m.behind || m.passing.is_some() || goes_over;
        let quick = if self.members.iter().any(|m| there(m) && late(m)) {
            PING_BEHIND
        } else {
            PING_QUICK
        };
        for m in &mut self.members {
            let every = if there(m) { quick } else { PING_INTERVAL };
            if m.pinged != every {
                if (every < PING_INTERVAL) != (m.pinged < PING_INTERVAL) {
                    m.quick_since = (every < PING_INTERVAL).then(Instant::now);
                }
                m.pinged = every;
                let _ = m.out.tx.send(Event::PingEvery(every));
            }
        }
    }

    /// `DragFiles` goes to session `id`: a user's Floe keeps the input until
    /// it says that drag is over ([`HelperNote::DragDone`]).
    fn drag_starts(&mut self, id: u64, transfer: u64) {
        let Some(m) = self.members.iter_mut().find(|m| m.id == id && !m.helper) else {
            return;
        };
        m.drags = m.drags.wrapping_add(1);
        let from = self.motions.drags(id, Some(&m.name));
        m.dragging = Some(Dragging {
            from,
            n: m.drags,
            transfer,
            ended: false,
            since: None,
            still: None,
            passed: false,
        });
        self.seat_of(id);
        self.shared.live.caught_up(id);
    }

    /// The input went from session `id` to the client's other connection:
    /// a drag of files there does not get it back, but is watched on until
    /// it is over (see [`Hub::drag_held_up`]).
    fn drag_passed(&mut self, id: Option<u64>) {
        let Some(m) = self.members.iter_mut().find(|m| Some(m.id) == id) else {
            return;
        };
        if let Some(d) = &mut m.dragging {
            d.passed = true;
            let id = m.id;
            self.seat_of(id);
        }
    }

    /// Tells the connections of the client in `slot` whether its input
    /// helper takes all of its input: it does while both take
    /// `Msg::Helper` and the motion gets to the helper. One whose other is
    /// gone takes turns again.
    fn agree(&mut self, slot: usize) {
        let here = |m: &&mut Member| m.slot == Some(slot);
        let of = |members: &[Member], helper: bool| {
            members
                .iter()
                .find(|m| m.slot == Some(slot) && m.helper == helper)
                .is_some_and(|m| m.notes.load(Ordering::Acquire) && (m.hears || !helper))
        };
        let on = of(&self.members, false) && of(&self.members, true);
        let helper_id = self
            .members
            .iter()
            .find(|m| m.slot == Some(slot) && m.helper)
            .map(|m| m.id);
        let mut told = Vec::new();
        for m in self.members.iter_mut().filter(here) {
            if on == m.helped {
                continue;
            }
            told.push(m.id);
            m.helped = on;
            m.hangs = false;
            m.lapsed = false;
            m.behind = false;
            m.rate = None;
            m.own = false;
            let note = if on { HelperNote::On } else { HelperNote::Off };
            m.out.send(Msg::Helper(note));
            if on && !m.helper && m.late.load(Ordering::Acquire) {
                m.asked_front = true;
                m.out.send(Msg::Helper(HelperNote::AskFront(0)));
            }
            // The cursor is on it already, by the helper.
            if on
                && !m.helper
                && self.target.is_some()
                && self.target == helper_id
                && self.watch.get().cursor == layout::Cursor::Client(m.name.clone())
            {
                m.out.send(Msg::Helper(HelperNote::Here));
            }
            if m.helper {
                log!(
                    "client {:?}: {}",
                    m.name,
                    if on {
                        "its input helper takes its input, whatever window is in front"
                    } else {
                        "its user's Floe and its input helper take turns with its input"
                    }
                );
            }
        }
        if on {
            if let Some(h) = helper_id.filter(|h| told.contains(h)) {
                self.tell_nothing_held(h);
            }
            told.into_iter().for_each(|id| self.tell_overdue(id));
        }
    }

    /// The input helper `helper` just got its client's input to take. When
    /// that is not there and its user's Floe holds nothing, nor may, says so
    /// with a `Leave`: what a helper before it was ended with is down all the
    /// same, and it may let go of that. Else it hears [`HelperNote::Kept`].
    fn tell_nothing_held(&mut self, helper: u64) {
        let Some(m) = self.members.iter().find(|m| m.id == helper) else {
            return;
        };
        let held = |p: &Pressed| {
            p.name.eq_ignore_ascii_case(&m.name) && p.presses.iter().any(|&(_, down, _)| down)
        };
        let forgets = |f: &Forgets| f.name.eq_ignore_ascii_case(&m.name);
        if self.target == Some(helper)
            || self.forgets.iter().any(forgets)
            || lock(&self.motions.desk).pressed.iter().any(held)
        {
            return;
        }
        m.out.send(Msg::Leave);
    }

    /// The cursor was on a connection gone now, of the client in `slot`,
    /// and no other connection of it took its place: the cursor is home.
    fn home_if_gone(&mut self, slot: usize) {
        let seated = self.shared.live.read().get(slot).copied().flatten();
        if seated.is_none()
            && let Some(t) = self.target
            && !self.members.iter().any(|m| m.id == t)
        {
            self.target = None;
            self.cursor_to(layout::Cursor::Server);
        }
    }

    /// Member `i` is about to be forgotten: notes what is the next input helper's
    /// where the capture went there and the input did not yet.
    fn owes_next(&mut self, i: usize) {
        let m = &self.members[i];
        if !m.helper || !self.goes_soon(m.id) {
            return;
        }
        let held = self.seat_held.as_ref().is_some_and(|h| h.helper == m.id);
        let front = self.front.as_ref().filter(|f| f.helper == m.id);
        let said = self.vouched(m.id).filter(|v| v.since.is_some());
        let own = |at| front.is_none_or(|f| f.was_own(at)) && said.is_none_or(|v| v.covers(at));
        let others = |w: &(Event, Instant)| {
            matches!(&w.0, Event::Send(msg) if matches!(Press::of(msg), Some((_, true))))
                && !own(w.1)
        };
        let desk = lock(&self.motions.desk);
        let muted = |t| desk.mute.contains(&t) || desk.says_other(t, &m.name);
        let owes = held || self.target.is_some_and(muted) || self.waiting.iter().any(others);
        self.owed = owes.then_some(m.id);
    }

    /// The user's Floe `user` says for how long the window in front there is the
    /// user's own: what was typed for the helper that was gone before the input
    /// got there is that one's then, if it was all typed since.
    fn owed_goes(&mut self, user: u64, own: Duration) {
        let Some(helper) = self.owed.filter(|_| self.owes(user) && !own.is_zero()) else {
            return;
        };
        let said = self.vouched(helper);
        let its = |k: &(u64, Msg, Instant)| {
            k.0 == user && k.2.elapsed() <= own && said.is_none_or(|v| v.covers(k.2))
        };
        let claims = |m: &Member| m.id == user && m.claims;
        if self.members.iter().any(claims) && self.for_helper.iter().all(its) {
            self.owed = None;
            let kept = std::mem::take(&mut self.for_helper);
            self.sends_kept(kept, user);
        }
    }

    /// Forgets member `i`. With `replaced`, another connection of the same
    /// client takes its place: its placement and the cursor are left for
    /// [`Hub::seat`] to hand over ([`layout::Live::hand_over`]).
    fn take_out(&mut self, i: usize, replaced: bool) {
        // Its last word holds for what it was sent until now: it would have
        // said so had another window come, unless it was kept from it.
        if let Some(mut said) = self.vouched(self.members[i].id) {
            said.last = self.vouches(&self.members[i]);
            self.vouch_left.retain(|(id, _)| {
                self.members.iter().any(|m| m.id == *id) || self.shared.live.can(*id)
            });
            if self.vouch_left.len() == VOUCH_LEFT_KEPT {
                self.vouch_left.remove(0);
            }
            self.vouch_left.push((self.members[i].id, said));
        }
        self.owes_next(i);
        let m = self.members.remove(i);
        if !m.helper {
            // One that was killed let go of nothing: where no helper has that
            // from it, the next one looks.
            let desk = lock(&self.motions.desk);
            let p = desk.pressed.iter().find(|p| p.session == m.id);
            let presses = p.map_or(Vec::new(), |p| p.presses.iter().map(|p| p.0).collect());
            drop(desk);
            self.leaves_down(&m.name, presses);
        }
        // What it had been given it lets go of itself, or it is gone.
        self.forgets.retain(|f| f.to != m.id);
        self.shared.live.gone(m.id);
        if !m.helper {
            for p in &mut lock(&self.motions.desk).pressed {
                if p.name.eq_ignore_ascii_case(&m.name) {
                    p.waiting.clear();
                    p.keeps = false;
                }
            }
        }
        if !replaced {
            let mut presses = Vec::new();
            let mut desk = lock(&self.motions.desk);
            desk.pressed.retain(|p| {
                let its = p.name.eq_ignore_ascii_case(&m.name);
                if its {
                    presses.extend(p.presses.iter().map(|p| p.0));
                }
                !its
            });
            desk.dead.retain(|(n, _)| !n.eq_ignore_ascii_case(&m.name));
            drop(desk);
            if m.notes.load(Ordering::Acquire) {
                self.leaves_down(&m.name, presses);
            }
            self.overdue
                .retain(|o| !o.name.eq_ignore_ascii_case(&m.name));
        }
        if let Some(f) = &self.files {
            f.gone(m.id, &m.name);
        }
        self.early_files.retain(|e| e.session != m.id);
        if !replaced && let Some(s) = m.slot {
            self.shared.live.set(s, None);
        }
        self.motions.remove(m.id);
        {
            let mut desk = lock(&self.motions.desk);
            desk.unheard.retain(|u| u.helper != m.id);
            desk.users.retain(|&u| u != m.id);
            desk.asked.retain(|a| a.0 != m.id);
        }
        if !replaced {
            let held = self.seat_held.take_if(|h| m.slot == Some(h.slot));
            if self.target == Some(m.id) || held.is_some_and(|h| self.target == Some(h.helper)) {
                self.target = None;
                self.cursor_to(layout::Cursor::Server);
            }
        }
    }

    /// Client `id` says whether its connection has the turn to inject.
    fn turn_from(&mut self, id: u64, mine: bool) {
        let Some(m) = self.members.iter_mut().find(|m| m.id == id) else {
            return;
        };
        m.turn_due = None;
        if mine {
            self.turns += 1;
            m.claimed = Some(self.turns);
        } else if m.claims {
            self.turns += 1;
            m.released = Some(self.turns);
        }
        if m.claims != mine || mine {
            log!(
                "client {:?}: its {} {}",
                m.name,
                if m.helper {
                    "input helper"
                } else {
                    "user's Floe"
                },
                if mine {
                    "has the turn"
                } else {
                    "let go of the turn"
                }
            );
        }
        m.claims = mine;
        // The user's desktop is another: what was typed before is not for it.
        if !m.helper {
            self.motions.keeps(&m.name, m.keeps());
        }
        if let Some(s) = m.slot
            && self.seat(s)
        {
            self.settle();
        }
    }

    /// The input helper of client `name` that proved itself, while it is
    /// connected.
    fn proven_helper(&self, name: &str) -> Option<&Member> {
        let its = |m: &&Member| m.helper && m.proven && m.name.eq_ignore_ascii_case(name);
        self.members.iter().find(its)
    }

    /// Whether the input helper `h`, which proved itself, says now that
    /// what is typed may go to its client's user's Floe: it said so last
    /// ([`HelperNote::Own`]), and its keepalives still do
    /// ([`KEEPALIVE_OWN`]). One that is kept from running says nothing more,
    /// and its last word does not hold for long.
    fn vouches(&self, h: &Member) -> bool {
        if let Some(since) = h.vouch_due {
            let its = |(other, u): (&Member, &Member)| other.id == h.id && !u.drags_here();
            return since.elapsed() <= VOUCH_FIRST && self.seated_by_word().any(its);
        }
        if !h.vouch_own {
            return false;
        }
        let fresh = |at: Instant| at.elapsed() <= Self::vouch_for(h);
        let mut pulse = lock(&h.pulse);
        let holds = pulse.own_at.is_some_and(fresh);
        pulse.own_lapsed |= !holds;
        holds
    }

    /// Whether the input helper `h`, which hangs, has the input in `slot`
    /// still and was sent something since its last keepalive that vouches:
    /// the user's Floe gets none of what is left then, and all of it once the
    /// next one comes, at which the hub looks again ([`Hub::vouches_again`]).
    /// Not for longer than what is left may go there.
    fn vouch_behind(&self, h: &Member, slot: usize) -> bool {
        let seated = self.shared.live.read().get(slot).copied().flatten();
        if !h.hangs || seated.is_none_or(|p| p.id != h.id) {
            return false;
        }
        let last = {
            let desk = lock(&self.motions.desk);
            let its = desk.pressed.iter().find(|p| p.session == h.id);
            its.filter(|p| p.late_since().is_some())
                .and_then(|p| p.waiting.back().map(|w| w.at))
        };
        let mut pulse = lock(&h.pulse);
        let through = match h.vouched_now {
            true => pulse.covers_until(),
            false => pulse.own_at,
        };
        let behind = last.is_some_and(|last| through.is_none_or(|at| at < last));
        pulse.own_lapsed |= behind;
        behind
    }

    /// A keepalive of the input helper `id` vouches again: all it was sent
    /// before that came goes on. So does what came since, as it would have
    /// gone to the user's Floe with the input there by then
    /// ([`Pulse::covers_until`]): while the user types on there always is
    /// some, after the next keepalive too.
    fn vouches_again(&mut self, id: u64) {
        let now = |hub: &mut Self, now| {
            if let Some(h) = hub.members.iter_mut().find(|m| m.id == id) {
                h.vouched_now = now;
            }
        };
        now(self, true);
        self.seat_of(id);
        now(self, false);
    }

    /// [`Hub::vouched`], for what goes on to the user's Floe: all was vouched
    /// for as the input was given on from one that hangs
    /// ([`Hub::vouch_behind`]), and a key may have come since.
    fn vouched_till_now(&self, helper: u64) -> Option<Vouched> {
        let mut said = self.vouched(helper)?;
        let there = self.members.iter().find(|m| m.id == helper);
        if let Some(h) = there.filter(|h| h.handed && self.vouches(h)) {
            said.through = lock(&h.pulse).covers_until();
        }
        Some(said)
    }

    /// Has no key go to a user's Floe that its client's input helper, which
    /// proved itself, does not vouch for: one may have the input all the same,
    /// for a drag of files ([`Desk::mute`]).
    fn mutes(&mut self) {
        let of = |h: &Member| {
            let user = |u: &&Member| !u.helper && u.name.eq_ignore_ascii_case(&h.name);
            let u = self.members.iter().find(user)?;
            (!self.vouches(h) || u.says_not_own()).then_some(u.id)
        };
        let proven = self.members.iter().filter(|h| h.helper && h.proven);
        let mute: Vec<u64> = proven.filter_map(of).collect();
        if self.muted != mute {
            lock(&self.motions.desk).mute.clone_from(&mute);
            self.muted = mute;
        }
    }

    /// While a drag of files goes on at a user's Floe with a window of an
    /// administrator in front, as its client's input helper that proved itself
    /// says, Windows drops all that the user's Floe puts in, wherever the
    /// cursor is. The drag is that one's all the same: the helper is told of
    /// the buttons and where the cursor goes, and puts those in. That is the
    /// input coming there and leaving again, in the words of any time it does
    /// ([`HelperNote::Here`], [`HelperNote::HoldsButton`],
    /// [`HelperNote::Kept`]). Nothing the user's Floe says has it do that.
    fn helps_drag(&mut self) {
        let on_client = matches!(self.watch.get().cursor, layout::Cursor::Client(_));
        let of = |id: u64| self.members.iter().find(|m| m.id == id);
        let user = self.target.filter(|_| on_client).and_then(of);
        let user = user.filter(|u| !u.helper && u.drags_here() && u.can_take());
        let pair = user.and_then(|u| {
            let h = self.proven_helper(&u.name)?;
            let blocked = h.vouch_due.is_none() && !h.vouch_own;
            (h.helped && h.hears && h.can_take() && blocked).then_some((u.id, h.id))
        });
        if self.helps.as_ref().map(|h| h.pair) != pair {
            *lock(&self.motions.along) = pair;
            lock(&self.motions.desk).helped_drag = pair.map(|p| p.0);
            let next = pair.map(|pair| Helps {
                pair,
                down: Vec::new(),
                told: false,
            });
            if let Some(was) = std::mem::replace(&mut self.helps, next)
                && was.told
            {
                let (user, helper) = was.pair;
                if !self.members.iter().any(|m| m.id == helper) && !was.down.is_empty() {
                    // The next one lets go of what this one held down there,
                    // wherever the cursor is: nothing is to drop then.
                    log!(
                        "the input helper that held the button of a file drag is gone: called off"
                    );
                    self.call_drag_off(user);
                } else if self.target != Some(helper) {
                    self.send_to(helper, Msg::Helper(HelperNote::Kept));
                }
            }
        }
        let Some(mut helps) = self.helps.take() else {
            return;
        };
        let (user, helper) = helps.pair;
        let mut desk = lock(&self.motions.desk);
        let its = desk.pressed.iter().find(|p| p.session == user);
        let down = its.iter().flat_map(|p| &p.presses).filter(|p| p.1);
        let down: Vec<Press> = down
            .map(|p| p.0)
            .filter(|p| matches!(p, Press::Button(_)))
            .collect();
        if down != helps.down {
            let up = helps.down.iter().filter(|p| !down.contains(p)).copied();
            let up: Vec<Press> = up.collect();
            let (x, y) = *lock(&self.motions.at);
            let helper = self.members.iter().find(|m| m.id == helper);
            if let Some(h) = helper {
                if helps.told {
                    h.out.send(Msg::Helper(HelperNote::Kept));
                }
                h.out.send(Msg::Helper(HelperNote::Here));
                h.out.send(Msg::Enter { x, y });
                for p in &up {
                    h.out.send(p.note(false));
                }
                for p in &down {
                    h.out.send(p.note(true));
                }
                desk.told_up(h, &up);
            }
            helps.told = true;
            helps.down = down;
        }
        drop(desk);
        self.helps = Some(helps);
    }

    /// For how long a keepalive of `h` holds ([`VOUCH_IDLE`]). While the two
    /// take turns nothing tells that it hangs: once it had a second to answer
    /// the quick pings, its keepalives come as often as from one that does.
    fn vouch_for(h: &Member) -> Duration {
        let settled = |since: Instant| since.elapsed() >= VOUCH_SETTLE;
        if h.hangs || !h.helped && h.quick_since.is_some_and(settled) {
            QUIET
        } else {
            VOUCH_IDLE
        }
    }

    /// What session `helper` said of what is in front at its client, if it
    /// is an input helper that proved itself, there or gone.
    fn vouched(&self, helper: u64) -> Option<Vouched> {
        let there = self.members.iter().find(|m| m.id == helper);
        match there {
            Some(h) if h.proven => Some(Vouched {
                since: h.own_since.filter(|_| h.vouch_own),
                through: lock(&h.pulse).own_at.filter(|_| h.vouch_own),
                last: false,
            }),
            Some(_) => None,
            None => {
                let left = self.vouch_left.iter().rev();
                left.clone().find(|(id, _)| *id == helper).map(|(_, v)| *v)
            }
        }
    }

    /// The input helper `id` sent a proof that holds for `key`, or none that
    /// holds: where no helper's key is known for its client yet, this one is
    /// from now on.
    fn proof_from(&mut self, id: u64, key: Option<Fingerprint>) {
        let Some(i) = self.members.iter().position(|m| m.id == id && m.helper) else {
            return;
        };
        if self.members[i].proven {
            return;
        }
        let name = self.members[i].name.clone();
        let Some(pins) = &self.pins else {
            // Nothing is kept here: it is taken as before.
            return;
        };
        let taken = match (key, pins.expected(&name)) {
            (Some(key), Ok(None)) => match pins.remember(&name, key) {
                Ok(()) => {
                    log!(
                        "client {name:?}: its input helper's key is {key}; from now on only the helper that holds it is taken for that client"
                    );
                    true
                }
                Err(e) => {
                    log!("client {name:?}: cannot note its input helper's key: {e}");
                    return;
                }
            },
            (Some(key), Ok(Some(known))) => key == known,
            _ => false,
        };
        let m = &mut self.members[i];
        m.out.send(Msg::Helper(HelperNote::Proven(taken)));
        if !taken {
            log!(
                "client {name:?}: closing a connection that says it is its input helper: its proof does not hold for the key known"
            );
            let _ = m.socket.shutdown(std::net::Shutdown::Both);
            return;
        }
        m.proven = true;
        m.vouch_due = Some(Instant::now());
        // To note the key may have taken long.
        for a in &mut lock(&self.motions.desk).asked {
            if a.0 == id {
                a.2 = Instant::now();
            }
        }
        let slot = m.slot;
        self.lost_helpers.retain(|l| Some(l.slot) != slot);
        self.seat_of(id);
    }

    /// The input helper `id` says whether what is typed may go to its
    /// client's user's Floe; only one that proved itself is heard.
    fn own_from(&mut self, id: u64, own: bool) {
        #[cfg(test)]
        if !own {
            self.stops(StopsAt::Other);
        }
        self.own_told(id, own);
        if !own {
            let other = &mut lock(&self.motions.desk).other;
            if let Some(i) = other.iter().position(|o| o.0 == id) {
                other.remove(i);
            }
        }
    }

    fn own_told(&mut self, id: u64, own: bool) {
        let Some(m) = self.members.iter_mut().find(|m| m.id == id) else {
            return;
        };
        lock(&m.pulse).unheard -= 1;
        if !m.proven {
            return;
        }
        if m.vouch_own == own && m.vouch_due.is_none() {
            return;
        }
        m.vouch_due = None;
        m.vouch_own = own;
        m.own_since = own.then(Instant::now);
        if own {
            // As good as a keepalive that says so, the first of which comes
            // later.
            lock(&m.pulse).own_at = m.own_since;
        }
        let name = m.name.clone();
        let user = |u: &&Member| !u.helper && u.name.eq_ignore_ascii_case(&name);
        let keeps = own && self.members.iter().find(user).is_some_and(Member::keeps);
        self.motions.keeps(&name, keeps);
        if !own {
            // Before all else: what is typed goes there without the hub.
            self.mutes();
        }
        self.seat_of(id);
        #[cfg(test)]
        self.heard(own);
    }

    /// Notes that what is in front was acted on, unless it is the user's `own`
    /// window.
    #[cfg(test)]
    fn heard(&self, own: bool) {
        if let (false, Some(pins)) = (own, &self.pins) {
            lock(&HEARD).push((pins.0.clone(), Instant::now()));
        }
    }

    /// See [`STOPS`].
    #[cfg(test)]
    fn stops(&self, at: StopsAt) {
        let mine = |s: &mut Stops| {
            let pins = self.pins.as_ref()?;
            let i = s.iter().position(|s| s.0 == pins.0 && s.1 == at)?;
            Some(s.swap_remove(i))
        };
        let stop = mine(&mut lock(&STOPS));
        if let Some((_, _, there, goes_on)) = stop {
            let _ = there.send(());
            let _ = goes_on.recv();
        }
    }

    /// The input helper `id` goes on its own: with `forget` its key is not
    /// known any more, and the next helper of that client is taken.
    fn leaves_from(&mut self, id: u64, forget: bool) {
        let Some(m) = self.members.iter_mut().find(|m| m.id == id && m.proven) else {
            return;
        };
        m.leaves = true;
        if !forget {
            return;
        }
        match self.pins.as_ref().map(|p| p.forget(&m.name)) {
            Some(Ok(())) => log!(
                "client {:?}: its input helper is turned off; its key is forgotten",
                m.name
            ),
            Some(Err(e)) => log!(
                "client {:?}: cannot forget its input helper's key: {e}",
                m.name
            ),
            None => {}
        }
    }

    /// Keeps the connection of each input helper that proved itself while
    /// its client's user's Floe is connected ([`Member::stays`]).
    fn hold_proven(&mut self) {
        for h in self.members.iter().filter(|m| m.helper) {
            let user = |u: &Member| !u.helper && u.name.eq_ignore_ascii_case(&h.name);
            let stays = h.proven && self.members.iter().any(user);
            if h.stays.load(Ordering::Relaxed) != stays {
                h.stays.store(stays, Ordering::Release);
            }
        }
    }

    /// The user's Floe of a client has the input by the word of its input
    /// helper, and that word does not hold any more: the input goes back.
    fn vouch_over(&mut self) {
        if !self.members.iter().any(|m| m.proven) {
            return;
        }
        let over: Vec<usize> = self
            .seated_by_word()
            .filter(|(h, u)| !u.drags_here() && !self.vouches(h))
            .filter_map(|(_, u)| u.slot)
            .collect();
        for slot in over {
            self.seat(slot);
            self.settle();
        }
    }

    /// Until when the user's Floe `u` waits for the input helper of its
    /// client, when that one was lost as this one connected or before
    /// ([`LostHelper`]).
    fn waits_for_lost(&self, u: &Member) -> Option<Instant> {
        let of = |l: &&LostHelper| Some(l.slot) == u.slot;
        let lost = self.lost_helpers.iter().find(of).filter(|_| !u.helper)?;
        let with = lost.at <= u.joined + LOST_HELPER_WAIT;
        with.then(|| lost.at.max(u.joined) + LOST_HELPER_WAIT)
    }

    /// When [`Hub::lost_over`] has something to do.
    fn lost_until(&self) -> Option<Instant> {
        self.members
            .iter()
            .filter_map(|u| self.waits_for_lost(u))
            .min()
    }

    /// An input helper that was lost did not come back in time: its client's
    /// user's Floe has the input from now on.
    fn lost_over(&mut self) {
        let over = |u: &&Member| {
            let until = self.waits_for_lost(u);
            until.is_some_and(|until| until <= Instant::now())
        };
        let Some(slot) = self.members.iter().find(over).and_then(|u| u.slot) else {
            return;
        };
        self.lost_helpers.retain(|l| l.slot != slot);
        self.seat(slot);
        self.settle();
    }

    /// When [`Hub::turn_over`] has something to do.
    fn turn_until(&self) -> Option<Instant> {
        self.members.iter().filter_map(|m| m.turn_due).min()
    }

    /// An input helper that came did not say in time whether it has the turn:
    /// the input goes on without.
    fn turn_over(&mut self) {
        let over = |m: &Member| m.turn_due.is_some_and(|due| due <= Instant::now());
        #[cfg(test)]
        if self.members.iter().any(over) {
            self.stops(StopsAt::Turn);
        }
        let Some(m) = self.members.iter_mut().find(|m| over(m)) else {
            return;
        };
        m.turn_due = None;
        if let Some(slot) = m.slot {
            self.seat(slot);
            self.settle();
        }
    }

    /// When [`Hub::vouch_over`] has to look again, at the latest.
    fn vouch_until(&self) -> Option<Instant> {
        if !self.members.iter().any(|m| m.proven) {
            return None;
        }
        let until = |(h, u): (&Member, &Member)| {
            // It has the input for a drag, without the word already.
            if self.muted.contains(&u.id) && u.drags_here() {
                return None;
            }
            if let Some(since) = h.vouch_due {
                return Some(since + VOUCH_FIRST);
            }
            let at = lock(&h.pulse).own_at?;
            Some(at + Self::vouch_for(h))
        };
        self.seated_by_word().filter_map(until).min()
    }

    /// Each input helper that proved itself whose client's user's Floe has
    /// the input, with that one.
    fn seated_by_word(&self) -> impl Iterator<Item = (&Member, &Member)> {
        let seated = self.shared.live.read();
        let has = move |u: &Member| {
            let there = u.slot.and_then(|s| seated.get(s).copied().flatten());
            !u.helper && there.is_some_and(|p| p.id == u.id)
        };
        let proven = self.members.iter().filter(|h| h.helper && h.proven);
        proven.filter_map(move |h| {
            let its = |u: &&Member| u.slot == h.slot && has(u);
            self.members.iter().find(its).map(|u| (h, u))
        })
    }

    /// Whether the input helper `h`, with the input, is to keep it though it
    /// hangs or is gone: see [`SeatHeld`].
    fn keeps_seat(&self, h: &Member, slot: usize) -> bool {
        h.helper
            && h.helped
            && h.late.load(Ordering::Acquire)
            && (self.target == Some(h.id) || self.goes_soon(h.id))
            && self.user_cannot(h, slot)
    }

    /// Whether the input helper `h`, with the input, hangs or is gone with
    /// something yet to put in that its client's user's Floe may not have
    /// ([`Pressed::goes_to_user`]). That and what comes after it waits for it to
    /// get on, or for the next helper, so that the order stays.
    fn left_to_helper(&self, h: &Member) -> bool {
        let of = |m: &&Member| !m.helper && m.name.eq_ignore_ascii_case(&h.name);
        let Some(user) = self.members.iter().find(of) else {
            return false;
        };
        let late = |m: &Member| m.late.load(Ordering::Acquire);
        if !(h.helper && h.helped && late(h) && late(user))
            || self.target != Some(h.id)
            || user.dragging.is_some()
        {
            return false;
        }
        let (said, front) = self.says_of(h, user.id);
        let desk = lock(&self.motions.desk);
        let Some(p) = desk.pressed.iter().find(|p| p.session == h.id) else {
            return false;
        };
        let left = match h.hangs {
            // Also what nobody else can have: it puts that in as it gets on.
            true => p.word.is_some() && p.known < p.sent,
            // One that is gone had what the next one cannot go on with.
            false => p.late_since().is_some(),
        };
        left && !p.goes_to_user(front.as_ref(), said)
    }

    /// Whether the user's Floe of the client in `slot` could put in nothing
    /// now. Not with a drag of files, which is its own.
    fn user_cannot(&self, h: &Member, slot: usize) -> bool {
        let user = self
            .members
            .iter()
            .find(|m| m.slot == Some(slot) && !m.helper);
        user.is_some_and(|u| {
            // An older one does not say what is in front.
            let tells = u.late.load(Ordering::Acquire);
            let left = u.dragging.is_none() && (!u.claims || tells && !u.own);
            // Nor is the user's Floe's own word enough where the helper
            // proved itself.
            left || (h.proven && !self.vouches(h))
        })
    }

    /// A connection from `from` is at its handshake no more.
    fn came(&mut self, from: IpAddr) {
        if let Some(i) = self.coming.iter().position(|(ip, _)| *ip == from) {
            self.coming.remove(i);
        }
    }

    /// Until when the input waits as `h` has it: for a helper that is gone,
    /// also while a connection from its client that began in time is at its
    /// handshake, which is as likely the next helper as anything, and for
    /// [`NEXT_READY`] once that one joined. The service that starts the next
    /// helper tells nobody of it before.
    fn waits_until(&self, h: &SeatHeld) -> Option<Instant> {
        let until = h.until.filter(|_| !h.over)?;
        let Some(user) = self.members.iter().find(|m| Some(m.id) == h.gone) else {
            return Some(until);
        };
        let begun = |at: &Instant| *at <= until;
        let coming = self
            .coming
            .iter()
            .filter(|(ip, at)| *ip == user.ip && begun(at));
        let coming = coming.map(|(_, at)| *at + HANDSHAKE_TIMEOUT);
        let next = |m: &&Member| m.helper && m.slot == Some(h.slot) && m.id != h.helper;
        let joined = self.members.iter().filter(next).map(|m| m.joined);
        let joined = joined.filter(|at| *at <= until + HANDSHAKE_TIMEOUT);
        let joined = joined.map(|at| at + NEXT_READY);
        Some(coming.chain(joined).fold(until, Instant::max))
    }

    /// Member `i` is about to be forgotten: notes that its seat is held, if
    /// so.
    fn holds_gone_seat(&mut self, i: usize) {
        let m = &self.members[i];
        // Nobody else has the input for a while ([`Hub::waits_for_lost`]).
        let waits = m.proven
            && !m.leaves
            && self.leaves_some(m.id)
            && self
                .members
                .iter()
                .any(|u| !u.helper && u.slot == m.slot && u.joined.elapsed() <= LOST_HELPER_WAIT);
        // The user's Floe was asked what is in front there, and did not say in
        // time that it is the user's own.
        let asked = self.front.as_ref().filter(|f| f.helper == m.id);
        let untold = m.proven && !m.leaves && asked.is_some_and(|f| f.own_since.is_none());
        let left = waits || untold || self.left_to_helper(m);
        let Some(slot) = m.slot.filter(|&s| left || self.keeps_seat(m, s)) else {
            return;
        };
        let now = self.shared.live.read().get(slot).copied().flatten();
        if now.is_none_or(|p| p.id != m.id) {
            return;
        }
        let Some(user) = self.user_of(m.id) else {
            return;
        };
        log!(
            "client {:?}: its input helper is gone, and its user's Floe cannot take its place: \
             the input waits for the next one",
            m.name
        );
        self.motions.for_next(m.id);
        self.motions.waits_for_next(m.id, true);
        self.seat_held = Some(SeatHeld {
            slot,
            helper: m.id,
            gone: Some(user),
            until: Some(Instant::now() + LATE_MOST),
            over: false,
        });
    }

    /// Whether the input of the client in `slot` stays with session `now`,
    /// its input helper, rather than go to `want` (see [`SeatHeld`]).
    fn holds_seat(&mut self, slot: usize, now: u64, want: Option<u64>) -> bool {
        if self.seat_held.as_ref().is_some_and(|h| h.slot != slot) {
            return false;
        }
        let user = |m: &Member| Some(m.id) == want && !m.helper;
        if self.members.iter().any(user) {
            self.drops_hung(now, slot);
        }
        let hangs = self.keeps_held(now, slot);
        // What keeps it may be too old soon, or what comes after that may go.
        let until = Some(Instant::now() + FRONT_WAIT);
        let of = |id| self.members.iter().find(|m| m.id == id);
        let next = want.and_then(of).is_some_and(|m| m.helper && m.helped);
        match &self.seat_held {
            _ if want == Some(now) || next => {}
            Some(h) if h.helper == now && h.gone.is_some() => {
                let until = self.waits_until(h);
                return until.is_some_and(|until| Instant::now() < until);
            }
            Some(h) if h.helper == now && hangs => {
                if let Some(h) = &mut self.seat_held {
                    h.until = until;
                }
                return true;
            }
            Some(h) if h.helper == now => {}
            _ if hangs => {
                self.motions.waits_for_next(now, true);
                self.seat_held = Some(SeatHeld {
                    slot,
                    helper: now,
                    gone: None,
                    until,
                    over: false,
                });
                return true;
            }
            _ => {}
        }
        // What the next helper goes on with is as old as it is without the
        // time it was waited for.
        if let Some(h) = self.seat_held.take().filter(|_| !next) {
            self.motions.waits_for_next(h.helper, false);
        }
        false
    }

    /// The user's Floe could have the input of `helper`, which hangs, but for
    /// what was typed first and it may not have, or too many: once that is too
    /// old to go in anywhere, the rest goes there without it, if it may.
    fn drops_hung(&mut self, helper: u64, slot: usize) {
        let Some(m) = self.members.iter().find(|m| m.id == helper) else {
            return;
        };
        if !m.hangs || self.keeps_seat(m, slot) || !self.left_to_helper(m) {
            return;
        }
        let Some(user) = self.user_of(helper) else {
            return;
        };
        let (said, front) = self.says_of(m, user);
        let mut desk = lock(&self.motions.desk);
        let Some(p) = desk.pressed.iter_mut().find(|p| p.session == helper) else {
            return;
        };
        let mut rest = p.clone();
        let left = rest.drops_old(LATE_MOST);
        if !rest.goes_to_user(front.as_ref(), said) {
            return;
        }
        *p = rest;
        let name = p.name.clone();
        drop(desk);
        self.leaves_down(&name, left);
    }

    /// What the input helper `h` said, as long as it holds, and what the
    /// client's user's Floe `user` did, held to that.
    fn says_of(&self, h: &Member, user: u64) -> (Option<Vouched>, Option<Front>) {
        let said = self.vouched(h.id).map(|v| Vouched {
            last: self.vouches(h),
            ..v
        });
        let its = |f: &&Front| f.helper == h.id && f.user == user;
        let mut front = self.front.as_ref().filter(its).cloned();
        if let (Some(f), Some(v)) = (&mut front, &said) {
            v.holds(f);
        }
        (said, front)
    }

    /// [`Hub::keeps_seat`] for a helper that hangs.
    fn keeps_held(&self, helper: u64, slot: usize) -> bool {
        let m = self.members.iter().find(|m| m.id == helper && m.hangs);
        m.is_some_and(|m| self.keeps_seat(m, slot) || self.left_to_helper(m))
    }

    /// The input waited long enough for an input helper: it goes on without.
    /// Looks again whether it may from one that hangs.
    fn seat_held_over(&mut self) {
        let Some(h) = &self.seat_held else {
            return;
        };
        if h.gone.is_none() {
            let slot = h.slot;
            if h.until.is_some_and(|until| until <= Instant::now()) {
                self.seat(slot);
                self.settle();
            }
            return;
        }
        if self
            .waits_until(h)
            .is_none_or(|until| Instant::now() < until)
        {
            return;
        }
        let (slot, helper) = (h.slot, h.helper);
        if let Some(h) = &mut self.seat_held {
            h.over = true;
        }
        self.motions.spoils(helper);
        self.motions.waits_for_next(helper, false);
        self.seat(slot);
        self.home_if_gone(slot);
        self.settle();
    }

    /// Whether the input stays with `at`, which answers, for now and does not go
    /// to `to`, the other connection of that client: `at` has keys, buttons or
    /// wheel turns on the way, and what `to` is sent would go in before those.
    /// Not for a drag of files, nor longer than one that hangs has; and the
    /// user's Floe has nothing more once it may not.
    fn in_flight(&self, at: &Member, to: &Member, vouched: bool) -> bool {
        let may = match at.helper {
            true => at.proven && !to.drags_here(),
            false => at.keeps() && vouched && at.dragging.is_none(),
        };
        at.helper != to.helper
            && !at.hangs
            && may
            && at.notes.load(Ordering::Acquire)
            && at.passing.is_none_or(|since| since.elapsed() < HANG)
            && lock(&self.motions.desk)
                .pressed
                .iter()
                .any(|p| p.session == at.id && p.known < p.sent)
    }

    /// Puts the connection of the client in `slot` that has its input
    /// ([`turn_holder`]) in the placement. Another connection of it there
    /// hands the cursor over: what is held is let go of there, it is told
    /// so (`Msg::Turn`), and this one is entered where the cursor is.
    /// Returns whether the placement went from empty to taken or back.
    fn seat(&mut self, slot: usize) -> bool {
        self.agree(slot);
        self.quicken();
        let legs: Vec<&Member> = self
            .members
            .iter()
            .filter(|m| m.slot == Some(slot))
            .collect();
        let catches_up = legs.iter().any(|m| m.can_take() && m.catches_up.is_some());
        let states: Vec<Leg> = legs
            .iter()
            .map(|m| Leg {
                helper: m.helper,
                claims: m.can_take() && !(m.helper && catches_up),
                claimed: m.claimed,
                released: m.released,
            })
            .collect();
        let helped = legs.iter().filter(|m| m.helped).count() == 2;
        let dragging = legs
            .iter()
            .any(|m| m.dragging.as_ref().is_some_and(|d| !d.passed));
        let want = match helped {
            true => helped_holder(&states, dragging),
            false => turn_holder(&states),
        }
        .map(|i| legs[i]);
        // Where the client's input helper proved itself, its user's Floe has
        // the input only while the helper says it may: what the user's Floe
        // says itself, any program of the user can say. One that hangs keeps
        // the input then, and puts it in as it gets on. So does one that has
        // yet to say that it has the turn: the cursor leaves for no claim of
        // the other's.
        let proven = legs.iter().find(|m| m.helper && m.proven).copied();
        let vouched =
            proven.is_none_or(|h| !h.lapsed && self.vouches(h) && !self.vouch_behind(h, slot));
        // Nor does it go to the user's Floe and back before the helper that
        // just came said whether it has the turn. Once that was waited for it
        // does not go to the helper first either: the cursor may go along.
        let now = self.shared.live.read().get(slot).copied().flatten();
        let comes = proven.is_some_and(|h| h.turn_due.is_some_and(|due| Instant::now() < due));
        let want = match (want, proven) {
            // But for a drag of files, which only the user's Floe drops: it
            // has that one's moves and buttons ([`Hub::mutes`]).
            (Some(w), Some(_)) if w.drags_here() && w.can_take() => Some(w),
            (Some(w), Some(h)) if !w.helper && (!vouched || w.says_not_own()) => Some(h),
            (Some(w), Some(h)) if comes && !w.helper && now.is_none_or(|p| p.id != w.id) => Some(h),
            (Some(w), None) if self.waits_for_lost(w).is_some_and(|t| Instant::now() < t) => None,
            (want, _) => want,
        };
        let at = legs.iter().find(|m| now.is_some_and(|p| p.id == m.id));
        let passing = at.filter(|at| want.is_some_and(|w| self.in_flight(at, w, vouched)));
        let want = passing.copied().or(want);
        let passing = passing.map(|m| m.id);
        if let Some(h) = legs.iter().find(|m| m.helper)
            && let Some(u) = legs.iter().find(|m| !m.helper)
            && (helped || self.shared.live.paired(h.id, u.id))
        {
            self.shared.live.set_pair(layout::Pair {
                helper: h.id,
                user: u.id,
                helper_can: h.can_take() && !catches_up,
                user_can: u.can_take()
                    && vouched
                    && !comes
                    && !(proven.is_some() && u.says_not_own()),
                user_drags: u.can_take(),
                on: helped,
            });
        }
        let want = want.map(|m| m.id);
        for m in self.members.iter_mut().filter(|m| m.slot == Some(slot)) {
            m.passing = (passing == Some(m.id)).then(|| m.passing.unwrap_or_else(Instant::now));
        }
        let (mut by, mut waited) = (None, false);
        if let Some(p) = now {
            let held = self.seat_held.as_ref().filter(|h| h.helper == p.id);
            (by, waited) = (held.and_then(|h| h.gone), held.is_some());
            if self.holds_seat(slot, p.id, want) {
                return false;
            }
        }
        let want = self.members.iter().find(|m| Some(m.id) == want);
        match (now, want) {
            (Some(p), Some(m)) if p.id == m.id => false,
            (Some(p), Some(m)) => {
                log!(
                    "client {:?}: the input goes to its {}",
                    m.name,
                    if m.helper {
                        "input helper"
                    } else {
                        "user's Floe"
                    }
                );
                // A helper and the next one are no pair, but by the user's Floe
                // (see [`layout::Live::takes_along`]).
                let by = by.filter(|_| m.helper);
                let to_user = !m.helper;
                self.shared.live.hand_over_by(slot, p.id, by, m.present);
                for h in self.members.iter_mut().filter(|h| h.slot == Some(slot)) {
                    h.handed = to_user && h.id == p.id && h.proven && h.hangs && vouched;
                }
                if waited || self.leaves_some(p.id) || !self.for_helper.is_empty() {
                    self.shared.live.goes_now();
                }
                if to_user {
                    // The cursor may take a moment to get there, and what is
                    // left goes there with it: no older by then.
                    self.motions.waits_for_next(p.id, true);
                }
                false
            }
            (None, Some(m)) => {
                self.shared.live.set(slot, Some(m.present));
                true
            }
            (Some(_), None) => {
                if let Some(m) = self.members.iter().find(|m| m.slot == Some(slot)) {
                    log!(
                        "client {:?}: no connection of it has the turn; the cursor does not go there",
                        m.name
                    );
                }
                self.shared.live.set(slot, None);
                true
            }
            (None, None) => false,
        }
    }

    /// The members shown for their client: a user's Floe's connection,
    /// or the helper's while it has none.
    fn shown(&self) -> impl Iterator<Item = &Member> {
        self.members.iter().filter(|m| {
            !m.helper
                || !self
                    .members
                    .iter()
                    .any(|o| !o.helper && o.name.eq_ignore_ascii_case(&m.name))
        })
    }

    /// The cursor is at `c` now. While it is on a client, the files sent
    /// to the clients are paced so that they do not hold up its moves
    /// (see `FileShare::pace`), and what changes the clipboard here is no
    /// copy of the user's (see `ClipLink::away`).
    fn cursor_to(&self, c: layout::Cursor) {
        let away = matches!(c, layout::Cursor::Client(_));
        if let Some(f) = &self.files {
            f.pace(away);
        }
        if let Some(link) = &self.clip {
            link.away(away);
        }
        self.watch.update(|s| s.cursor = c);
    }

    /// Whether a client that takes input is connected. A placed client none
    /// of whose connections has the turn (its input helper alone, off its
    /// turn) takes none, but for a moment ([`SeatHeld`]).
    fn placed(&self) -> bool {
        let seated = self.shared.live.read();
        if let Some(h) = self
            .seat_held
            .as_ref()
            .filter(|h| h.gone.is_some() && !h.over)
            && (seated.get(h.slot).copied().flatten()).is_some_and(|p| p.id == h.helper)
        {
            return true;
        }
        self.members.iter().any(|m| {
            m.slot
                .and_then(|s| seated.get(s).copied().flatten())
                .is_some_and(|p| p.id == m.id)
        })
    }

    /// How long until the capture is to be started again, if it is, until
    /// a helper that is gone was asked for long enough, or until the input
    /// waited long enough for one ([`SeatHeld`]).
    fn retry_in(&self) -> Option<Duration> {
        let next = self.recovery.next;
        let retry = next.filter(|_| self.capture.is_none() && self.placed());
        let asked = self.front.as_ref().filter(|f| f.gone);
        let held = self.seat_held.as_ref().and_then(|h| self.waits_until(h));
        let until = [
            retry,
            asked.map(|f| f.asked + FRONT_WAIT),
            held,
            self.vouch_until(),
            self.lost_until(),
            self.turn_until(),
            self.awaits_word().filter(|_| !self.waiting.is_empty()),
            self.over_since.map(|at| at + HANG),
            self.kept_until(),
        ];
        let next = until.into_iter().flatten().min()?;
        Some(next.saturating_duration_since(Instant::now()))
    }

    /// Capture `run` is over. When that is the one running, it ended on its
    /// own: the cursor is brought home, and it is started again later.
    fn capture_ended(&mut self, run: u64, why: &ServerError) {
        if run != self.capture_run {
            return;
        }
        let Some(c) = self.capture.take() else {
            return;
        };
        c.stop();
        self.stop_source();
        self.goes_on();
        if matches!(self.watch.get().cursor, layout::Cursor::Client(_)) {
            // It did not let go of the input: the client does, on a Leave.
            self.remote.set_on(None);
            self.to_target(Msg::Leave);
            // Also when the connection it was on is gone.
            self.cursor_to(layout::Cursor::Server);
        }
        // A capture whose thread panicked did none of this. A client calls
        // off the drag it holds on the Leave.
        self.drag.set_away(false);
        self.drag.end_local();
        let sink = lock(&self.sink).clone();
        if let Some(sink) = sink {
            sink.stop();
        }
        self.recovery.failed(why, Instant::now());
        self.log_down();
        self.settle();
    }

    fn log_down(&self) {
        let Some(why) = &self.recovery.down else {
            return;
        };
        match self.recovery.next {
            Some(t) => log!(
                "{why}; starting it again in {:.0} s",
                t.saturating_duration_since(Instant::now()).as_secs_f32()
            ),
            None => log!("{why}; not started again until a client connects"),
        }
    }

    /// Runs the capture while a placed client is connected and shares the
    /// clipboard while any client is.
    fn settle(&mut self) {
        let placed = self.placed();
        if placed && self.capture.is_none() && self.recovery.due(Instant::now()) {
            self.capture_run += 1;
            let may_ask =
                std::mem::take(&mut self.recovery.may_ask) || self.recovery.down.is_none();
            let started = MotionOut::start(self.motions.clone(), self.status.clone())
                .map_err(ServerError::from)
                .and_then(|motion| {
                    (self.start_capture)(CaptureParams {
                        engine: engine::Engine::new(self.shared.clone())
                            .with_drag(self.drag.clone())
                            .with_remote_drag(self.remote.clone()),
                        motion,
                        events: self.tx.clone(),
                        sink: self.sink.clone(),
                        end: CaptureEnd {
                            run: self.capture_run,
                            events: self.tx.clone(),
                            why: None,
                        },
                        may_ask,
                        #[cfg(test)]
                        drag: self.drag.clone(),
                    })
                });
            match started {
                Ok(c) => {
                    self.capture = Some(c);
                    self.recovery.started(Instant::now());
                    self.start_source();
                }
                Err(e)
                    if self.recovery.down.is_some() || matches!(e, ServerError::CaptureHeld(_)) =>
                {
                    self.recovery.failed(&e, Instant::now());
                    self.log_down();
                }
                Err(e) => {
                    log!("{e}: closing the placed clients");
                    for m in self.members.iter().filter(|m| m.slot.is_some()) {
                        let _ = m.socket.shutdown(std::net::Shutdown::Both);
                    }
                }
            }
        } else if !placed && let Some(c) = self.capture.take() {
            c.stop();
            self.recovery.stopped();
            self.stop_source();
            log!("local mode");
        }
        if self.members.is_empty() {
            // The clipboard stays watched, for the next client to get it.
            if let Some(link) = &self.clip {
                link.stop_files();
            }
            if let Some(f) = self.files.take() {
                self.drag.set_starter(None);
                f.watch(None);
                f.close_all_aside();
            }
            self.early_files.clear();
            self.dragged = None;
            self.sunk = None;
            lock(&self.relays).clear();
        } else {
            if self.files.is_none()
                && let Some(root) = &self.files_root
            {
                let f = Arc::new(
                    filelink::FileShare::new(root.clone())
                        .numbered(self.clip_seq.clone())
                        .leaving(self.unfinished.clone()),
                );
                f.pace(matches!(self.watch.get().cursor, layout::Cursor::Client(_)));
                self.drag_files_through(&f);
                if let Some(link) = &self.clip {
                    link.use_files(f.clone());
                }
                self.files = Some(f);
            }
            if self.clip.is_none() {
                self.open_clip();
            }
        }
        if let Some(link) = &self.clip {
            // An input helper takes no clipboard.
            link.client_there(self.members.iter().any(|m| !m.helper));
        }
        if self.members.is_empty() {
            self.status.set_waiting();
        } else {
            let names: Vec<String> = self
                .shown()
                .map(|m| proto::plain(&m.name, SHOWN_NAME_MAX))
                .collect();
            match &self.recovery.down {
                Some(why) if placed => self.status.set_error(why),
                _ => self.status.set_connected(&names.join(", ")),
            }
            self.status.set_peer_apps(
                self.shown()
                    .map(|m| (m.name.clone(), m.app.clone()))
                    .collect(),
            );
        }
        let clients = self
            .shown()
            .map(|m| layout::Client {
                name: m.name.clone(),
                w: m.size.w,
                h: m.size.h,
                placed: m.slot.is_some(),
            })
            .collect();
        self.watch.update(|s| s.clients = clients);
        self.send_edges();
    }

    /// Tells each placed client which borders of its screen lead to another
    /// screen, when that changed: a drag of files there may go over. A
    /// client that is not placed is told nothing: the cursor never leaves it.
    /// So is its input helper, which keeps a button-up back at such a border.
    fn send_edges(&mut self) {
        let live = self.shared.live.read();
        // Without a sink here, a drag that went over to the server would
        // only lose its files: the client keeps it.
        let to_server = lock(&self.sink).as_ref().is_some_and(|s| s.drops());
        for m in &mut self.members {
            let Some(slot) = m.slot else {
                continue;
            };
            let exits = drag::drag_exits(&self.shared.plan, &live, slot, to_server);
            if m.edges.as_ref() != Some(&exits) {
                m.edges = Some(exits.clone());
                m.out.send(Msg::DragExits { exits });
            }
        }
    }

    /// Starts the drag source next to the clients' borders, with the
    /// capture.
    fn start_source(&mut self) {
        self.stop_source();
        let edges = self
            .shared
            .plan
            .roots()
            .into_iter()
            .map(|r| dnd::source::Edge {
                side: r.side,
                server_monitor: r.server_monitor,
            })
            .collect();
        let tx = self.tx.clone();
        self.drag.set_ender(Some(Box::new(move |id| {
            let _ = tx.send(id.map_or(Event::DragUnsent, Event::DragEnded));
        })));
        let tx = self.tx.clone();
        self.drag.set_returner(Box::new(move |id, paths| {
            let _ = tx.send(Event::DragBack(id, paths));
        }));
        let mut source = drag::open_source();
        match source.start(edges, self.drag.on_files()) {
            Ok(()) => self.source = Some(source),
            Err(e) => log!("file drag off: {e}"),
        }
    }

    fn stop_source(&mut self) {
        if let Some(mut s) = self.source.take() {
            s.stop();
        }
        self.drag.set_files(Vec::new());
    }

    /// Sends the files of crossing drags through `files`, and hears how
    /// each copy ends.
    fn drag_files_through(&self, files: &Arc<filelink::FileShare>) {
        let tx = self.tx.clone();
        let relays = self.relays.clone();
        files.watch(Some(Arc::new(move |session, f| {
            use clip::files::Finished;
            let relayed = |id: &u64| lock(&relays).contains_key(id);
            let (event, take) = match f {
                Finished::Sent { id } => (Event::DragSent(Some(session), *id, Ok(())), false),
                Finished::SendFailed { id, why } => {
                    (Event::DragSent(Some(session), *id, Err(why.clone())), false)
                }
                // The copy of a drag off a client: not for the clipboard.
                Finished::Received { id, paths } if relayed(id) => {
                    (Event::RelayIn(*id, Ok(paths.clone())), true)
                }
                Finished::ReceiveFailed { id, why } if relayed(id) => {
                    (Event::RelayIn(*id, Err(why.clone())), false)
                }
                // A drag's: not for the clipboard while it comes either.
                Finished::Receiving { id, .. } if relayed(id) => {
                    (Event::RelayComing(f.clone()), true)
                }
                _ => return false,
            };
            let _ = tx.send(event);
            take
        })));
        let weak = Arc::downgrade(files);
        let tx = self.tx.clone();
        self.drag.set_starter(Some(Box::new(move |paths| {
            // Which client the drag goes to is known once its DragFiles
            // reaches the hub (see `send_dragged`): the files go from there.
            if !weak.upgrade()?.any_attached() {
                clip::files::report(&clip::files::Notice::NotSent {
                    why: clip::files::Reason::NoChannel,
                });
                return None;
            }
            let id = clip::files::copy_id();
            let _ = tx.send(Event::DragCrossed(id, paths));
            Some(id)
        })));
    }

    /// Opens the local clipboard and shares it through the hub, from now
    /// on; with no client its changes go nowhere but are kept for the next
    /// one ([`cliplink::ClipLink::joined`]).
    fn open_clip(&mut self) {
        match (self.open_clipboard)()
            .map_err(|e| e.to_string())
            .and_then(|cb| cliplink::ClipLink::start(cb).map_err(|e| e.to_string()))
            .map(|link| link.numbered(self.clip_seq.clone()))
        {
            Ok(link) => {
                let tx = self.tx.clone();
                link.connect(move |m| tx.send(Event::ClipLocal(m)).is_ok());
                if let Some(f) = &self.files {
                    link.use_files(f.clone());
                }
                link.away(matches!(self.watch.get().cursor, layout::Cursor::Client(_)));
                self.clip = Some(Arc::new(link));
            }
            Err(e) => log!("clipboard not shared: {e}"),
        }
    }

    /// Client `id` just connected: what it offered on a connection before is
    /// its own still, for it to empty (`ClipClear`).
    fn clip_by_joined(&mut self, id: u64) {
        let Some((by, name)) = &mut self.clip_by else {
            return;
        };
        let is_it = |m: &Member| m.id == id && !m.helper && m.name.eq_ignore_ascii_case(name);
        if !self.members.iter().any(is_it) {
            return;
        }
        let old = std::mem::replace(by, id);
        if let Some((from, _)) = self.clip_local.as_mut().filter(|c| c.0 == old) {
            *from = id;
        }
        let origins = self.members.iter_mut().filter_map(|m| m.clip_last.as_mut());
        for from in origins
            .map(|c| &mut c.0)
            .chain(self.clip_origin.as_mut().map(|c| &mut c.0))
        {
            if *from == Some(old) {
                *from = Some(id);
            }
        }
    }

    /// Sends client `id`, which just connected, what the local clipboard
    /// holds, when it is what went to the clients last: pasting there
    /// right away pastes it. Its own clipboard is not taken: it sends only
    /// what is copied there from now on. Nothing is taken for what the
    /// clients hold from here on, before the next event: what is copied
    /// again after a client connected goes to it.
    fn clip_to_joined(&mut self, id: u64) {
        let Some(link) = &self.clip else {
            return self.kept_to_joined(id);
        };
        let held = link.joined();
        let link = Arc::downgrade(link);
        // Emptied since (`ClipClear`), or its event is still to come and
        // brings it to this client too: nothing to send.
        let Some((from, seq)) = self.clip_origin else {
            return;
        };
        let (formats, maybe) = match held {
            cliplink::Joined::Nothing => return,
            cliplink::Joined::Held(formats) => (formats, None),
            cliplink::Joined::Maybe(shown) => (shown.formats.clone(), Some(shown)),
        };
        let Some(m) = self.members.iter_mut().find(|m| m.id == id && !m.helper) else {
            return;
        };
        if self.files.as_ref().is_some_and(|f| f.was_sending(&m.name)) {
            log!(
                "clipboard not sent to client {:?} as it connected: the files it was sending are newer",
                m.name
            );
            return;
        }
        let out = self.clip_seq.fetch_add(1, Ordering::Relaxed);
        log!(
            "clipboard {out} to client {:?} as it connected: {}",
            m.name,
            cliplink::describe(&formats)
        );
        m.clip_last = Some((from, seq, out));
        m.clip.expect(out);
        // Its own of before is older than what was copied there since,
        // however long it took to come: not told by its age.
        let age = self.clip_at.filter(|_| from != Some(id));
        let age = age.map(|at| at.age_at(m.met));
        let to = vec![(m.clip.clone(), m.out.tx.clone())];
        match maybe {
            Some(shown) => self.clip_jobs.push(ClipJob::Joined {
                seq: out,
                to,
                link,
                shown,
                age,
            }),
            None => self.send_clip(out, to, formats, age, None),
        }
    }

    /// [`Hub::clip_to_joined`] with no clipboard here: what a client offered
    /// last, unless that is client `id`.
    fn kept_to_joined(&mut self, id: u64) {
        let (Some((seq, formats)), Some((by, _))) = (self.unfinished.kept(), &self.clip_by) else {
            return;
        };
        let by = *by;
        let is_it = |m: &&mut Member| m.id == id && m.id != by && !m.helper;
        let Some(m) = self.members.iter_mut().find(is_it) else {
            return;
        };
        let out = self.clip_seq.fetch_add(1, Ordering::Relaxed);
        log!(
            "clipboard {seq} of another client to client {:?} as it connected, as {out}: {}",
            m.name,
            cliplink::describe(&formats)
        );
        m.clip_last = Some((Some(by), seq, out));
        m.clip.expect(out);
        let age = self.clip_at.map(|at| at.age_at(m.met));
        let to = vec![(m.clip.clone(), m.out.tx.clone())];
        self.send_clip(out, to, formats, age, None);
    }

    /// Has the slots of the clients other than `but` expect offer `out`,
    /// which is `origin` (see [`Member::clip_last`]), and returns them.
    fn clip_to(&mut self, but: Option<u64>, out: u32, origin: (Option<u64>, u32)) -> Vec<ClipTo> {
        self.members
            .iter_mut()
            .filter(|m| Some(m.id) != but && !m.helper)
            .map(|m| {
                m.clip.expect(out);
                m.clip_last = Some((origin.0, origin.1, out));
                (m.clip.clone(), m.out.tx.clone())
            })
            .collect()
    }

    /// Sends offer `seq` to the clients `to`, whose slots expect it, with
    /// its `age` for one that connected, and puts it on the local clipboard
    /// as `here` says.
    /// A small one is encoded in place, so it goes ahead of the keys that
    /// come after it.
    fn send_clip(
        &self,
        seq: u32,
        mut to: Vec<ClipTo>,
        formats: Arc<Formats>,
        age: Option<Duration>,
        here: Option<Here>,
    ) {
        if clip::offer_len(&formats) <= proto::CLIP_PART_MAX {
            encode_clip(&to, seq, formats.clone(), age);
            to.clear();
        }
        if !to.is_empty() || here.is_some() {
            self.clip_jobs.push(ClipJob::Offer {
                seq,
                to,
                formats,
                age,
                here,
            });
        }
    }

    /// Puts a client's offer on the local clipboard and passes it on to the
    /// other clients, numbered anew (`clip_seq`). The copies of files
    /// passed on between the clients before it are called off. One older
    /// than files the client copied after it, which came first on its file
    /// channel, is dropped, and calls nothing off; so is one copied before
    /// the client connected ([`clip::age`]) when something newer is here.
    fn clip_from(&mut self, id: u64, seq: u32, mut formats: Formats) {
        let mut at = self.moment();
        if let Some(age) = clip::age::take(&mut formats, clip::age::OF_CLIENT)
            && let Some(m) = self.members.iter().find(|m| m.id == id)
        {
            at = m.met.before(age);
            // The client was offered that as it connected, and tells which
            // is the later the same way. Not its own of before: that is
            // older.
            let offered = m.clip_last.is_some_and(|(from, ..)| from != Some(id));
            let offered = self.clip_at.filter(|_| offered);
            let copied = self.clip.as_ref().and_then(|l| l.copied_at());
            let later = |c: Moment| !clip::age::clients_is_later(age, c.age_at(m.met));
            if offered.is_some_and(later) || copied.is_some_and(later) {
                log!(
                    "clipboard {seq} from client {:?}: what was copied here is newer; dropped",
                    m.name
                );
                return;
            }
        }
        if let Some(f) = &self.files
            && !f.clip_from(id, seq)
        {
            log!(
                "clipboard {seq} from client {:?}: files copied there after it came first; dropped",
                self.name_of(id),
            );
            return;
        }
        let formats = Arc::new(formats);
        let mut here = None;
        if let Some(link) = &self.clip {
            let Some(turn) = link.expect(&formats) else {
                log!(
                    "clipboard {seq} from client {:?}: something was copied here before it, on its way to every client; dropped",
                    self.name_of(id),
                );
                return;
            };
            here = Some(Here {
                link: Arc::downgrade(link),
                seq,
                turn,
            });
        }
        let others = self
            .members
            .iter()
            .filter(|m| m.id != id && !m.helper)
            .count();
        let mut out = 0;
        if others > 0 {
            out = self.clip_seq.fetch_add(1, Ordering::Relaxed);
            log!(
                "clipboard {seq} from client {:?} passed on to {others} other client(s) as {out}",
                self.name_of(id),
            );
        }
        let to = self.clip_to(Some(id), out, (Some(id), seq));
        if let Some(m) = self.members.iter().find(|m| m.id == id) {
            self.clip_by = Some((id, m.name.clone()));
        }
        self.clip_at = Some(at);
        // Newer than the copies passed on between the clients.
        if let Some(f) = &self.files {
            f.cancel_relays();
        }
        self.unfinished
            .keep(here.is_none().then(|| (seq, formats.clone())));
        if here.is_some() {
            self.clip_local = Some((id, seq));
            self.clip_origin = Some((Some(id), seq));
        } else {
            log!("ignoring ClipOffer: no clipboard");
        }
        self.send_clip(out, to, formats, None, here);
    }

    /// Client `id` emptied its clipboard, which held its offer `seq`:
    /// empties the local clipboard and those of the clients it was passed
    /// on to, where they still hold it.
    fn clip_clear_from(&mut self, id: u64, seq: u32) {
        log!("clipboard {seq} emptied on client {:?}", self.name_of(id));
        if self.clip_local == Some((id, seq)) {
            self.clip_local = None;
            if let Some(link) = &self.clip {
                let link = Arc::downgrade(link);
                self.clip_jobs.push(ClipJob::Clear(link, seq));
            }
        }
        self.clear_members(Some(id), seq);
    }

    /// Has the clients whose last offer was `seq` from `from` (a client's
    /// session, or `None` for the server's own) empty their clipboard if
    /// they still hold it; one yet to send drops it instead.
    fn clear_members(&mut self, from: Option<u64>, seq: u32) {
        if self.clip_origin == Some((from, seq)) {
            self.clip_origin = None;
        }
        if self.unfinished.kept().is_some_and(|k| k.0 == seq)
            && self.clip_by.as_ref().map(|by| by.0) == from
        {
            self.unfinished.keep(None);
        }
        for m in &mut self.members {
            let Some((f, s, sent)) = m.clip_last else {
                continue;
            };
            if (f, s) != (from, seq) {
                continue;
            }
            m.clip_last = None;
            if !m.clip.take_if(sent) {
                m.out.send(Msg::ClipClear { seq: sent });
            }
        }
    }
}

/// What the hub knows of one connection of a client, to tell which of
/// its connections gets its input ([`turn_holder`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Leg {
    /// The input helper's connection.
    helper: bool,
    /// It says it has the turn (`Msg::Turn`).
    claims: bool,
    /// When it last said so, counted up: later is greater.
    claimed: Option<u64>,
    /// When it last let go, counted the same way.
    released: Option<u64>,
}

/// Which of the connections `legs` of one client (its user's Floe's and
/// its input helper's) gets the client's input. The one that says it
/// has the turn; when both do, the one that said so last. When neither
/// does, the one that let go longest ago, or never: the side that just
/// let go is the one leaving, and the input goes on at the other at once
/// rather than to nobody until the other's own look catches up; of two
/// alike, the user's Floe. A connection alone gets it only while it says
/// it has the turn: a helper alone whose turn it is not cannot inject on
/// the user's desktop, and the cursor does not go there.
fn turn_holder(legs: &[Leg]) -> Option<usize> {
    let claiming = legs.iter().any(|l| l.claims);
    if !claiming && legs.len() < 2 {
        return None;
    }
    if claiming {
        return legs
            .iter()
            .enumerate()
            .filter(|(_, l)| l.claims)
            .max_by_key(|(_, l)| (l.claimed, !l.helper))
            .map(|(i, _)| i);
    }
    legs.iter()
        .enumerate()
        .min_by_key(|(_, l)| (l.released.unwrap_or(0), l.helper))
        .map(|(i, _)| i)
}

/// [`turn_holder`] for a client whose input helper takes its input: the
/// helper once it says it can inject, whatever window is in front, and the
/// user's Floe while a drag of files goes on there (`dragging`) and it can
/// inject. Until the helper says so, whichever has it by turns.
fn helped_holder(legs: &[Leg], dragging: bool) -> Option<usize> {
    let can = |helper: bool| legs.iter().position(|l| l.helper == helper && l.claims);
    can(false)
        .filter(|_| dragging)
        .or_else(|| can(true))
        .or_else(|| turn_holder(legs))
}

/// `presses` of client `name` may be down there, which the input helper `told`
/// just heard, if one did (see [`LeftDown`]).
fn leaves_down(
    left: &mut Vec<LeftDown>,
    name: &str,
    presses: Vec<Press>,
    told: Option<(u64, Instant)>,
) {
    for press in presses {
        left.retain(|l| l.press != press || !l.name.eq_ignore_ascii_case(name));
        left.push(LeftDown {
            name: name.to_owned(),
            press,
            told,
        });
    }
}

/// [`leaves_down`] of each of `told`, which an input helper was told to let go
/// of.
fn lets_go(left: &mut Vec<LeftDown>, name: &str, told: Vec<(u64, Press)>) {
    for (id, press) in told {
        leaves_down(left, name, vec![press], Some((id, Instant::now())));
    }
}

/// The top-level names a drag relayed through here goes on with: its copy
/// lands here first, named as this system takes it, and goes on under
/// those names (see `clip::files::list::local_top_names` and `names_of`).
/// As they are when they do not check out: the copy is refused then.
fn relayed_names(names: Vec<String>) -> Vec<String> {
    match clip::files::list::local_top_names(&names) {
        Ok(here) => {
            let paths: Vec<PathBuf> = here.iter().map(PathBuf::from).collect();
            clip::files::list::names_of(&paths)
        }
        Err(_) => names,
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
        Msg::ButtonAt { .. } => "ButtonAt",
        Msg::Wheel { .. } => "Wheel",
        Msg::ClipOffer { .. } => "ClipOffer",
        Msg::ClipRequest { .. } => "ClipRequest",
        Msg::FileOffer { .. } => "FileOffer",
        Msg::FileOfferMore { .. } => "FileOfferMore",
        Msg::FileMetas { .. } => "FileMetas",
        Msg::FileChunk { .. } => "FileChunk",
        Msg::FileDone { .. } => "FileDone",
        Msg::Ping { .. } => "Ping",
        Msg::ClipPart { .. } => "ClipPart",
        Msg::ClipAck { .. } => "ClipAck",
        Msg::Pong { .. } => "Pong",
        Msg::Bye => "Bye",
        Msg::DragFiles { .. } => "DragFiles",
        Msg::DragCancel { .. } => "DragCancel",
        Msg::DragExits { .. } => "DragExits",
        Msg::DragOver { .. } => "DragOver",
        Msg::DragSend { .. } => "DragSend",
        Msg::ClipClear { .. } => "ClipClear",
        Msg::FileClipChange { .. } => "FileClipChange",
        Msg::DragLanded { .. } => "DragLanded",
        Msg::Turn { .. } => "Turn",
        Msg::Helper(_) => "Helper",
        Msg::Late { .. } => "Late",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Engine, Out};
    use crate::layout::{Cursor, Watch};
    use proto::{BUTTON_LEFT, InputReader, MotionReceiver};
    use std::sync::atomic::AtomicU32;

    #[test]
    fn a_relayed_drag_names_what_its_copy_goes_on_with() {
        use clip::files::list::{Rules, from_wire, names_of};
        let long = format!("{}.txt", "\u{d55c}".repeat(100));
        let names = vec![long, "a".to_owned(), "b".to_owned()];
        // The copy as it lands here, and as it goes on from here.
        let offer: Vec<(String, u64)> = names.iter().map(|n| (n.clone(), 1)).collect();
        let (landed, _) = from_wire(&offer, Rules::HERE).unwrap();
        let paths: Vec<PathBuf> = landed.iter().map(|e| PathBuf::from(&e.name)).collect();
        let sent = names_of(&paths);
        assert_eq!(relayed_names(names.clone()), sent);
        // Linux takes 255 bytes a part: 100 Hangul syllables are cut short.
        if cfg!(target_os = "linux") {
            assert_ne!(sent, names);
        }
        let bad = vec!["..".to_owned()];
        assert_eq!(relayed_names(bad.clone()), bad);
    }

    const SECRET: &str = "0123456789abcdef0123456789abcdef";
    const MON: edge::Rect = edge::Rect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };

    struct FakeCapture {
        stop: Arc<AtomicBool>,
        stopped: Arc<AtomicU32>,
        thread: thread::JoinHandle<()>,
    }

    impl Capture for FakeCapture {
        fn ask_to_stop(&self) {
            self.stop.store(true, Ordering::Release);
        }

        fn stopped(&self) -> bool {
            self.thread.is_finished()
        }

        fn stop(self: Box<Self>) {
            self.stop.store(true, Ordering::Release);
            let _ = self.thread.join();
            self.stopped.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// What `win.rs` does with the engine's outputs.
    fn deliver(out: &mut Vec<Out>, motion: &mut MotionOut, events: &mpsc::Sender<Event>) {
        for o in out.drain(..) {
            match o {
                Out::Send(m) => motion.put(m, events),
                Out::Motion(x, y, frac) => motion.send(x, y, frac),
                Out::Target(id) => {
                    motion.select(id);
                    let _ = events.send(Event::Target(id));
                }
                Out::Entered { client, .. } => motion.put(
                    Msg::Enter {
                        x: client.0,
                        y: client.1,
                    },
                    events,
                ),
                Out::Left { .. } => motion.put(Msg::Leave, events),
                Out::SinkStart { .. } | Out::SinkUp(_) => {}
            }
        }
    }

    /// Input for the engine on a 1920x1080 server screen.
    enum Input {
        /// The local cursor at (x, y).
        Local(i32, i32),
        Raw(i32, i32),
        Key(u32, u32, bool),
        /// The hotkey to the next screen.
        Hotkey,
        /// The drag source reports these files dragged over an edge.
        Drag(Vec<std::path::PathBuf>),
        Button(u8, bool),
        Wheel(i32, i32),
        /// The input went to the server's secure desktop.
        Away,
        /// Files dragged over from a client to the server go here.
        Sink(Arc<dyn sink::ServerSink>),
        /// Straight to the hub, as the sink would send it.
        Hub(Event),
    }

    fn apply(e: &mut Engine, input: Input, out: &mut Vec<Out>) {
        match input {
            Input::Local(x, y) => {
                let hits = layout::probe(&e.roots(), (x, y), MON, &[MON], || Some(MON));
                e.on_local_move(&hits, out);
            }
            Input::Raw(dx, dy) => e.on_raw_motion(dx, dy, out),
            Input::Key(vk, scan, down) => {
                e.on_key(vk, scan, false, down, out);
            }
            Input::Hotkey => {
                e.next_screen(out);
            }
            Input::Away => {
                e.let_go_unseen(out);
            }
            Input::Button(button, down) => {
                e.on_button(button, down, out);
            }
            Input::Wheel(dx, dy) => {
                e.on_wheel(dx, dy, out);
            }
            Input::Drag(_) | Input::Sink(_) | Input::Hub(_) => {}
        }
    }

    type Factory = Box<dyn Fn(CaptureParams) -> Result<Box<dyn Capture>, ServerError> + Send>;

    /// A capture that runs `body` on a thread of its own until stopped.
    fn fake(
        stopped: Arc<AtomicU32>,
        body: impl Fn(CaptureParams, Arc<AtomicBool>) + Send + Sync + 'static,
    ) -> Factory {
        let body = Arc::new(body);
        Box::new(move |p: CaptureParams| {
            let stop = Arc::new(AtomicBool::new(false));
            let (flag, body) = (stop.clone(), body.clone());
            let thread = thread::spawn(move || body(p, flag));
            Ok(Box::new(FakeCapture {
                stop,
                stopped: stopped.clone(),
                thread,
            }) as Box<dyn Capture>)
        })
    }

    /// Enters the client on the right of the server at server row 76, then
    /// moves the cursor by (1, 2) every 10 ms until stopped.
    fn fake_capture(stopped: Arc<AtomicU32>) -> Factory {
        fake(stopped, |p, stop| {
            let (mut e, mut motion, mut out) = (p.engine, p.motion, Vec::new());
            apply(&mut e, Input::Local(1919, 76), &mut out);
            deliver(&mut out, &mut motion, &p.events);
            while !stop.load(Ordering::Acquire) {
                e.on_raw_motion(1, 2, &mut out);
                deliver(&mut out, &mut motion, &p.events);
                thread::sleep(Duration::from_millis(10));
            }
        })
    }

    /// Applies what the test sends on `script` until stopped, then lets go of
    /// the input as every capture does.
    fn scripted(stopped: Arc<AtomicU32>, script: mpsc::Receiver<Input>) -> Factory {
        let script = Mutex::new(script);
        fake(stopped, move |p, stop| {
            let (drag, sink) = (p.drag.clone(), p.sink.clone());
            let (mut e, mut motion, mut out) = (p.engine, p.motion, Vec::new());
            let mut at = None;
            while !stop.load(Ordering::Acquire) {
                if e.files_told(&mut out)
                    && let Some((x, y)) = at
                {
                    apply(&mut e, Input::Local(x, y), &mut out);
                }
                deliver(&mut out, &mut motion, &p.events);
                let input = lock(&script).recv_timeout(Duration::from_millis(10));
                if let Ok(Input::Local(x, y)) = &input {
                    at = Some((*x, *y));
                }
                match input {
                    Ok(Input::Drag(paths)) => drag.set_files(paths),
                    Ok(Input::Sink(f)) => *lock(&sink) = Some(f),
                    Ok(Input::Hub(ev)) => {
                        let _ = p.events.send(ev);
                    }
                    Ok(i) => apply(&mut e, i, &mut out),
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                deliver(&mut out, &mut motion, &p.events);
            }
            e.release(&mut out);
            deliver(&mut out, &mut motion, &p.events);
        })
    }

    fn config(clients: Vec<Placement>) -> ServerConfig {
        ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            secret: SECRET.into(),
            identity: Arc::new(Identity::generate().unwrap()),
            clients,
            helpers: None,
        }
    }

    fn single() -> ServerConfig {
        config(vec![Placement::unnamed(Side::Right)])
    }

    fn no_clipboard() -> Result<Box<dyn Clipboard + Send>, ClipError> {
        Err(ClipError::Closed)
    }

    /// Lets this test process open as many files as the system allows:
    /// the tests run side by side, each with servers and connections of
    /// its own, and on a machine with many cores 1024 at once (a common
    /// soft limit) ran out ("Too many open files"), as did the 256 of macOS.
    pub(super) fn more_files() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::ffi::{c_int, c_ulong};
            const RLIMIT_NOFILE: c_int = if cfg!(target_os = "macos") { 8 } else { 7 };
            // macOS says that there is no limit, but refuses one above its
            // own for a process.
            const MOST: c_ulong = if cfg!(target_os = "macos") {
                4096
            } else {
                c_ulong::MAX
            };
            #[repr(C)]
            struct Rlimit {
                cur: c_ulong,
                max: c_ulong,
            }
            unsafe extern "C" {
                fn getrlimit(resource: c_int, rlim: *mut Rlimit) -> c_int;
                fn setrlimit(resource: c_int, rlim: *const Rlimit) -> c_int;
            }
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                let mut r = Rlimit { cur: 0, max: 0 };
                // SAFETY: plain calls with a valid pointer to a struct of
                // the kernel's layout.
                unsafe {
                    if getrlimit(RLIMIT_NOFILE, &mut r) == 0 && r.cur < r.max.min(MOST) {
                        r.cur = r.max.min(MOST);
                        setrlimit(RLIMIT_NOFILE, &r);
                    }
                }
            });
        }
    }

    /// A loopback TCP listener and a UDP socket on the same port, as the
    /// server has them. The port the system picks for TCP may be taken for
    /// UDP (by another test process); then another one is tried.
    fn loopback_ports() -> (TcpListener, UdpSocket) {
        ports_on("127.0.0.1:0")
    }

    /// [`loopback_ports`] on `at`.
    fn ports_on(at: &str) -> (TcpListener, UdpSocket) {
        more_files();
        for i in 0..100 {
            // Windows gives out TCP ports in order and refuses one in a
            // range it keeps for itself (Hyper-V, WinNAT) with an access
            // error. Such a range of UDP can be longer than the tries, so
            // every other try starts from a port UDP is given.
            let both = if i % 2 == 0 {
                let listener = TcpListener::bind(at).unwrap();
                UdpSocket::bind(listener.local_addr().unwrap()).map(|udp| (listener, udp))
            } else {
                let udp = UdpSocket::bind(at).unwrap();
                TcpListener::bind(udp.local_addr().unwrap()).map(|listener| (listener, udp))
            };
            match both {
                Ok(both) => return both,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                    ) => {}
                Err(e) => panic!("binding the port of the other: {e}"),
            }
        }
        panic!("no loopback port free for both tcp and udp");
    }

    /// A server [`start_in`] runs: it quits as dropped, and its ports and
    /// threads go with it, not with the test process.
    struct Running {
        watch: Arc<Watch>,
        status: Arc<Status>,
        thread: Option<thread::JoinHandle<Result<(), ServerError>>>,
    }

    impl std::ops::Deref for Running {
        type Target = Watch;

        fn deref(&self) -> &Watch {
            &self.watch
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.status.request_quit();
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// Serves `cfg` on a loopback port, with file copy off; returns the
    /// address and the server, which quits as dropped.
    fn start<C>(cfg: ServerConfig, capture: Factory, clipboard: C) -> (SocketAddr, Running)
    where
        C: Fn() -> Result<Box<dyn Clipboard + Send>, ClipError> + Send + 'static,
    {
        start_in(None, cfg, capture, clipboard)
    }

    /// [`start`], receiving files into `files_root` (file copy off if
    /// `None`).
    fn start_in<C>(
        files_root: Option<std::path::PathBuf>,
        cfg: ServerConfig,
        capture: Factory,
        clipboard: C,
    ) -> (SocketAddr, Running)
    where
        C: Fn() -> Result<Box<dyn Clipboard + Send>, ClipError> + Send + 'static,
    {
        start_on(loopback_ports(), files_root, cfg, capture, clipboard)
    }

    thread_local! {
        /// The milliseconds the computer of the server a test starts slept,
        /// for the clock copies are told as old by ([`Hub::moment`]).
        pub(super) static SLEPT: std::cell::RefCell<Arc<AtomicU64>> = std::cell::RefCell::default();
    }

    /// [`start_in`], on `ports`.
    fn start_on<C>(
        (listener, udp): (TcpListener, UdpSocket),
        files_root: Option<std::path::PathBuf>,
        cfg: ServerConfig,
        capture: Factory,
        clipboard: C,
    ) -> (SocketAddr, Running)
    where
        C: Fn() -> Result<Box<dyn Clipboard + Send>, ClipError> + Send + 'static,
    {
        let addr = listener.local_addr().unwrap();
        let watch = Arc::new(Watch::default());
        let status = Arc::new(Status::new());
        let (w, st) = (watch.clone(), status.clone());
        let slept = SLEPT.with_borrow(Clone::clone);
        let thread = thread::spawn(move || {
            filelink::TEST_ROOT.set(files_root);
            SLEPT.set(slept);
            serve(listener, udp, &cfg, w, st, capture, clipboard)
        });
        let server = Running {
            watch,
            status,
            thread: Some(thread),
        };
        (addr, server)
    }

    /// Connects as `name` with a `w`x`h` screen and reads Welcome.
    fn hello(addr: SocketAddr, name: &str, w: u32, h: u32) -> Conn {
        hello_session(addr, name, w, h).0
    }

    /// [`hello`], with the session id Welcome gave.
    fn hello_session(addr: SocketAddr, name: &str, w: u32, h: u32) -> (Conn, u64) {
        hello_as(addr, name, w, h, false)
    }

    /// [`hello_session`], as the client's input helper with `helper`.
    fn hello_as(addr: SocketAddr, name: &str, w: u32, h: u32, helper: bool) -> (Conn, u64) {
        hello_on(TcpStream::connect(addr).unwrap(), name, w, h, helper)
    }

    fn hello_on(stream: TcpStream, name: &str, w: u32, h: u32, helper: bool) -> (Conn, u64) {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut client = Conn::client(stream, SECRET, None).unwrap();
        client
            .send(&Msg::Hello {
                version: PROTOCOL_VERSION,
                screen_w: w,
                screen_h: h,
                name: name.into(),
                scale_pct: 100,
                monitors: Vec::new(),
                app: String::new(),
                helper,
            })
            .unwrap();
        match client.recv().unwrap() {
            Msg::Welcome { session_id, .. } => (client, session_id),
            other => panic!("expected Welcome, got {other:?}"),
        }
    }

    /// The next message other than a ping or `DragExits`, within 5 seconds.
    fn next(c: &mut Conn) -> Msg {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match c.recv().unwrap() {
                Msg::Ping { .. } | Msg::DragExits { .. } => {}
                m => return m,
            }
        }
        panic!("only pings for 5 seconds");
    }

    /// Connects, says Hello and reads Welcome and the fake capture's Enter.
    fn connect(addr: SocketAddr) -> Conn {
        let mut client = hello(addr, "", 100, 100);
        assert_eq!(next(&mut client), Msg::Enter { x: 0, y: 7 });
        client
    }

    fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
        for _ in 0..500 {
            if f() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}");
    }

    /// Makes the server send this client's motion to a socket of its own.
    fn punch(client: &Conn, server: SocketAddr) -> MotionReceiver {
        client.motion_receiver(punch_with(client, server, 0))
    }

    /// [`punch`] with keepalives whose `x` is `x`, returning the socket.
    /// Those of a client that takes `Msg::Helper` go on for a while: the
    /// server passes over any that come before it has the session.
    fn punch_with(client: &Conn, server: SocketAddr, x: i32) -> UdpSocket {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut sender = client.motion_sender(sock.try_clone().unwrap(), server);
        for _ in 0..3 {
            sender.send(x, 0).unwrap();
        }
        if x & KEEPALIVE_HELPER != 0 {
            thread::spawn(move || {
                for _ in 0..100 {
                    thread::sleep(Duration::from_millis(50));
                    let _ = sender.send(x, 0);
                }
            });
        }
        sock
    }

    #[test]
    fn a_client_gets_buttons_with_their_place_only_when_it_asks() {
        for (x, at) in [
            (0, false),
            (KEEPALIVE_FRACTIONS, false),
            (KEEPALIVE_FRACTIONS | KEEPALIVE_STROKES, true),
        ] {
            let (script, input) = mpsc::channel();
            let input = Mutex::new(input);
            let cap: Factory = fake(Arc::default(), move |p, stop| {
                let (mut e, mut motion, mut out) = (p.engine, p.motion, Vec::new());
                let input = lock(&input);
                while !stop.load(Ordering::Acquire) {
                    if let Ok(i) = input.recv_timeout(Duration::from_millis(10)) {
                        apply(&mut e, i, &mut out);
                        deliver(&mut out, &mut motion, &p.events);
                    }
                }
            });
            let (addr, _server) = start(single(), cap, no_clipboard);
            let mut client = hello(addr, "", 100, 100);
            script.send(Input::Local(1919, 76)).unwrap();
            assert_eq!(next(&mut client), Msg::Enter { x: 0, y: 7 });
            let sock = punch_with(&client, addr, x);
            // Its keepalives are in once a motion comes to where they
            // came from, with what they ask for.
            script.send(Input::Raw(5, 0)).unwrap();
            let mut rx = client.motion_receiver(sock);
            wait_for("a motion", || {
                script.send(Input::Raw(0, 1)).unwrap();
                rx.socket()
                    .set_read_timeout(Some(Duration::from_millis(50)))
                    .unwrap();
                rx.recv().is_ok()
            });
            script.send(Input::Raw(200, 200)).unwrap();
            script.send(Input::Raw(-9, -4)).unwrap();
            script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
            match next(&mut client) {
                Msg::ButtonAt {
                    button,
                    down,
                    at: p,
                    ..
                } if at => {
                    assert_eq!((button, down, p.x, p.y), (BUTTON_LEFT, true, 90, 95));
                }
                Msg::Button { button, down } if !at => {
                    assert_eq!((button, down), (BUTTON_LEFT, true));
                }
                m => panic!("keepalives with {x}: {m:?}"),
            }
        }
    }

    /// A connection to `to` that a test can hold up; whether it does.
    fn held_link(to: SocketAddr) -> (SocketAddr, Arc<AtomicBool>) {
        use std::io::{Read, Write};
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let held = Arc::new(AtomicBool::new(false));
        let hold = held.clone();
        thread::spawn(move || {
            let (a, _) = l.accept().unwrap();
            let b = TcpStream::connect(to).unwrap();
            for s in [&a, &b] {
                s.set_nodelay(true).unwrap();
            }
            let pass = |mut from: TcpStream, mut into: TcpStream, hold: Arc<AtomicBool>| {
                thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    while let Ok(n @ 1..) = from.read(&mut buf) {
                        while hold.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(1));
                        }
                        if into.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                    let _ = into.shutdown(std::net::Shutdown::Both);
                })
            };
            pass(
                a.try_clone().unwrap(),
                b.try_clone().unwrap(),
                Arc::default(),
            );
            pass(b, a, hold);
        });
        (at, held)
    }

    #[test]
    fn keys_and_buttons_reach_a_client_while_its_control_channel_is_held_up() {
        let (script, input) = mpsc::channel();
        let input = Mutex::new(input);
        let cap: Factory = fake(Arc::default(), move |p, stop| {
            let (mut e, mut motion, mut out) = (p.engine, p.motion, Vec::new());
            let input = lock(&input);
            while !stop.load(Ordering::Acquire) {
                if let Ok(i) = input.recv_timeout(Duration::from_millis(10)) {
                    apply(&mut e, i, &mut out);
                    deliver(&mut out, &mut motion, &p.events);
                }
            }
        });
        let (addr, _server) = start(single(), cap, no_clipboard);
        let (link, held) = held_link(addr);
        let client = hello(link, "", 100, 100);
        let _sock = punch_with(&client, addr, KEEPALIVE_FRACTIONS | KEEPALIVE_STROKES);
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut reader, _writer) = client.split_with_input(socket, addr).unwrap();
        reader.set_read_timeout(Some(Duration::from_secs(5)), Duration::ZERO);
        let acks = reader.acks();
        let next = |reader: &mut InputReader| loop {
            match reader.recv().unwrap() {
                Msg::Ping { .. } | Msg::DragExits { .. } => {}
                m => return m,
            }
        };
        script.send(Input::Local(1919, 76)).unwrap();
        assert_eq!(next(&mut reader), Msg::Enter { x: 0, y: 7 });
        let key = |i: u32| Msg::Key {
            code: 30,
            down: i.is_multiple_of(2),
        };
        let press = |i: u32| {
            script
                .send(Input::Key(0x41, 0x1E, i.is_multiple_of(2)))
                .unwrap();
        };
        // The server answers once it heard that the client takes the
        // datagrams. Not before the Enter: until the session is taken up, it
        // drops what says so, and a client says it again.
        acks.ask(1);
        acks.send().unwrap();
        assert_eq!(next(&mut reader), Msg::Pong { t_us: 1 });
        acks.ask(0);
        // That comes in a datagram and over TCP.
        let mut next = || loop {
            match next(&mut reader) {
                Msg::Pong { .. } => {}
                m => return m,
            }
        };
        for round in 0..3 {
            held.store(true, Ordering::Release);
            for i in 0..20 {
                press(i);
                assert_eq!(next(), key(i), "round {round}");
            }
            script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
            script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
            for want in [true, false] {
                let m = next();
                assert!(
                    matches!(m, Msg::Button { down, .. } | Msg::ButtonAt { down, .. } if down == want),
                    "{m:?}"
                );
            }
            // The control channel brings all of them again, and none counts.
            held.store(false, Ordering::Release);
            press(0);
            press(1);
            assert_eq!([next(), next()], [key(0), key(1)]);
        }
    }

    #[test]
    fn a_button_goes_out_in_its_datagram_before_the_control_channel_has_it() {
        use std::io::Read;
        /// Whether a frame of `long` bytes or more is in `came`; those before
        /// it are taken out.
        fn has(came: &mut Vec<u8>, long: usize) -> bool {
            while let Some(len) = came.first_chunk().map(|l| u32::from_be_bytes(*l)) {
                let len = 4 + len as usize;
                if len >= long || came.len() < len {
                    return len >= long;
                }
                came.drain(..len);
            }
            false
        }
        /// Puts what is there to read into `came`. A connection that is
        /// closed reads as nothing without end, so that fails.
        fn take(stream: &mut TcpStream, buf: &mut [u8], came: &mut Vec<u8>) {
            while let Ok(n) = stream.read(buf) {
                assert!(n > 0, "the server closed the connection");
                came.extend_from_slice(&buf[..n]);
            }
        }
        let (script, addr, _server) = placed_a();
        let mut stream = TcpStream::connect(addr).unwrap();
        let (client, _) = hello_on(stream.try_clone().unwrap(), "a", 1920, 1080, false);
        let mut punch = client.motion_sender(UdpSocket::bind("127.0.0.1:0").unwrap(), addr);
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let datagrams = socket.try_clone().unwrap();
        let (reader, _writer) = client.split_with_input(socket, addr).unwrap();
        // Told from a ping, which may come before it, by the length of its
        // frame: four bytes of it, the message and a tag.
        let button = Msg::ButtonAt {
            button: BUTTON_LEFT,
            down: true,
            count: 0,
            at: Spot::default(),
            before: 0,
            trail: Vec::new(),
        };
        let long = 4 + button.encode().unwrap().len() + 16;
        let mut buf = [0; 1 << 16];
        stream.set_nonblocking(true).unwrap();
        script.send(Input::Local(1919, 300)).unwrap();
        // Until the server knows what this client takes, and where.
        let by = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(Instant::now() < by, "the server sends no datagrams");
            punch
                .send(KEEPALIVE_FRACTIONS | KEEPALIVE_STROKES, 0)
                .unwrap();
            reader.acks().send().unwrap();
            thread::sleep(Duration::from_millis(50));
            let mut came = Vec::new();
            take(&mut stream, &mut buf, &mut came);
            let datagram = datagrams.recv(&mut buf).is_ok();
            if has(&mut came, long) && datagram {
                break;
            }
            for down in [false, true] {
                script.send(Input::Button(BUTTON_LEFT, down)).unwrap();
            }
        }
        for i in 0..200 {
            // What came for the one before: its pings and re-sends.
            reader.acks().send().unwrap();
            thread::sleep(Duration::from_millis(5));
            take(&mut stream, &mut buf, &mut Vec::new());
            while datagrams.recv(&mut buf).is_ok() {}
            script.send(Input::Button(BUTTON_LEFT, i % 2 == 1)).unwrap();
            // Looks without a pause: a thread woken for it would come late
            // enough for a datagram sent after it.
            let by = Instant::now() + Duration::from_secs(5);
            let mut came = Vec::new();
            while !has(&mut came, long) {
                assert!(Instant::now() < by, "button {i} did not come");
                take(&mut stream, &mut buf, &mut came);
            }
            assert!(datagrams.recv(&mut buf).is_ok(), "button {i}");
        }
    }

    /// Enters the client on the right of the server at server row 76, then
    /// moves the cursor right by 3/8 of a pixel every 2 ms until stopped.
    fn fine_capture() -> Factory {
        fake(Arc::default(), |p, stop| {
            let (mut e, mut motion, mut out) = (p.engine, p.motion, Vec::new());
            apply(&mut e, Input::Local(1919, 76), &mut out);
            deliver(&mut out, &mut motion, &p.events);
            while !stop.load(Ordering::Acquire) {
                e.on_fine_motion(96, 0, &mut out);
                deliver(&mut out, &mut motion, &p.events);
                thread::sleep(Duration::from_millis(2));
            }
        })
    }

    /// What reaches a client whose keepalives carry `x` from a server whose
    /// capture moves by fractions of a pixel: the datagrams' lengths, and
    /// the positions in them as a receiver of their length reads them.
    fn fine_arrivals(x: i32) -> (Vec<usize>, Vec<(i32, i32, proto::Frac)>) {
        let (addr, _server) = start(single(), fine_capture(), no_clipboard);
        let mut client = hello(addr, "test", 2560, 1440);
        assert_eq!(next(&mut client), Msg::Enter { x: 0, y: 101 });
        let sock = punch_with(&client, addr, x);
        let mut filter = MotionFilter::new(client.udp_rx_key());
        let (mut lens, mut got) = (Vec::new(), Vec::new());
        let mut buf = [0u8; 64];
        while got.len() < 40 {
            let (n, by) = sock
                .recv_from(&mut buf)
                .expect("no motion reached the client");
            // A client of a test before may still send to this port.
            if by != addr {
                continue;
            }
            lens.push(n);
            match filter.open(&buf[..n]) {
                Ok(m) => got.push((m.x, m.y, m.frac)),
                // Came after a later one, as they may.
                Err(proto::MotionDrop::Stale) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
        (lens, got)
    }

    #[test]
    fn a_client_whose_keepalives_ask_for_fractions_gets_them() {
        let (lens, got) = fine_arrivals(KEEPALIVE_FRACTIONS);
        assert!(
            lens.iter().all(|&n| n == proto::MOTION_FINE_PACKET_LEN),
            "{lens:?}"
        );
        assert!(got.iter().any(|&(_, _, f)| f.0 != 0), "{got:?}");
        assert!(
            got.windows(2).all(|w| (w[0].0, w[0].2) <= (w[1].0, w[1].2)),
            "{got:?}"
        );
    }

    #[test]
    fn a_client_of_0_2_2_or_older_gets_whole_positions_it_reads() {
        // Its keepalives are (0, 0), and it reads `MOTION_PACKET_LEN + 1`.
        let (lens, got) = fine_arrivals(0);
        assert!(lens.iter().all(|&n| n == MOTION_PACKET_LEN), "{lens:?}");
        assert!(got.iter().all(|&(_, _, f)| f == (0, 0)), "{got:?}");
        assert!(got.windows(2).all(|w| w[0].0 <= w[1].0), "{got:?}");
    }

    #[test]
    fn clipboard_goes_both_ways_and_stays_open_after_the_last_client() {
        use cliplink::tests::{Boxed, FakeClipboard, text};
        let fake = FakeClipboard::default();
        let f = fake.clone();
        let (addr, server) = start(single(), fake_capture(Arc::default()), move || {
            Ok(Box::new(Boxed(f.clone())) as Box<dyn Clipboard + Send>)
        });
        let mut client = connect(addr);
        client
            .send(&Msg::ClipOffer {
                seq: 9,
                formats: text("from the client"),
            })
            .unwrap();
        assert_eq!(fake.wait_sets(1), vec![text("from the client")]);

        fake.change(text("from the server"));
        assert_eq!(
            next(&mut client),
            Msg::ClipOffer {
                seq: 0,
                formats: text("from the server")
            }
        );

        drop(client);
        wait_for("the client to go", || server.get().clients.is_empty());
        thread::sleep(Duration::from_millis(100));
        assert!(
            !*fake.dropped.lock().unwrap(),
            "watched for the next client"
        );
        assert_eq!(fake.wait_sets(1).len(), 1);
    }

    #[test]
    fn a_client_connecting_is_sent_what_was_copied_before_it_came() {
        use cliplink::tests::{Gated, text};
        let gated = Gated::default();
        let g = gated.clone();
        let (addr, watch) = start(single(), fake_capture(Arc::default()), move || {
            Ok(Box::new(g.clone()) as Box<dyn Clipboard + Send>)
        });
        // Copied before any client came: watched from the start.
        wait_for("the clipboard watched", || {
            gated.change(text("early")) == clip::Delivery::Sent
        });
        let first_join = |want: Msg| {
            let mut client = hello(addr, "", 100, 100);
            let mut got = [next(&mut client), next(&mut client)];
            let ages = got.iter_mut().filter_map(age_said).count();
            assert_eq!(ages, 1, "{got:?}");
            assert!(got.contains(&Msg::Enter { x: 0, y: 7 }), "{got:?}");
            assert!(got.contains(&want), "{got:?}");
            client
        };
        let client = first_join(Msg::ClipOffer {
            seq: 1,
            formats: text("early"),
        });
        drop(client);
        wait_for("the client to go", || watch.get().clients.is_empty());

        // Copied with no client: the next one gets it.
        assert_eq!(gated.change(text("between")), clip::Delivery::Sent);
        let client = first_join(Msg::ClipOffer {
            seq: 3,
            formats: text("between"),
        });
        drop(client);
        wait_for("the client to go", || watch.get().clients.is_empty());

        // A copy marked secret is not sent, nor what went before it.
        let read = gated.0.begin_read();
        gated.0.secret(read, clip::mark::KDE_HINT, b"pw".to_vec());
        let mut client = connect(addr);
        // Copying what went before sends it: the client may not hold it.
        assert_eq!(gated.change(text("between")), clip::Delivery::Sent);
        assert_eq!(
            next(&mut client),
            Msg::ClipOffer {
                seq: 4,
                formats: text("between")
            }
        );
    }

    /// Takes out of an offer how old it says it was as the client connected.
    fn age_said(m: &mut Msg) -> Option<Duration> {
        match m {
            Msg::ClipOffer { formats, .. } => clip::age::take(formats, clip::age::OF_SERVER),
            _ => None,
        }
    }

    /// Both copied while a client was away: the server's own won, however
    /// much older.
    #[test]
    fn what_a_client_copied_before_it_connected_goes_only_over_something_older() {
        use cliplink::tests::{Gated, text};
        let t = Scratch::new("aged");
        let file = t.0.join("f.txt");
        std::fs::write(&file, b"f").unwrap();
        let files = vec![(
            clip::files::MIME_FILES.to_owned(),
            clip::files::uri_list(&[file]),
        )];
        for (here, older, goes) in [
            (text("here"), Duration::ZERO, true),
            (text("here"), Duration::from_secs(3600), false),
            (files.clone(), Duration::ZERO, true),
            (files, Duration::from_secs(3600), false),
        ] {
            let case = format!("{}, {older:?}", here[0].0);
            let gated = Gated::default();
            let g = gated.clone();
            let of = |name: &str, side| Placement {
                name: Some(name.into()),
                ..Placement::unnamed(side)
            };
            let (addr, watch) = start_in(
                Some(t.0.join("in")),
                config(vec![of("a", Side::Right), of("b", Side::Left)]),
                fake_capture(Arc::default()),
                move || Ok(Box::new(g.clone()) as Box<dyn Clipboard + Send>),
            );
            let (b, _b_say) = answering(hello(addr, "b", 100, 100));
            wait_for("b", || watch.get().clients.len() == 1);
            wait_for("the clipboard watched", || {
                gated.change(here.clone()) == clip::Delivery::Sent
            });
            thread::sleep(Duration::from_millis(500));

            let mut a = hello(addr, "a", 100, 100);
            wait_for("a", || watch.get().clients.len() == 2);
            let mut formats = text("on a");
            clip::age::add(&mut formats, clip::age::OF_CLIENT, older);
            a.send(&Msg::ClipOffer { seq: 1, formats }).unwrap();
            let until = Instant::now() + Duration::from_secs(1);
            let mut got = false;
            while let Ok((_, m)) = b.recv_timeout(until.saturating_duration_since(Instant::now())) {
                // As it was copied, with no age.
                got |= matches!(m, Ok(Msg::ClipOffer { formats, .. }) if formats == text("on a"));
            }
            assert_eq!(got, goes, "{case}");
        }
    }

    /// The time the server's computer slept counts, and just one of the two
    /// copies goes over the other, whichever way it is: the client puts the
    /// server's when its own is as old as that or older.
    #[test]
    fn a_copy_is_as_old_as_it_is_though_the_servers_computer_slept_since() {
        use cliplink::tests::{Gated, text};
        let hours = |h: u64| Duration::from_secs(h * 3600);
        let ms = Duration::from_millis(1);
        for (less, goes) in [(hours(1), true), (ms, true), (Duration::ZERO, false)] {
            let gated = Gated::default();
            let g = gated.clone();
            let of = |name: &str, side| Placement {
                name: Some(name.into()),
                ..Placement::unnamed(side)
            };
            let slept = SLEPT.with_borrow(Clone::clone);
            slept.store(0, Ordering::Relaxed);
            let (addr, watch) = start(
                config(vec![of("a", Side::Right), of("b", Side::Left)]),
                fake_capture(Arc::default()),
                move || Ok(Box::new(g.clone()) as Box<dyn Clipboard + Send>),
            );
            let (b, _b_say) = answering(hello(addr, "b", 100, 100));
            wait_for("b", || watch.get().clients.len() == 1);
            wait_for("the clipboard watched", || {
                gated.change(text("here")) == clip::Delivery::Sent
            });
            wait_got(&b, 5, |m| matches!(m, Msg::ClipOffer { .. }).then_some(()));
            slept.store(hours(8).as_millis() as u64, Ordering::Relaxed);

            let (a, a_say) = answering(hello(addr, "a", 100, 100));
            let (_, told) = wait_got(&a, 5, |mut m| age_said(&mut m));
            assert!(told >= hours(8), "{told:?}");
            let mut formats = text("on a");
            clip::age::add(&mut formats, clip::age::OF_CLIENT, told - less);
            lock(&a_say)
                .send(&Msg::ClipOffer { seq: 1, formats })
                .unwrap();
            let until = Instant::now() + Duration::from_secs(1);
            let mut got = false;
            while let Ok((_, m)) = b.recv_timeout(until.saturating_duration_since(Instant::now())) {
                got |= matches!(m, Ok(Msg::ClipOffer { formats, .. }) if formats == text("on a"));
            }
            assert_eq!(got, goes, "{less:?} younger");
        }
    }

    /// Its own copy of before came later than it made the next: that one
    /// went nowhere, taken for the older.
    #[test]
    fn what_a_client_copied_since_goes_over_its_own_that_came_late() {
        use cliplink::tests::{Gated, text};
        let gated = Gated::default();
        let g = gated.clone();
        let of = |name: &str, side| Placement {
            name: Some(name.into()),
            ..Placement::unnamed(side)
        };
        let (addr, watch) = start(
            config(vec![of("a", Side::Right), of("b", Side::Left)]),
            fake_capture(Arc::default()),
            move || Ok(Box::new(g.clone()) as Box<dyn Clipboard + Send>),
        );
        let (b, _b_say) = answering(hello(addr, "b", 100, 100));
        let mut a = hello(addr, "a", 100, 100);
        wait_for("both", || watch.get().clients.len() == 2);
        wait_for("the clipboard watched", || {
            gated.change(text("here")) == clip::Delivery::Sent
        });
        a.send(&Msg::ClipOffer {
            seq: 1,
            formats: text("one"),
        })
        .unwrap();
        wait_got(&b, 5, |m| {
            matches!(m, Msg::ClipOffer { formats, .. } if formats == text("one")).then_some(())
        });
        drop(a);
        wait_for("a gone", || watch.get().clients.len() == 1);

        let (a, a_say) = answering(hello(addr, "a", 100, 100));
        let (_, mut offered) = wait_got(&a, 5, |m| match m {
            Msg::ClipOffer { formats, .. } => Some(formats),
            _ => None,
        });
        let age = clip::age::take(&mut offered, clip::age::OF_SERVER);
        assert_eq!((age, offered), (None, text("one")));
        let mut formats = text("two");
        clip::age::add(
            &mut formats,
            clip::age::OF_CLIENT,
            Duration::from_secs(3600),
        );
        lock(&a_say)
            .send(&Msg::ClipOffer { seq: 1, formats })
            .unwrap();
        wait_got(&b, 5, |m| {
            matches!(m, Msg::ClipOffer { formats, .. } if formats == text("two")).then_some(())
        });
    }

    #[test]
    fn a_clients_clipboard_is_passed_on_to_the_others() {
        use cliplink::tests::{Boxed, FakeClipboard, text};
        let fake = FakeClipboard::default();
        let f = fake.clone();
        let cfg = config(vec![Placement {
            name: Some("a".into()),
            ..Placement::unnamed(Side::Right)
        }]);
        let (addr, watch) = start(cfg, fake_capture(Arc::default()), move || {
            Ok(Box::new(Boxed(f.clone())) as Box<dyn Clipboard + Send>)
        });
        let mut a = hello(addr, "a", 100, 100);
        assert_eq!(next(&mut a), Msg::Enter { x: 0, y: 7 });
        // Not placed: b only shares the clipboard.
        let mut b = hello(addr, "b", 100, 100);
        wait_for("two clients", || watch.get().clients.len() == 2);
        a.send(&Msg::ClipOffer {
            seq: 3,
            formats: text("copied on a"),
        })
        .unwrap();
        // Numbered anew among the server's own.
        assert_eq!(
            next(&mut b),
            Msg::ClipOffer {
                seq: 0,
                formats: text("copied on a")
            }
        );
        assert_eq!(fake.wait_sets(1), vec![text("copied on a")]);
    }

    #[test]
    fn an_emptied_clipboard_is_emptied_where_its_offer_still_is() {
        use cliplink::tests::{Boxed, FakeClipboard, text};
        let fake = FakeClipboard::default();
        let f = fake.clone();
        let cfg = config(vec![Placement {
            name: Some("a".into()),
            ..Placement::unnamed(Side::Right)
        }]);
        let (addr, watch) = start(cfg, fake_capture(Arc::default()), move || {
            Ok(Box::new(Boxed(f.clone())) as Box<dyn Clipboard + Send>)
        });
        let mut a = hello(addr, "a", 100, 100);
        assert_eq!(next(&mut a), Msg::Enter { x: 0, y: 7 });
        let mut b = hello(addr, "b", 100, 100);
        wait_for("two clients", || watch.get().clients.len() == 2);
        let offer = |seq: u32, t: &str| Msg::ClipOffer {
            seq,
            formats: text(t),
        };

        // Passed on numbered anew among the server's own; emptied by the
        // number b knows it by.
        a.send(&offer(3, "pw")).unwrap();
        assert_eq!(next(&mut b), offer(0, "pw"));
        assert_eq!(fake.wait_sets(1), vec![text("pw")]);
        a.send(&Msg::ClipClear { seq: 3 }).unwrap();
        assert_eq!(next(&mut b), Msg::ClipClear { seq: 0 });
        assert_eq!(fake.wait_sets(2), vec![text("pw"), Formats::new()]);

        // The server copied since: a's offer is held nowhere any more.
        a.send(&offer(4, "pw2")).unwrap();
        assert_eq!(next(&mut b), offer(1, "pw2"));
        assert_eq!(fake.wait_sets(3).len(), 3);
        fake.change(text("server copy"));
        assert_eq!(next(&mut a), offer(2, "server copy"));
        assert_eq!(next(&mut b), offer(2, "server copy"));
        a.send(&Msg::ClipClear { seq: 4 }).unwrap();
        a.send(&offer(5, "after")).unwrap();
        assert_eq!(next(&mut b), offer(3, "after"));
        assert_eq!(fake.wait_sets(4)[3], text("after"));

        // The server's own, emptied, is emptied on the client still holding
        // it only.
        fake.change(text("server again"));
        assert_eq!(next(&mut a), offer(4, "server again"));
        assert_eq!(next(&mut b), offer(4, "server again"));
        b.send(&offer(8, "b's")).unwrap();
        assert_eq!(next(&mut a), offer(5, "b's"));
        fake.change(Formats::new());
        assert_eq!(next(&mut b), Msg::ClipClear { seq: 4 });
        a.send(&Msg::Ping { t_us: 2 }).unwrap();
        assert_eq!(next(&mut a), Msg::Pong { t_us: 2 });
        assert_eq!(fake.wait_sets(5)[4], text("b's"));
    }

    #[test]
    fn a_client_empties_what_it_offered_on_a_connection_before() {
        use cliplink::tests::{Boxed, FakeClipboard, text};
        let fake = FakeClipboard::default();
        let f = fake.clone();
        let cfg = config(vec![Placement {
            name: Some("a".into()),
            ..Placement::unnamed(Side::Right)
        }]);
        let (addr, watch) = start(cfg, fake_capture(Arc::default()), move || {
            Ok(Box::new(Boxed(f.clone())) as Box<dyn Clipboard + Send>)
        });
        let mut a = hello(addr, "a", 100, 100);
        assert_eq!(next(&mut a), Msg::Enter { x: 0, y: 7 });
        let mut b = hello(addr, "b", 100, 100);
        wait_for("two clients", || watch.get().clients.len() == 2);
        a.send(&Msg::ClipOffer {
            seq: 3,
            formats: text("pw"),
        })
        .unwrap();
        let Msg::ClipOffer { seq, .. } = next(&mut b) else {
            panic!("not passed on");
        };
        assert_eq!(fake.wait_sets(1), vec![text("pw")]);
        drop(a);
        wait_for("a to go", || watch.get().clients.len() == 1);

        let mut a = hello(addr, "A", 100, 100);
        wait_for("a to be back", || watch.get().clients.len() == 2);
        a.send(&Msg::ClipClear { seq: 3 }).unwrap();
        assert_eq!(next(&mut b), Msg::ClipClear { seq });
        assert_eq!(fake.wait_sets(2), vec![text("pw"), Formats::new()]);
    }

    #[test]
    fn hello_welcome_motion_to_punched_address_and_release_on_disconnect() {
        let stopped = Arc::new(AtomicU32::new(0));
        let (addr, _server) = start(single(), fake_capture(stopped.clone()), no_clipboard);
        let mut client = hello(addr, "test", 2560, 1440);
        // Server row 76 of 1080 is client row 101 of 1440.
        assert_eq!(next(&mut client), Msg::Enter { x: 0, y: 101 });
        let mut receiver = punch(&client, addr);
        let (m, _) = receiver
            .recv()
            .expect("no motion reached the punched address");
        assert!(m.x > 0);
        assert_eq!(m.y, 101 + 2 * m.x);
        assert_eq!(stopped.load(Ordering::Acquire), 0);

        drop(client);
        wait_for("the capture to stop", || {
            stopped.load(Ordering::Acquire) == 1
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn motion_goes_from_the_address_the_client_connected_to() {
        let stopped = Arc::new(AtomicU32::new(0));
        let (addr, _server) = start_on(
            ports_on("0.0.0.0:0"),
            None,
            single(),
            fake_capture(stopped),
            no_clipboard,
        );
        let second = SocketAddr::from(([127, 0, 0, 2], addr.port()));
        let mut client = hello(second, "test", 2560, 1440);
        assert_eq!(next(&mut client), Msg::Enter { x: 0, y: 101 });
        let mut receiver = punch(&client, second);
        let (_, from) = receiver
            .recv()
            .expect("no motion reached the punched address");
        assert_eq!(from, second);
    }

    fn net() -> (Net, TcpListener, mpsc::Receiver<Event>) {
        let (listener, udp) = loopback_ports();
        let (hub, rx) = mpsc::channel();
        let net = Net {
            udp,
            secret: SECRET.into(),
            identity: Arc::new(Identity::generate().unwrap()),
            pins: None,
            hub,
            punchers: Arc::default(),
            motions: Arc::default(),
        };
        (net, listener, rx)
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
                    scale_pct: 100,
                    monitors: Vec::new(),
                    app: String::new(),
                    helper: false,
                },
                "version",
            ),
            (
                Msg::Hello {
                    version: PROTOCOL_VERSION,
                    screen_w: 0,
                    screen_h: 10,
                    name: String::new(),
                    scale_pct: 100,
                    monitors: Vec::new(),
                    app: String::new(),
                    helper: false,
                },
                "screen size",
            ),
        ] {
            let (net, listener, hub) = net();
            let addr = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                let (s, a) = listener.accept().unwrap();
                session(s, &net, filelink::Ticket::untracked(a.ip()))
            });
            let mut client = Conn::client(TcpStream::connect(addr).unwrap(), SECRET, None).unwrap();
            client.send(&first).unwrap();
            match server.join().unwrap() {
                Err(ServerError::Protocol(m)) => assert!(m.contains(want), "{m}"),
                other => panic!("expected protocol error, got {other:?}"),
            }
            // But that one came, and did not join.
            let heard: Vec<Event> = hub.try_iter().collect();
            let came = |e: &Event| matches!(e, Event::Coming(_) | Event::CameNot(_));
            assert!(
                heard.len() == 2 && heard.iter().all(came),
                "the hub heard of it"
            );
        }
    }

    #[test]
    fn silent_client_times_out_in_the_handshake() {
        let (net, listener, _hub) = net();
        let idle = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let me = idle.local_addr().unwrap();
        let server = thread::spawn(move || {
            // Only this test's connection: a port freed by another test may
            // have been reused for this listener while something still
            // connects to it.
            let (s, a) = loop {
                let (s, a) = listener.accept().unwrap();
                if a == me {
                    break (s, a);
                }
            };
            let started = Instant::now();
            let r = session(s, &net, filelink::Ticket::untracked(a.ip()));
            (r, started.elapsed())
        });
        let (r, took) = server.join().unwrap();
        // What ended it is the read timing out, not the clock read here.
        assert!(
            matches!(
                &r,
                Err(ServerError::Proto(ProtoError::Io(e)))
                    if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
            ),
            "{r:?} after {took:?}"
        );
        // Not before the timeout; the upper bound only says it did not wait
        // for ever, with room for a loaded machine.
        assert!(
            // A read timeout may end a little early on Windows.
            took >= HANDSHAKE_TIMEOUT - Duration::from_millis(100) && took < HANDSHAKE_TIMEOUT * 3,
            "{took:?}"
        );
        drop(idle);
    }

    #[test]
    fn capture_failure_ends_the_session() {
        let (addr, _server) = start(
            single(),
            Box::new(|_| Err(ServerError::Capture("no hooks".into()))),
            no_clipboard,
        );
        let mut client = hello(addr, "", 100, 100);
        assert!(client.recv().is_err());
    }

    #[test]
    fn a_failed_capture_is_tried_again_ever_later_and_not_for_ever() {
        let mut now = Instant::now();
        let failed = ServerError::Capture("x".into());
        let mut r = Recovery::default();
        assert!(r.due(now));
        r.started(now);
        for wait in CAPTURE_RETRY {
            r.failed(&failed, now);
            assert!(!r.due(now + wait - Duration::from_millis(1)));
            assert!(r.due(now + wait));
            // A capture that starts and ends at once starts nothing over.
            now += wait;
            r.started(now);
        }
        r.failed(&failed, now);
        assert_eq!(r.next, None);
        // A client connecting is worth one more try.
        r.joined(now);
        assert!(r.due(now));
        r.failed(&failed, now);
        assert_eq!(r.next, None);
        // One that ran for a while was fine.
        r.started(now);
        now += CAPTURE_STEADY;
        r.failed(&failed, now);
        assert_eq!(r.next, Some(now + CAPTURE_RETRY[0]));
    }

    #[test]
    fn a_capture_the_user_ended_is_not_asked_for_again_at_once() {
        let now = Instant::now();
        let held = ServerError::CaptureHeld("x".into());
        let mut r = Recovery::default();
        r.started(now);
        r.failed(&held, now);
        assert_eq!(r.down.as_deref(), Some("no input capture: x"));
        assert!(!r.due(now + CAPTURE_ASK_MAX), "no try on its own");
        r.joined(now + CAPTURE_ASK - Duration::from_millis(1));
        assert_eq!(r.next, None);
        r.joined(now + CAPTURE_ASK);
        assert!(r.due(now + CAPTURE_ASK));
        // Refused: longer before the next.
        r.failed(&held, now);
        r.joined(now + CAPTURE_ASK * 4 - Duration::from_millis(1));
        assert_eq!(r.next, None);
        for _ in 0..40 {
            r.failed(&held, now);
        }
        r.joined(now + CAPTURE_ASK_MAX);
        assert!(r.due(now + CAPTURE_ASK_MAX));
        // The answer to a dialog is looked at whenever it comes.
        r.failed(&held, now);
        r.answered(now);
        assert!(r.due(now));
    }

    #[test]
    fn an_answer_counts_with_the_question_it_is_for() {
        let mut now = Instant::now();
        let held = ServerError::CaptureHeld("x".into());
        let mut r = Recovery::default();
        r.started(now);
        // Asked, and refused a while later with no client to start for.
        r.failed(&held, now);
        now += Duration::from_secs(300);
        r.answered(now);
        // One that comes back soon only learns of it.
        r.joined(now + CAPTURE_ASK - Duration::from_millis(1));
        assert!(!r.may_ask);
        r.failed(&held, now + CAPTURE_ASK - Duration::from_millis(1));
        now += CAPTURE_ASK;
        r.joined(now);
        assert!(r.due(now) && r.may_ask);
        r.may_ask = false;
        // The second question.
        r.failed(&held, now);
        r.joined(now + CAPTURE_ASK * 4 - Duration::from_millis(1));
        assert!(!r.may_ask);
        r.joined(now + CAPTURE_ASK * 4);
        assert!(r.may_ask);
    }

    #[test]
    fn clients_connecting_while_a_dialog_is_up_make_no_later_wait_longer() {
        let mut now = Instant::now();
        let asking = ServerError::CaptureHeld(CAPTURE_ASKING.into());
        let mut r = Recovery::default();
        r.started(now);
        r.failed(&asking, now);
        for _ in 0..27 {
            now += Duration::from_secs(10);
            r.joined(now);
            if r.due(now) {
                r.failed(&asking, now);
            }
        }
        r.answered(now);
        r.failed(&ServerError::CaptureHeld("refused".into()), now);
        r.joined(now + CAPTURE_ASK - Duration::from_millis(1));
        assert_eq!(r.next, None);
        now += CAPTURE_ASK;
        r.joined(now);
        assert!(r.due(now));
        // The next dialog counts.
        r.failed(&asking, now);
        r.answered(now);
        r.failed(&ServerError::CaptureHeld("refused".into()), now);
        r.joined(now + CAPTURE_ASK * 4 - Duration::from_millis(1));
        assert_eq!(r.next, None);
        r.joined(now + CAPTURE_ASK * 4);
        assert!(r.due(now + CAPTURE_ASK * 4));
        // So does one put up after an answer no client was there for.
        r.failed(&asking, now);
        r.answered(now);
        r.joined(now + CAPTURE_ASK_MAX);
        let held = r.held;
        r.failed(&asking, now + CAPTURE_ASK_MAX);
        assert_eq!(r.held, held + 1);
    }

    #[test]
    fn a_capture_that_ran_for_a_while_may_ask_the_user_again() {
        let now = Instant::now();
        let failed = ServerError::Capture("x".into());
        let steady = now + CAPTURE_STEADY;
        let mut r = Recovery::default();
        r.started(now);
        r.failed(&failed, steady - Duration::from_millis(1));
        assert!(!r.may_ask);
        r.started(now);
        r.failed(&failed, steady);
        assert!(r.may_ask && r.next.is_some());
        // Not one that was stopped long ago.
        let mut r = Recovery::default();
        r.started(now);
        r.stopped();
        r.failed(&failed, steady);
        assert!(!r.may_ask);
        // One the user ended does not come back on its own.
        r.started(now);
        r.failed(&ServerError::CaptureHeld("x".into()), steady);
        assert_eq!(r.next, None);
    }

    #[test]
    fn a_client_that_connects_while_the_capture_runs_lets_the_next_one_ask() {
        // The same client in place of its old connection, and a second one.
        for joins in ["a", "b"] {
            let asks = Arc::new(Mutex::new(Vec::new()));
            let end = Arc::new(AtomicU32::new(0));
            let (seen, over) = (asks.clone(), end.clone());
            let (addr, _server) = start(
                config(
                    [("a", Side::Right), ("b", Side::Left)]
                        .map(|(name, side)| Placement {
                            name: Some(name.into()),
                            ..Placement::unnamed(side)
                        })
                        .into(),
                ),
                fake(Arc::default(), move |p, stop| {
                    let n = {
                        let mut seen = lock(&seen);
                        seen.push(p.may_ask);
                        seen.len() as u32
                    };
                    while !stop.load(Ordering::Acquire) && over.load(Ordering::Acquire) < n {
                        thread::sleep(Duration::from_millis(5));
                    }
                }),
                no_clipboard,
            );
            let starts = |n: usize| wait_for("the capture", || lock(&asks).len() == n);
            let _a = hello(addr, "a", 100, 100);
            starts(1);
            end.store(1, Ordering::Release);
            starts(2);
            let _joined = hello(addr, joins, 100, 100);
            end.store(2, Ordering::Release);
            starts(3);
            assert_eq!(*lock(&asks), [true, false, true], "{joins}");
        }
    }

    #[test]
    fn a_capture_waiting_for_the_user_keeps_the_client_and_starts_once_answered() {
        use proto::status::LinkState;
        let starts = Arc::new(AtomicU32::new(0));
        let n = starts.clone();
        let running = fake_capture(Arc::default());
        let (tx, rx) = mpsc::channel();
        let (addr, server) = start(
            single(),
            Box::new(move |p| {
                if n.fetch_add(1, Ordering::AcqRel) > 0 {
                    return running(p);
                }
                tx.send(p.events.clone()).unwrap();
                Err(ServerError::CaptureHeld("allow it in the dialog".into()))
            }),
            no_clipboard,
        );
        let mut client = hello(addr, "", 100, 100);
        let hub = rx.recv().unwrap();
        wait_for("the wait in the status", || {
            let s = server.status.snapshot();
            s.state == LinkState::Error && s.error.contains("allow it in the dialog")
        });
        // Nothing starts it but the answer.
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(starts.load(Ordering::Acquire), 1);
        hub.send(Event::CaptureAnswered).unwrap();
        assert_eq!(next(&mut client), Msg::Enter { x: 0, y: 7 });
        wait_for("the status to be connected", || {
            server.status.snapshot().state == LinkState::Connected
        });
    }

    /// A capture that enters the client with a key held. The first `ends`
    /// times it then ends on its own, letting go of the input first with
    /// `tidy`; after that it runs until stopped. Counts its starts.
    fn ending_capture(ends: u32, tidy: bool, starts: Arc<AtomicU32>) -> Factory {
        fake(Arc::default(), move |p, stop| {
            let n = starts.fetch_add(1, Ordering::AcqRel);
            let (mut e, mut motion, mut out) = (p.engine, p.motion, Vec::new());
            apply(&mut e, Input::Local(1919, 76), &mut out);
            apply(&mut e, Input::Key(0x41, 0x1e, true), &mut out);
            deliver(&mut out, &mut motion, &p.events);
            if n < ends {
                if tidy {
                    e.release(&mut out);
                    deliver(&mut out, &mut motion, &p.events);
                }
                return;
            }
            while !stop.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(5));
            }
        })
    }

    #[test]
    fn a_capture_that_ends_on_its_own_shows_in_the_status_and_is_started_again() {
        use proto::status::LinkState;
        let starts = Arc::new(AtomicU32::new(0));
        let (addr, server) = start(
            single(),
            ending_capture(1, true, starts.clone()),
            no_clipboard,
        );
        let mut client = connect(addr);
        assert!(matches!(next(&mut client), Msg::Key { down: true, .. }));
        assert!(matches!(next(&mut client), Msg::Key { down: false, .. }));
        assert_eq!(next(&mut client), Msg::Leave);
        wait_for("the error in the status", || {
            server.status.snapshot().state == LinkState::Error
        });
        let error = server.status.snapshot().error;
        assert!(error.contains("capture"), "{error}");
        assert_eq!(server.get().cursor, Cursor::Server);
        // The client stayed connected, and the new capture reaches it.
        assert_eq!(next(&mut client), Msg::Enter { x: 0, y: 7 });
        wait_for("the status to be connected again", || {
            server.status.snapshot().state == LinkState::Connected
        });
        assert_eq!(server.status.snapshot().error, "");
        assert_eq!(starts.load(Ordering::Acquire), 2);
    }

    #[test]
    fn a_capture_that_ends_after_its_client_connected_again_brings_the_cursor_home() {
        let end = Arc::new(AtomicBool::new(false));
        let now = end.clone();
        let (addr, server) = start(
            single(),
            fake(Arc::default(), move |p, stop| {
                if now.load(Ordering::Acquire) {
                    return;
                }
                let (mut e, mut motion, mut out) = (p.engine, p.motion, Vec::new());
                apply(&mut e, Input::Local(1919, 76), &mut out);
                deliver(&mut out, &mut motion, &p.events);
                // No input comes, so the engine does not learn of the new
                // connection.
                while !stop.load(Ordering::Acquire) && !now.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(5));
                }
            }),
            no_clipboard,
        );
        let mut old = hello(addr, "desk", 100, 100);
        assert!(matches!(next(&mut old), Msg::Enter { .. }));
        let _new = hello(addr, "desk", 100, 100);
        while old.recv().is_ok() {}
        thread::sleep(Duration::from_millis(200));
        assert_eq!(server.get().cursor, Cursor::Client("desk".into()));
        end.store(true, Ordering::Release);
        wait_for("the cursor home", || server.get().cursor == Cursor::Server);
    }

    #[test]
    fn a_capture_that_dies_in_a_drag_stops_the_drop_here() {
        /// Tells when it is stopped, on which a real one calls its copy off
        /// ([`Event::SinkCalledOff`]).
        struct Stops(Mutex<mpsc::Sender<()>>);
        impl SinkFiles for Stops {
            fn files(&self, _: u64, _: Vec<PathBuf>) {}
            fn coming(&self, _: clip::files::Finished) {}
            fn cancel(&self, _: u64) {}
        }
        impl sink::ServerSink for Stops {
            fn start(&self, _: u64, _: Vec<String>, _: u32) {}
            fn up(&self, _: u8) {}
            fn stop(&self) {
                let _ = lock(&self.0).send(());
            }
        }
        let mut two = two_clients("capture-dies-sink", false, false);
        let (tx, stopped) = mpsc::channel();
        let sink = Arc::new(Stops(Mutex::new(tx)));
        two.script.send(Input::Sink(sink)).unwrap();
        two.press_on_a();
        two.drag_off_a(0, "dragged.txt", -100);
        assert!(stopped.try_recv().is_err());
        // The capture's thread ends as its script does, letting go of nothing.
        two.script = mpsc::channel().0;
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn a_client_that_connects_again_ends_the_drag_relayed_from_it_once() {
        let two = two_clients("rejoin-source", true, true);
        let id = two.relayed_to_b();
        none_within(&two.b, 300, |m| matches!(m, Msg::DragCancel { .. }));
        let (_a, _) = hello_session(two.addr, "a", 1920, 1080);
        wait_got(&two.b, 8, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
        // Nor again as the older session ends.
        none_within(&two.b, 1000, |m| matches!(m, Msg::DragCancel { .. }));
    }

    #[test]
    fn a_client_that_connects_again_ends_the_drag_relayed_to_it_once() {
        let two = two_clients("rejoin-target", true, true);
        let id = two.relayed_to_b();
        none_within(&two.a, 300, |m| matches!(m, Msg::DragCancel { .. }));
        let (_b, _) = hello_session(two.addr, "b", 1920, 1080);
        wait_got(&two.a, 8, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
        none_within(&two.a, 1000, |m| matches!(m, Msg::DragCancel { .. }));
    }

    #[test]
    fn a_client_that_connects_again_ends_its_drop_on_the_server_once() {
        let two = two_clients("rejoin-sink", true, true);
        let sunk = with_sink(&two);
        two.press_on_a();
        let id = two.drag_off_a(0, "dragged.txt", -100);
        let (_a, _) = hello_session(two.addr, "a", 1920, 1080);
        assert_eq!(sunk.recv_timeout(Duration::from_secs(8)), Ok((id, None)));
        assert!(sunk.recv_timeout(Duration::from_secs(1)).is_err());
    }

    #[test]
    fn a_capture_that_dies_with_a_relayed_drag_on_b_ends_it_on_both() {
        let mut two = two_clients("capture-dies-relay", false, true);
        let id = two.relayed_to_b();
        two.script = mpsc::channel().0;
        wait_got(&two.b, 5, |m| (m == Msg::Leave).then_some(()));
        // As a client does with the drag it holds.
        two.say_b(Msg::DragCancel { transfer_id: id });
        wait_got(&two.a, 5, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
    }

    #[test]
    fn a_capture_that_ends_without_letting_go_brings_the_cursor_home() {
        let (addr, server) = start(
            single(),
            ending_capture(1, false, Arc::default()),
            no_clipboard,
        );
        let mut client = connect(addr);
        assert!(matches!(next(&mut client), Msg::Key { down: true, .. }));
        // The client lets go of what is held there on a Leave.
        assert_eq!(next(&mut client), Msg::Leave);
        wait_for("the cursor home", || server.get().cursor == Cursor::Server);
        assert_eq!(next(&mut client), Msg::Enter { x: 0, y: 7 });
    }

    /// A system bus as far as its Hello: what is asked after that is counted
    /// in `asked` and never answered.
    #[cfg(target_os = "linux")]
    fn mute_bus(s: std::os::unix::net::UnixStream, asked: &AtomicU32) -> std::io::Result<()> {
        use std::io::{BufRead, BufReader, Read, Write};
        let (mut r, mut w) = (BufReader::new(s.try_clone()?), s);
        loop {
            let mut line = String::new();
            r.read_line(&mut line)?;
            match line.trim_start_matches('\0').trim_end() {
                "BEGIN" => break,
                "NEGOTIATE_UNIX_FD" => w.write_all(b"AGREE_UNIX_FD\r\n")?,
                "AUTH EXTERNAL" => w.write_all(b"DATA\r\n")?,
                "" => return Ok(()),
                _ => w.write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")?,
            }
        }
        let mut head = [0; 16];
        r.read_exact(&mut head)?;
        let fields = u32::from_le_bytes([head[12], head[13], head[14], head[15]]);
        r.read_exact(&mut vec![0; fields.next_multiple_of(8) as usize])?;
        // The answer: its body is 9 bytes, its header fields are 15.
        let mut hello = b"l\x02\x01\x01\x09\0\0\0\x01\0\0\0\x0f\0\0\0\x05\x01u\0".to_vec();
        hello.extend(&head[8..12]);
        hello.extend(b"\x08\x01g\0\x01s\0\0\x04\0\0\0:1.1\0");
        w.write_all(&hello)?;
        r.read_exact(&mut head)?;
        asked.fetch_add(1, Ordering::Relaxed);
        r.read_to_end(&mut Vec::new())?;
        Ok(())
    }

    /// Runs the test `name` by itself, on a system bus whose rtkit does not
    /// answer, and returns the least of a few times it printed (`took <ms>`).
    #[cfg(target_os = "linux")]
    fn least_without_an_answer(name: &str) -> u64 {
        let path = std::env::temp_dir().join(format!("floe-mute-server-{}", std::process::id()));
        let bus = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let asked = Arc::new(AtomicU32::new(0));
        let its = asked.clone();
        thread::spawn(move || {
            for s in bus.incoming() {
                let its = its.clone();
                thread::spawn(move || mute_bus(s.unwrap(), &its));
            }
        });
        let least = (0..3)
            .map(|_| {
                let out = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &format!("tests::{name}"), "--nocapture"])
                    .env(
                        "DBUS_SYSTEM_BUS_ADDRESS",
                        format!("unix:path={}", path.display()),
                    )
                    .env("FLOE_TEST_ALONE", "1")
                    .output()
                    .unwrap();
                let said = String::from_utf8_lossy(&out.stdout).into_owned();
                let took = said.split("took ").nth(1).and_then(|s| s.split(' ').next());
                took.and_then(|s| s.parse().ok()).expect(&said)
            })
            .min();
        std::fs::remove_file(&path).unwrap();
        assert!(asked.load(Ordering::Relaxed) >= 3, "rtkit was not asked");
        least.unwrap()
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_first_message_does_not_wait_for_an_rtkit_that_does_not_answer() {
        if std::env::var_os("FLOE_TEST_ALONE").is_none() {
            let least = least_without_an_answer(
                "the_first_message_does_not_wait_for_an_rtkit_that_does_not_answer",
            );
            assert!(least < 700, "{least} ms");
            return;
        }
        let since = Instant::now();
        let (addr, _server) = start(single(), fake_capture(Arc::default()), no_clipboard);
        let _client = connect(addr);
        println!("took {} ms", since.elapsed().as_millis());
    }

    #[test]
    fn the_threads_the_keys_go_through_are_raised() {
        let (addr, _server) = start(single(), fake_capture(Arc::default()), no_clipboard);
        let _client = connect(addr);
        for name in ["hub", "control out"] {
            wait_for(name, || {
                proto::prio::threads().iter().any(|(n, _)| *n == name)
            });
        }
    }

    #[test]
    fn a_ping_goes_right_behind_the_last_message_before_a_pause() {
        let (addr, _server) = start(single(), fake_capture(Arc::default()), no_clipboard);
        let mut client = connect(addr);
        let tail = Msg::Ping {
            t_us: proto::TAIL_PING,
        };
        assert_eq!(client.recv().unwrap(), tail);
        // As an older client answers it. Then only the pings of the session.
        client
            .send(&Msg::Pong {
                t_us: proto::TAIL_PING,
            })
            .unwrap();
        for _ in 0..2 {
            let m = client.recv().unwrap();
            let Msg::Ping { t_us } = m else {
                panic!("unexpected {m:?}");
            };
            assert_ne!(t_us, proto::TAIL_PING);
            client.send(&Msg::Pong { t_us }).unwrap();
        }
        // One from a client asks for nothing either.
        client.send(&tail).unwrap();
        client.send(&Msg::Ping { t_us: 7 }).unwrap();
        assert_eq!(next(&mut client), Msg::Pong { t_us: 7 });
    }

    #[test]
    fn client_that_stops_answering_pings_is_dropped() {
        let stopped = Arc::new(AtomicU32::new(0));
        let (addr, _server) = start(single(), fake_capture(stopped.clone()), no_clipboard);
        let mut client = connect(addr);
        let t_us = match client.recv().unwrap() {
            Msg::Ping { t_us } => t_us,
            other => panic!("expected Ping, got {other:?}"),
        };
        let answered = Instant::now();
        client.send(&Msg::Pong { t_us }).unwrap();
        // Keep the connection open but never answer again.
        let ended = loop {
            match client.recv() {
                Ok(Msg::Ping { .. }) => {}
                Ok(other) => panic!("unexpected {other:?}"),
                Err(_) => break answered.elapsed(),
            }
        };
        assert!(ended > SILENCE_TIMEOUT, "{ended:?}");
        assert!(ended < PING_INTERVAL * 3 + SILENCE_TIMEOUT, "{ended:?}");
        wait_for("the capture to stop", || {
            stopped.load(Ordering::Acquire) == 1
        });
    }

    #[test]
    fn a_client_heard_in_datagrams_only_is_kept_a_while() {
        let (addr, watch) = start(single(), fake_capture(Arc::default()), no_clipboard);
        let mut client = connect(addr);
        let since = Instant::now();
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut sender = client.motion_sender(sock, addr);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let says = thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                sender.send(0, 0).unwrap();
                thread::sleep(Duration::from_millis(500));
            }
        });
        // Nothing of the TCP connection gets to the server for longer than
        // it waits for a client that is gone.
        while since.elapsed() < SILENCE_TIMEOUT + Duration::from_secs(3) {
            match client.recv() {
                Ok(_) => {}
                Err(e) => panic!("dropped after {:?}: {e}", since.elapsed()),
            }
        }
        client.send(&Msg::Pong { t_us: 0 }).unwrap();
        // Not for ever.
        let since = Instant::now();
        while client.recv().is_ok() {}
        let ended = since.elapsed();
        assert!(ended > SILENCE_TIMEOUT + PING_INTERVAL, "{ended:?}");
        assert!(ended < HELD_UP_TIMEOUT + PING_INTERVAL * 3, "{ended:?}");
        stop.store(true, Ordering::Release);
        says.join().unwrap();
        wait_for("no clients", || watch.get().clients.is_empty());
    }

    /// The client's program half hangs: it takes and sends nothing on TCP, and
    /// its datagrams come all the same.
    #[test]
    fn the_user_takes_the_cursor_back_from_a_client_heard_in_datagrams_only() {
        let (script, inputs) = mpsc::channel();
        let cap = scripted(Arc::default(), inputs);
        let (addr, watch) = start(single(), cap, no_clipboard);
        let client = hello(addr, "a", 100, 100);
        let since = Instant::now();
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut sender = client.motion_sender(sock, addr);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let says = thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                sender.send(0, 0).unwrap();
                thread::sleep(Duration::from_millis(100));
            }
        });
        wait_for("the client", || !watch.get().clients.is_empty());
        thread::sleep(SILENCE_TIMEOUT + Duration::from_secs(1));
        let say = |i| script.send(i).unwrap();
        for way in ["the edge", "Scroll Lock", "the hotkey", "a button up"] {
            say(Input::Local(1919, 76));
            wait_for("the cursor on it", || {
                watch.get().cursor == Cursor::Client("a".into())
            });
            // Held there as the user gives up on it.
            say(Input::Key(0x41, 0x1E, true));
            let asked = Instant::now();
            match way {
                "the edge" => say(Input::Raw(-50, 0)),
                "Scroll Lock" => say(Input::Key(keymap::VK_SCROLL, 0x46, true)),
                "the hotkey" => say(Input::Hotkey),
                _ => {
                    say(Input::Button(BUTTON_LEFT, true));
                    say(Input::Raw(-50, 0));
                    say(Input::Button(BUTTON_LEFT, false));
                    say(Input::Raw(-50, 0));
                }
            }
            wait_for(way, || watch.get().cursor == Cursor::Server);
            let took = asked.elapsed();
            assert!(took < Duration::from_secs(1), "{way}: {took:?}");
            println!("{way}: {took:?}");
        }
        // The connection stayed all the while.
        assert!(since.elapsed() < HELD_UP_TIMEOUT);
        assert_eq!(watch.get().clients.len(), 1);
        stop.store(true, Ordering::Release);
        says.join().unwrap();
        drop(client);
    }

    #[test]
    fn a_client_whose_tcp_is_held_up_hears_the_server_without_the_cursor() {
        let (addr, _watch) = start(single(), fake_capture(Arc::default()), no_clipboard);
        let client = connect(addr);
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let took = sock.try_clone().unwrap();
        let (mut reader, mut writer) = client.split_with_input(sock, addr).unwrap();
        reader.set_read_timeout(Some(Duration::from_secs(5)), Duration::ZERO);
        let acks = reader.acks();
        // Datagrams that came to the client within `d`, as it says every
        // half a second that it takes them, and answers pings or not.
        let mut within = |d: Duration, answers: bool| {
            let (mut n, since) = (0, Instant::now());
            while since.elapsed() < d {
                acks.send().unwrap();
                let until = Instant::now() + Duration::from_millis(500);
                while Instant::now() < until {
                    if answers {
                        writer.send(&Msg::Pong { t_us: 0 }).unwrap();
                    }
                    let mut buf = [0; 2048];
                    n += u32::from(took.recv(&mut buf).is_ok());
                    thread::sleep(Duration::from_millis(20));
                }
            }
            n
        };
        within(Duration::from_millis(500), true);
        assert_eq!(within(Duration::from_secs(3), true), 0, "TCP does");
        let n = within(Duration::from_secs(5), false);
        assert!((3..=6).contains(&n), "{n} datagrams");
    }

    #[test]
    fn pings_and_what_the_client_asks_get_through_while_tcp_is_held_up() {
        let (addr, _watch) = start(single(), fake_capture(Arc::default()), no_clipboard);
        let (link, held) = held_link(addr);
        let client = hello(link, "", 100, 100);
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut reader, mut writer) = client.split_with_input(socket, addr).unwrap();
        reader.set_read_timeout(Some(Duration::from_secs(5)), HELD_UP_TIMEOUT);
        let acks = reader.acks();
        let mut next = |want: fn(&Msg) -> bool| loop {
            let m = reader.recv().unwrap();
            if want(&m) {
                return m;
            }
        };
        // The session is taken up once its first ping came: until then the
        // server drops what the client says of the datagrams.
        next(|m| matches!(m, Msg::Ping { .. }));
        acks.ask(8);
        acks.send().unwrap();
        next(|m| *m == Msg::Pong { t_us: 8 });
        held.store(true, Ordering::Release);
        let since = Instant::now();
        acks.ask(9);
        acks.send().unwrap();
        next(|m| *m == Msg::Pong { t_us: 9 });
        assert!(since.elapsed() < Duration::from_millis(500));
        acks.ask(0);
        // One it was sent before is on the way still.
        let mut pings = 0;
        while since.elapsed() < Duration::from_secs(4) {
            let m = next(|m| matches!(m, Msg::Ping { .. }));
            writer.send(&Msg::Pong { t_us: 0 }).unwrap();
            pings += 1;
            assert_ne!(m, Msg::Ping { t_us: 0 });
        }
        assert!(pings >= 2, "{pings}");
    }

    #[test]
    fn client_that_never_answers_a_ping_is_dropped() {
        let (addr, watch) = start(single(), fake_capture(Arc::default()), no_clipboard);
        let mut client = connect(addr);
        let welcomed = Instant::now();
        let ended = loop {
            match client.recv() {
                Ok(_) if welcomed.elapsed() > Duration::from_secs(10) => {
                    panic!("still connected after 10 s without a pong")
                }
                Ok(_) => {}
                Err(_) => break welcomed.elapsed(),
            }
        };
        assert!(ended < PING_INTERVAL * 3 + SILENCE_TIMEOUT, "{ended:?}");
        wait_for("no clients", || watch.get().clients.is_empty());
    }

    /// Connects and sends the control channel's magic, then `rest` one byte a
    /// second; returns how long after connecting the server hung up, or `None`
    /// when it did not within `limit`.
    fn hangup_after(addr: SocketAddr, rest: usize, limit: Duration) -> Option<Duration> {
        let mut s = TcpStream::connect(addr).unwrap();
        let started = Instant::now();
        let mut reader = s.try_clone().unwrap();
        let closed = thread::spawn(move || {
            let _ = io::Read::read(&mut reader, &mut [0u8; 64]);
            started.elapsed()
        });
        io::Write::write_all(&mut s, b"FLOE").unwrap();
        let mut sent = 0;
        while !closed.is_finished() && started.elapsed() < limit {
            if sent < rest && io::Write::write_all(&mut s, &[0]).is_ok() {
                sent += 1;
            }
            thread::sleep(Duration::from_secs(1));
        }
        let _ = s.shutdown(std::net::Shutdown::Both);
        let took = closed.join().unwrap();
        (took < limit).then_some(took)
    }

    #[test]
    fn a_handshake_sent_a_byte_at_a_time_is_cut_at_its_deadline() {
        let (addr, _server) = start(single(), fake_capture(Arc::default()), no_clipboard);
        // Short of a whole client hello, and each byte well within the read
        // timeout.
        let took = hangup_after(addr, 30, Duration::from_secs(20));
        assert!(
            took.is_some_and(|t| t < Duration::from_secs(12)),
            "{took:?}"
        );
    }

    #[test]
    fn a_client_that_stops_after_the_magic_is_closed_by_the_read_timeout() {
        let (addr, _server) = start(single(), fake_capture(Arc::default()), no_clipboard);
        let took = hangup_after(addr, 0, Duration::from_secs(20));
        // A socket's read timeout may end a little early on Windows (its
        // timer ticks): a tenth of a second is left for that.
        let at_least = HANDSHAKE_TIMEOUT - Duration::from_millis(100);
        assert!(
            took.is_some_and(|t| t >= at_least && t < HANDSHAKE_TIMEOUT * 3 / 2),
            "{took:?}"
        );
    }

    #[test]
    fn quitting_waits_for_no_file_thread_to_let_go_of_the_input_and_say_bye() {
        use clip::files::{Notice, report_to};
        let two = two_clients("quit-stuck", true, true);
        two.press_on_a();
        // The thread that takes copies in from a is held up as it tells of
        // this one, known by its size.
        const SIZE: u64 = 12_347;
        let (held, stuck) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let (held, wait) = (Mutex::new(held), Mutex::new(wait));
        report_to(Some(Arc::new(move |n: &Notice| {
            if matches!(n, Notice::Receiving { total: SIZE, .. }) {
                let _ = lock(&held).send(());
                let _ = lock(&wait).recv_timeout(Duration::from_secs(30));
            }
        })));
        let path = two.file("stuck.bin");
        std::fs::write(&path, vec![1; SIZE as usize]).unwrap();
        two.a_files.as_ref().unwrap().0.send(vec![path]).unwrap();
        stuck.recv_timeout(Duration::from_secs(5)).unwrap();
        let since = Instant::now();
        two._server.status.request_quit();
        let (up, ()) = wait_got(&two.a, 20, |m| (m == left(false)).then_some(()));
        let (bye, ()) = wait_got(&two.a, 20, |m| (m == Msg::Bye).then_some(()));
        let ended = wait_ended(&two._server, 20);
        report_to(None);
        let _ = go.send(());
        for at in [up, bye] {
            assert!(at - since < Duration::from_millis(1500), "{:?}", at - since);
        }
        assert!(
            ended - since < Duration::from_secs(6),
            "{:?}",
            ended - since
        );
    }

    #[test]
    fn a_capture_slow_to_end_holds_no_key_down_on_the_client() {
        const SLOW: Duration = Duration::from_secs(2);
        let capture = fake(Arc::default(), |p, stop| {
            let (mut e, mut motion, mut out) = (p.engine, p.motion, Vec::new());
            apply(&mut e, Input::Local(1919, 76), &mut out);
            apply(&mut e, Input::Key(0x41, 0x1e, true), &mut out);
            deliver(&mut out, &mut motion, &p.events);
            while !stop.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(5));
            }
            e.release(&mut out);
            deliver(&mut out, &mut motion, &p.events);
            thread::sleep(SLOW);
        });
        let (addr, server) = start(single(), capture, no_clipboard);
        let mut client = hello(addr, "test", 2560, 1440);
        while !matches!(next(&mut client), Msg::Key { down: true, .. }) {}
        let since = Instant::now();
        server.status.request_quit();
        while next(&mut client) != Msg::Leave {}
        assert!(since.elapsed() < SLOW / 2, "{:?}", since.elapsed());
        while next(&mut client) != Msg::Bye {}
        assert!(since.elapsed() >= SLOW, "{:?}", since.elapsed());
    }

    /// When `server`, which was asked to quit, ended.
    fn wait_ended(server: &Running, secs: u64) -> Instant {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !server.thread.as_ref().unwrap().is_finished() {
            assert!(Instant::now() < deadline, "still running after {secs} s");
            thread::sleep(Duration::from_millis(5));
        }
        Instant::now()
    }

    #[test]
    fn a_client_greeting_while_the_server_quits_is_closed() {
        let (listener, udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let status = Arc::new(Status::new());
        let st = status.clone();
        let server = thread::spawn(move || {
            serve(
                listener,
                udp,
                &single(),
                Arc::new(Watch::default()),
                st,
                fake_capture(Arc::default()),
                no_clipboard,
            )
        });
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut client = Conn::client(stream, SECRET, None).unwrap();
        // The session waits for Hello now.
        thread::sleep(Duration::from_millis(300));
        status.request_quit();
        server.join().unwrap().unwrap();
        client
            .send(&Msg::Hello {
                version: PROTOCOL_VERSION,
                screen_w: 100,
                screen_h: 100,
                name: String::new(),
                scale_pct: 100,
                monitors: Vec::new(),
                app: String::new(),
                helper: false,
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let ended = loop {
            if Instant::now() > deadline {
                break false;
            }
            match client.recv() {
                Ok(Msg::Ping { t_us }) => {
                    let _ = client.send(&Msg::Pong { t_us });
                }
                Ok(_) => {}
                Err(_) => break true,
            }
        };
        assert!(ended, "the session outlived the run it was accepted by");
    }

    #[test]
    fn a_client_of_another_version_shows_in_the_status_until_it_comes_back_updated() {
        let (listener, udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let status = Arc::new(Status::new());
        let st = status.clone();
        let server = thread::spawn(move || {
            serve(
                listener,
                udp,
                &single(),
                Arc::new(Watch::default()),
                st,
                fake_capture(Arc::default()),
                no_clipboard,
            )
        });
        let wait_for = |what: &str, done: &dyn Fn(&proto::status::Snapshot) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let snap = status.snapshot();
                if done(&snap) {
                    return snap;
                }
                assert!(Instant::now() < deadline, "{what}: {snap:?}");
                thread::sleep(Duration::from_millis(20));
            }
        };
        // What a 0.1.3 client sends: its hello with protocol 5.
        let mut old = TcpStream::connect(addr).unwrap();
        let mut hello = b"FLOE".to_vec();
        hello.extend_from_slice(&5u16.to_be_bytes());
        hello.extend_from_slice(&[0; 32]);
        io::Write::write_all(&mut old, &hello).unwrap();
        let snap = wait_for("the mismatch", &|s| s.mismatch.is_some());
        let m = snap.mismatch.unwrap();
        assert_eq!((m.peer.as_str(), m.theirs), ("127.0.0.1", 5));
        assert!(!m.newer());
        assert_eq!(snap.state, proto::status::LinkState::Waiting);

        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut client = Conn::client(stream, SECRET, None).unwrap();
        client
            .send(&Msg::Hello {
                version: PROTOCOL_VERSION,
                screen_w: 100,
                screen_h: 100,
                name: "laptop".into(),
                scale_pct: 100,
                monitors: Vec::new(),
                app: "0.9.9".into(),
                helper: false,
            })
            .unwrap();
        match client.recv().unwrap() {
            Msg::Welcome { app, .. } => assert_eq!(app, proto::APP_VERSION),
            other => panic!("expected Welcome, got {other:?}"),
        }
        let snap = wait_for("the client's version", &|s| !s.peer_apps.is_empty());
        assert_eq!(
            snap.peer_apps,
            [("laptop".to_string(), "0.9.9".to_string())]
        );
        assert_eq!(snap.mismatch, None);
        status.request_quit();
        server.join().unwrap().unwrap();
    }

    #[test]
    fn a_client_named_in_hangul_is_placed_by_its_name() {
        let stopped = Arc::new(AtomicU32::new(0));
        let name = "가나다라마바사아자차카타";
        let cfg = config(vec![Placement {
            name: Some(name.into()),
            ..Placement::unnamed(Side::Right)
        }]);
        let (addr, watch) = start(cfg, fake_capture(stopped.clone()), no_clipboard);
        let mut client = hello(addr, name, 100, 100);
        assert_eq!(next(&mut client), Msg::Enter { x: 0, y: 7 });
        // Told of the cursor just after the client is.
        wait_for("the cursor on it", || {
            watch.get().cursor == Cursor::Client(name.into())
        });
        let s = watch.get();
        assert_eq!(s.clients.len(), 1);
        assert_eq!(s.clients[0].name, name);
        assert!(s.clients[0].placed);
        client.send(&Msg::Bye).unwrap();
        wait_for("the capture to stop", || {
            stopped.load(Ordering::Acquire) == 1
        });
    }

    #[test]
    fn the_same_name_again_closes_the_older_connection() {
        let stopped = Arc::new(AtomicU32::new(0));
        let cfg = config(vec![Placement {
            name: Some("laptop".into()),
            ..Placement::unnamed(Side::Right)
        }]);
        let (addr, watch) = start(cfg, fake_capture(stopped.clone()), no_clipboard);
        let mut first = hello(addr, "laptop", 100, 100);
        assert_eq!(next(&mut first), Msg::Enter { x: 0, y: 7 });
        let mut second = hello(addr, "LAPTOP", 200, 100);
        assert!(
            (0..10).any(|_| first.recv().is_err()),
            "the older connection is still open"
        );
        wait_for("one client", || {
            let s = watch.get();
            s.clients.len() == 1 && s.clients[0].w == 200
        });
        // The capture keeps running for the new connection.
        assert_eq!(stopped.load(Ordering::Acquire), 0);
        second.send(&Msg::Bye).unwrap();
        wait_for("the capture to stop", || {
            stopped.load(Ordering::Acquire) == 1
        });
    }

    #[test]
    fn the_cursor_stays_on_a_client_that_connects_again_under_its_name() {
        let (script, inputs) = mpsc::channel();
        let stopped = Arc::new(AtomicU32::new(0));
        let cfg = config(vec![Placement {
            name: Some("a".into()),
            ..Placement::unnamed(Side::Right)
        }]);
        let (addr, watch) = start(cfg, scripted(stopped.clone(), inputs), no_clipboard);
        let mut first = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut first_motion = punch(&first, addr);
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next(&mut first), Msg::Enter { x: 0, y: 300 });
        script.send(Input::Raw(100, 5)).unwrap();
        let (m, _) = first_motion.recv().expect("no motion");
        assert_eq!((m.x, m.y), (100, 305));

        // The same client again (started again): the older connection
        // closes, and the cursor goes on there, not home.
        let mut second = hello(addr, "a", 1920, 1080);
        assert!(
            (0..10).any(|_| first.recv().is_err()),
            "the older connection is still open"
        );
        let mut second_motion = punch(&second, addr);
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Raw(1, 0)).unwrap();
        assert_eq!(next(&mut second), Msg::Enter { x: 100, y: 305 });
        let (m, _) = second_motion.recv().expect("no motion");
        assert_eq!((m.x, m.y), (101, 305));
        assert_eq!(watch.get().cursor, Cursor::Client("a".into()));

        // Gone without another connection in its place: the cursor comes home.
        drop(second);
        wait_for("the cursor home", || watch.get().cursor == Cursor::Server);
    }

    /// The next message on `c` other than a ping, which is answered, or
    /// `DragExits`, within 5 seconds.
    fn answered(c: &mut Conn) -> Msg {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match c.recv().unwrap() {
                Msg::Ping { t_us } => c.send(&Msg::Pong { t_us }).unwrap(),
                Msg::DragExits { .. } => {}
                m => return m,
            }
        }
        panic!("only pings for 5 seconds");
    }

    /// Nothing but pings, which are answered, and `DragExits` comes on `c`
    /// for `ms` milliseconds: known by what comes before the answers to its
    /// own pings. A read that times out may lose what came (see
    /// [`proto::ConnReader::set_read_timeout`]).
    fn quiet(c: &mut Conn, ms: u64) {
        let until = Instant::now() + Duration::from_millis(ms);
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        for n in 1.. {
            let over = Instant::now() >= until;
            c.send(&Msg::Ping { t_us: n }).unwrap();
            loop {
                match c.recv() {
                    Ok(Msg::Pong { t_us }) if t_us == n => break,
                    Ok(Msg::Ping { t_us }) => c.send(&Msg::Pong { t_us }).unwrap(),
                    Ok(Msg::DragExits { .. }) => {}
                    Ok(m) => panic!("unexpected {m:?}"),
                    Err(e) => panic!("connection lost: {e}"),
                }
            }
            if over {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// One client, "a", on the right of the server, with a scripted
    /// capture.
    fn placed_a() -> (mpsc::Sender<Input>, SocketAddr, Running) {
        placed("a")
    }

    /// [`placed_a`] for a client of another name.
    fn placed(name: &str) -> (mpsc::Sender<Input>, SocketAddr, Running) {
        let (script, inputs) = mpsc::channel();
        let cfg = config(vec![Placement {
            name: Some(name.into()),
            ..Placement::unnamed(Side::Right)
        }]);
        let (addr, server) = start(cfg, scripted(Arc::default(), inputs), no_clipboard);
        (script, addr, server)
    }

    /// The hub reads a `Turn` on a thread of its own: the next input waits
    /// for it.
    fn turn(c: &mut Conn, mine: bool) {
        c.send(&Msg::Turn { mine }).unwrap();
        thread::sleep(Duration::from_millis(200));
    }

    /// A test run again in a process of its own whose standard error takes no
    /// more text, as a terminal stopped with Ctrl-S: the other tests write
    /// to theirs.
    #[cfg(unix)]
    pub(super) mod stuck_stderr {
        use std::io::Write;
        use std::os::fd::AsFd;
        use std::process::{Command, Stdio, exit};
        use std::thread;
        use std::time::{Duration, Instant};

        const INNER: &str = "FLOE_TEST_STUCK_STDERR";

        /// Runs the test `name` again so, and fails unless it calls [`end`]
        /// with `true`. `false` in the process run: the test goes on there.
        pub fn again(name: &str) -> bool {
            if std::env::var_os(INNER).is_some() {
                return false;
            }
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", name, "--include-ignored", "--nocapture"])
                .env(INNER, "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let until = Instant::now() + Duration::from_secs(30);
            let status = loop {
                match child.try_wait().unwrap() {
                    Some(s) => break Some(s),
                    None if Instant::now() > until => break None,
                    None => thread::sleep(Duration::from_millis(20)),
                }
            };
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            assert!(
                status.is_some_and(|s| s.success()),
                "{status:?} (none: did not end)\n{}",
                String::from_utf8_lossy(&out.stdout)
            );
            true
        }

        /// Fills the pipe the standard error goes to, which nobody reads.
        pub fn stick() {
            let fd = std::io::stderr().as_fd().try_clone_to_owned().unwrap();
            thread::spawn(move || std::fs::File::from(fd).write_all(&[b'x'; 1 << 20]));
            thread::sleep(Duration::from_millis(300));
        }

        /// Ends the process, saying `what` and whether it is as it should be.
        pub fn end(ok: bool, what: &str) -> ! {
            println!("{what}");
            exit(if ok { 0 } else { 3 })
        }
    }

    #[cfg(unix)]
    #[test]
    fn input_goes_to_the_client_while_the_log_cannot_be_written() {
        if stuck_stderr::again("tests::input_goes_to_the_client_while_the_log_cannot_be_written") {
            return;
        }
        proto::log::start();
        let (script, addr, watch) = placed_a();
        let mut a = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        stuck_stderr::stick();
        let started = Instant::now();
        script.send(Input::Local(1919, 300)).unwrap();
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        let got: Vec<Msg> = (0..3).map(|_| next(&mut a)).collect();
        let took = started.elapsed();
        assert!(matches!(got[0], Msg::Enter { .. }), "{got:?}");
        // As the program ends: its last lines wait no longer than that.
        let ending = Instant::now();
        let written = proto::log::flush(proto::log::FLUSH_WAIT);
        let ended = ending.elapsed();
        stuck_stderr::end(
            took < Duration::from_secs(1) && !written && ended < Duration::from_secs(2),
            &format!("{got:?} after {took:?}; log written: {written}, given up after {ended:?}"),
        );
    }

    #[test]
    fn a_thread_is_asked_to_stop_until_it_hears_it_or_is_over() {
        let (asked, soon) = (AtomicU32::new(0), Duration::from_secs(10));
        let ask_on = |n| {
            asked.store(0, Ordering::Relaxed);
            let asked = &asked;
            move || asked.fetch_add(1, Ordering::Relaxed) + 1 == n
        };
        assert!(ask_until(ask_on(3), || false, soon));
        assert_eq!(asked.load(Ordering::Relaxed), 3);
        let over = ask_on(u32::MAX);
        assert!(ask_until(over, || asked.load(Ordering::Relaxed) == 4, soon));
        // Neither: not waited for past the limit.
        assert!(!ask_until(|| false, || false, Duration::from_millis(30)));
    }

    #[test]
    fn a_quit_ends_the_wait_for_ports_in_use() {
        let (_held, udp) = loopback_ports();
        let addr = udp.local_addr().unwrap();
        let status = Status::new();
        let (tx, ended) = mpsc::channel();
        thread::scope(|s| {
            s.spawn(|| tx.send(bind_ports(addr, &status).map(|p| p.is_none())));
            // Waiting, as the ports may come free.
            assert!(ended.recv_timeout(Duration::from_millis(400)).is_err());
            status.request_quit();
            assert!(ended.recv_timeout(Duration::from_secs(5)).unwrap().unwrap());
        });
    }

    #[test]
    fn a_port_the_system_forbids_is_named_and_told_at_once() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        // What SELinux answers the bind of a confined user.
        let no = || io::Error::from(io::ErrorKind::PermissionDenied);
        let started = Instant::now();
        let status = Status::new();
        let e = bind_ports_by(addr, &status, |_| Err(no()), UdpSocket::bind).unwrap_err();
        let said = e.to_string();
        assert!(
            said.starts_with("cannot receive on 127.0.0.1:0 (TCP): "),
            "{said}"
        );
        assert!(said.contains("does not let this account"), "{said}");
        let s = status.snapshot();
        assert_eq!((s.failure, s.error), (Failure::PortForbidden, said));
        // TCP may be let and UDP not: the port TCP got is the one named.
        let status = Status::new();
        let e = bind_ports_by(addr, &status, TcpListener::bind, |_| Err(no())).unwrap_err();
        assert!(
            matches!(&e, ServerError::Port { addr, udp: true, .. } if addr.port() != 0),
            "{e:?}"
        );
        assert!(e.to_string().contains(" (UDP): "), "{e}");
        assert_eq!(status.snapshot().failure, Failure::PortForbidden);
        // Another failure is not taken for one: its words are the system's.
        let status = Status::new();
        let gone = |_| Err(io::ErrorKind::AddrNotAvailable.into());
        let e = bind_ports_by(addr, &status, gone, UdpSocket::bind).unwrap_err();
        assert!(!e.to_string().contains("this account"), "{e}");
        assert_eq!(status.snapshot().failure, Failure::Other);
        assert!(started.elapsed() < BIND_WAIT / 2, "waited for none of them");
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_fails_to_start_ends_its_hub() {
        use std::os::fd::OwnedFd;
        let (listener, _udp) = loopback_ports();
        // No socket: setting its timeout fails, with the hub running.
        let udp = UdpSocket::from(OwnedFd::from(std::fs::File::open("/dev/null").unwrap()));
        // Goes with the hub.
        let (held, hub) = mpsc::channel::<()>();
        let r = serve(
            listener,
            udp,
            &single(),
            Arc::default(),
            Arc::default(),
            move |_| {
                let _ = &held;
                Err(ServerError::Unsupported)
            },
            no_clipboard,
        );
        assert!(matches!(r, Err(ServerError::Io(_))), "{r:?}");
        assert_eq!(
            hub.recv_timeout(Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn a_client_keeps_both_connections_and_its_input_goes_to_the_one_with_the_turn() {
        let (script, addr, watch) = placed_a();
        let mut user = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        // Its input helper, under the same name: both stay, shown as one
        // client of the user's Floe's screen.
        let mut helper = hello_as(addr, "a", 1920, 1200, true).0;
        thread::sleep(Duration::from_millis(200));
        let s = watch.get();
        assert_eq!(s.clients.len(), 1, "{:?}", s.clients);
        assert_eq!((s.clients[0].w, s.clients[0].h), (1920, 1080));
        let user_motion = punch(&user, addr);
        let helper_motion = punch(&helper, addr);
        thread::sleep(Duration::from_millis(200));
        // The next position other than the last one, past its re-sends
        // (`RESEND_AFTER`).
        let pos = |(rx, last): &mut (MotionReceiver, Option<(i32, i32)>)| {
            for _ in 0..RESEND_AFTER.len() + 2 {
                let (m, _) = rx.recv().expect("no motion");
                if last.replace((m.x, m.y)) != Some((m.x, m.y)) {
                    return (m.x, m.y);
                }
            }
            panic!("the same position again and again");
        };
        let (mut user_motion, mut helper_motion) = ((user_motion, None), (helper_motion, None));

        // Neither said whose turn it is: the user's Floe has it.
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(answered(&mut user), Msg::Enter { x: 0, y: 300 });
        script.send(Input::Raw(100, 5)).unwrap();
        assert_eq!(pos(&mut user_motion), (100, 305));
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        assert_eq!(
            answered(&mut user),
            Msg::Key {
                code: 30,
                down: true
            }
        );
        quiet(&mut helper, 100);

        // The helper takes the turn: the user's Floe lets go of the held A
        // and hears the input goes elsewhere; the helper is entered where
        // the cursor is, and gets the motion and the keys from now on.
        turn(&mut helper, true);
        script.send(Input::Raw(1, 0)).unwrap();
        assert_eq!(
            answered(&mut user),
            Msg::Key {
                code: 30,
                down: false
            }
        );
        assert_eq!(answered(&mut user), Msg::Turn { mine: false });
        assert_eq!(answered(&mut helper), Msg::Enter { x: 100, y: 305 });
        assert_eq!(pos(&mut helper_motion), (101, 305));
        assert_eq!(watch.get().cursor, Cursor::Client("a".into()));
        // The release of the A held before goes nowhere.
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        script.send(Input::Key(0x42, 0x30, true)).unwrap();
        assert_eq!(
            answered(&mut helper),
            Msg::Key {
                code: 48,
                down: true
            }
        );
        quiet(&mut user, 200);

        // The user's Floe says the turn is not its own, then the helper
        // lets go of it too: the helper is the one leaving, and the input
        // goes back to the user's Floe at once, before it says it has it.
        turn(&mut user, false);
        turn(&mut helper, false);
        script.send(Input::Raw(1, 0)).unwrap();
        assert_eq!(
            answered(&mut helper),
            Msg::Key {
                code: 48,
                down: false
            }
        );
        assert_eq!(answered(&mut helper), Msg::Turn { mine: false });
        assert_eq!(answered(&mut user), Msg::Enter { x: 101, y: 305 });
        assert_eq!(pos(&mut user_motion), (102, 305));
        // Then the user's Floe says it has it: it keeps it.
        turn(&mut user, true);
        script.send(Input::Raw(1, 0)).unwrap();
        assert_eq!(pos(&mut user_motion), (103, 305));
        quiet(&mut helper, 100);
        // Both said they have it: the one that said so last does.
        turn(&mut helper, true);
        script.send(Input::Raw(1, 0)).unwrap();
        assert_eq!(answered(&mut user), Msg::Turn { mine: false });
        assert_eq!(answered(&mut helper), Msg::Enter { x: 103, y: 305 });
        turn(&mut user, true);
        script.send(Input::Raw(1, 0)).unwrap();
        assert_eq!(answered(&mut helper), Msg::Turn { mine: false });
        assert_eq!(answered(&mut user), Msg::Enter { x: 104, y: 305 });

        // Leaving the screen, the connection with the turn gets the Leave.
        script.send(Input::Raw(-2000, 0)).unwrap();
        assert_eq!(answered(&mut user), Msg::Leave);
        wait_for("the cursor home", || watch.get().cursor == Cursor::Server);
        quiet(&mut helper, 100);
    }

    /// Client "a"'s two connections, its user's Floe's and its input
    /// helper's, each answered on a thread of its own.
    struct Pair {
        user: Got,
        user_say: Arc<Mutex<ConnWriter>>,
        helper: Got,
        helper_say: Arc<Mutex<ConnWriter>>,
        _sockets: [UdpSocket; 2],
    }

    /// [`Pair`] with keepalives whose `x` are `user` and `helper`.
    fn pair(addr: SocketAddr, watch: &Running, user: i32, helper: i32) -> Pair {
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let h = hello_as(addr, "a", 1920, 1080, true).0;
        let sockets = [punch_with(&u, addr, user), punch_with(&h, addr, helper)];
        let ((user, user_say), (helper, helper_say)) = (answering(u), answering(h));
        // As a helper does once a probe came; the socket is not read here.
        lock(&helper_say).send(&note(HelperNote::Hears)).unwrap();
        thread::sleep(Duration::from_millis(200));
        Pair {
            user,
            user_say,
            helper,
            helper_say,
            _sockets: sockets,
        }
    }

    /// [`pair`] of sides that say what was in front there: the user's own.
    fn pair_own(addr: SocketAddr, watch: &Running) -> Pair {
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let h = hello_as(addr, "a", 1920, 1080, true).0;
        let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
        let sockets = [&u, &h].map(|c| punch_with(c, addr, takes));
        let ((user, user_say), (helper, helper_say)) = (answering_own(u), answering(h));
        lock(&helper_say).send(&note(HelperNote::Hears)).unwrap();
        thread::sleep(Duration::from_millis(200));
        Pair {
            user,
            user_say,
            helper,
            helper_say,
            _sockets: sockets,
        }
    }

    fn says(to: &Arc<Mutex<ConnWriter>>, m: Msg) {
        lock(to).send(&m).unwrap();
        thread::sleep(Duration::from_millis(200));
    }

    /// For how long the window in front there is, and only the user's own.
    fn front_told(n: u32, own_ms: u32) -> Msg {
        note(HelperNote::Front {
            n,
            own_ms,
            only_ms: own_ms,
        })
    }

    fn note(n: HelperNote) -> Msg {
        Msg::Helper(n)
    }

    fn key(code: u32, down: bool) -> Msg {
        Msg::Key { code, down }
    }

    fn holds(code: u32, down: bool) -> Msg {
        note(HelperNote::HoldsKey { code, down })
    }

    fn holds_left(down: bool) -> Msg {
        note(HelperNote::HoldsButton {
            button: BUTTON_LEFT,
            down,
        })
    }

    fn left(down: bool) -> Msg {
        Msg::Button {
            button: BUTTON_LEFT,
            down,
        }
    }

    /// What of the input, and of who has it, came within `ms`.
    fn input_of(got: &Got, ms: u64) -> Vec<Msg> {
        thread::sleep(Duration::from_millis(ms));
        got.try_iter()
            .filter_map(|(_, m)| m.ok())
            .filter(of_input)
            .collect()
    }

    /// [`input_of`] up to `last`, however long that takes to come, and
    /// within `ms` after it.
    fn input_until(got: &Got, last: &Msg, ms: u64) -> Vec<Msg> {
        let mut all = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while all.last() != Some(last) {
            let left = deadline.saturating_duration_since(Instant::now());
            match got.recv_timeout(left) {
                Ok((_, Ok(m))) => all.extend(Some(m).filter(of_input)),
                Ok((_, Err(e))) => panic!("the connection ended after {all:?}: {e}"),
                Err(_) => panic!("no {last:?} in 10 s, but {all:?}"),
            }
        }
        all.extend(input_of(got, ms));
        all
    }

    fn of_input(m: &Msg) -> bool {
        !matches!(
            m,
            Msg::DragExits { .. }
                | Msg::DragFiles { .. }
                | Msg::Helper(HelperNote::Rate { .. } | HelperNote::Here | HelperNote::Away)
        )
    }

    /// Both of `p` are told the helper takes the input, and it says it can.
    fn helped(p: &Pair) {
        assert_eq!(next_got(&p.user), note(HelperNote::On));
        assert_eq!(next_got(&p.helper), note(HelperNote::On));
        assert_eq!(next_got(&p.helper), Msg::Leave);
        says(&p.helper_say, Msg::Turn { mine: true });
    }

    #[test]
    fn a_helper_that_takes_the_input_keeps_it_whatever_window_is_in_front() {
        let (script, addr, watch) = placed_a();
        let p = pair(addr, &watch, KEEPALIVE_HELPER, KEEPALIVE_HELPER);
        helped(&p);
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&p.helper), Msg::Enter { x: 0, y: 300 });
        // The user's Floe hears where the cursor is, and gets no input.
        assert_eq!(next_got(&p.user), note(HelperNote::Here));
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        assert_eq!(next_got(&p.helper), key(30, true));
        // An administrator's window comes and goes: nothing is handed over,
        // and the key held stays down.
        for mine in [false, true, false, true] {
            says(&p.user_say, Msg::Turn { mine });
            script.send(Input::Raw(1, 0)).unwrap();
        }
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        assert_eq!(next_got(&p.helper), key(30, false));
        script.send(Input::Raw(-3000, 0)).unwrap();
        assert_eq!(next_got(&p.helper), Msg::Leave);
        assert_eq!(next_got(&p.user), note(HelperNote::Away));
        none_within(&p.user, 100, |m| {
            !matches!(m, Msg::Helper(HelperNote::Rate { .. }))
        });
    }

    #[test]
    fn a_users_floe_is_told_the_rate_of_the_motion_that_goes_to_its_helper() {
        let (script, addr, watch) = placed_a();
        let p = pair(addr, &watch, KEEPALIVE_HELPER, KEEPALIVE_HELPER);
        helped(&p);
        script.send(Input::Local(1919, 300)).unwrap();
        let rate = |got: &Got, script: &mpsc::Sender<Input>, moving: bool| {
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                if moving {
                    script.send(Input::Raw(1, 0)).unwrap();
                }
                thread::sleep(Duration::from_millis(5));
                for (_, m) in got.try_iter() {
                    if let Ok(Msg::Helper(HelperNote::Rate { hz, live })) = m
                        && live == moving
                    {
                        return hz;
                    }
                }
            }
            panic!("no rate told, moving: {moving}");
        };
        let live = rate(&p.user, &script, true);
        assert!((1..=1000).contains(&live), "{live}");
        assert!(rate(&p.user, &script, false) > 0);
        none_within(&p.helper, 50, |m| matches!(m, Msg::Helper(_)));
    }

    #[test]
    fn a_helper_gone_leaves_the_input_to_the_users_floe_and_a_new_one_takes_it() {
        let (script, addr, watch) = placed_a();
        let p = pair(addr, &watch, KEEPALIVE_HELPER, KEEPALIVE_HELPER);
        helped(&p);
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&p.user), note(HelperNote::Here));
        ends(&p.helper_say);
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        // It takes the input as one alone does, whatever is in front.
        assert_eq!(next_got(&p.user), note(HelperNote::Off));
        assert_eq!(next_got(&p.user), Msg::Enter { x: 0, y: 300 });
        assert_eq!(next_got(&p.user), key(30, true));

        // The helper is started again: the user's Floe has the input until
        // the new one takes the message and says it can inject.
        let h = hello_as(addr, "a", 1920, 1080, true).0;
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        assert_eq!(next_got(&p.user), key(30, false));
        let _socket = punch_with(&h, addr, KEEPALIVE_HELPER);
        let (helper, helper_say) = answering(h);
        lock(&helper_say).send(&note(HelperNote::Hears)).unwrap();
        assert_eq!(next_got(&helper), note(HelperNote::On));
        assert_eq!(next_got(&helper), Msg::Leave);
        assert_eq!(next_got(&p.user), note(HelperNote::On));
        script.send(Input::Key(0x42, 0x30, true)).unwrap();
        assert_eq!(next_got(&p.user), key(48, true));
        // Until the release before is known to have gone in.
        thread::sleep(PING_QUICK * 3);
        says(&helper_say, Msg::Turn { mine: true });
        script.send(Input::Raw(1, 0)).unwrap();
        // The key held goes along, let go of nowhere.
        assert_eq!(next_got(&p.user), note(HelperNote::Kept));
        assert_eq!(next_got(&p.user), note(HelperNote::Here));
        assert_eq!(next_got(&helper), note(HelperNote::Here));
        assert_eq!(next_got(&helper), Msg::Enter { x: 0, y: 300 });
        assert_eq!(next_got(&helper), holds(48, true));
        script.send(Input::Key(0x42, 0x30, false)).unwrap();
        assert_eq!(next_got(&helper), key(48, false));
    }

    #[test]
    fn without_both_sides_taking_part_the_two_take_turns_as_before() {
        for (u, h) in [
            (0, 0),
            (KEEPALIVE_HELPER, 0),
            (0, KEEPALIVE_HELPER),
            (KEEPALIVE_FRACTIONS, KEEPALIVE_FRACTIONS),
        ] {
            let (script, addr, watch) = placed_a();
            let p = pair(addr, &watch, u, h);
            script.send(Input::Local(1919, 300)).unwrap();
            assert_eq!(next_got(&p.user), Msg::Enter { x: 0, y: 300 }, "{u} {h}");
            says(&p.user_say, Msg::Turn { mine: false });
            says(&p.helper_say, Msg::Turn { mine: true });
            script.send(Input::Key(0x41, 0x1E, true)).unwrap();
            assert_eq!(next_got(&p.user), Msg::Turn { mine: false });
            assert_eq!(next_got(&p.helper), Msg::Enter { x: 0, y: 300 });
            assert_eq!(next_got(&p.helper), key(30, true));
            says(&p.helper_say, Msg::Turn { mine: false });
            says(&p.user_say, Msg::Turn { mine: true });
            script.send(Input::Raw(1, 0)).unwrap();
            assert_eq!(next_got(&p.helper), key(30, false));
            assert_eq!(next_got(&p.helper), Msg::Turn { mine: false });
            assert_eq!(next_got(&p.user), Msg::Enter { x: 0, y: 300 });
            let told = |m: &Msg| matches!(m, Msg::Helper(_));
            none_within(&p.user, 50, told);
            none_within(&p.helper, 50, told);
        }
    }

    #[test]
    fn every_key_goes_to_one_connection_while_the_helper_takes_the_input_over() {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        script.send(Input::Local(1919, 300)).unwrap();
        let ended = Arc::new(AtomicBool::new(false));
        let typing = {
            let (script, ended) = (script.clone(), ended.clone());
            thread::spawn(move || {
                let mut n = 0;
                while !ended.load(Ordering::Acquire) {
                    for down in [true, false] {
                        script.send(Input::Key(0x41, 0x1E, down)).unwrap();
                    }
                    n += 1;
                    thread::sleep(Duration::from_millis(1));
                }
                n
            })
        };
        // The one side takes part, then the other; the helper says it can;
        // windows come and go.
        h.send(&note(HelperNote::Hears)).unwrap();
        let mut sockets = Vec::new();
        for c in [&u, &h] {
            sockets.push(punch_with(c, addr, KEEPALIVE_HELPER));
            thread::sleep(Duration::from_millis(50));
        }
        let ((user, user_say), (helper, helper_say)) = (answering(u), answering(h));
        for (to, mine) in [
            (&helper_say, true),
            (&user_say, false),
            (&helper_say, false),
            (&helper_say, true),
            (&user_say, true),
        ] {
            lock(to).send(&Msg::Turn { mine }).unwrap();
            thread::sleep(Duration::from_millis(50));
        }
        ended.store(true, Ordering::Release);
        let typed = typing.join().unwrap();
        thread::sleep(Duration::from_millis(300));
        let tally = |got: &Got| {
            let (mut downs, mut held) = (0, 0);
            for (_, m) in got.try_iter() {
                match m {
                    Ok(Msg::Key { down, .. }) => {
                        downs += i32::from(down);
                        held += if down { 1 } else { -1 };
                    }
                    // Down as the input went over: it goes along.
                    Ok(Msg::Helper(HelperNote::Kept)) => held = 0,
                    Ok(Msg::Helper(HelperNote::HoldsKey { down: true, .. })) => held += 1,
                    _ => {}
                }
                assert!((0..=1).contains(&held), "pressed twice or let go of twice");
            }
            assert_eq!(held, 0, "left down");
            downs
        };
        let (to_user, to_helper) = (tally(&user), tally(&helper));
        assert_eq!(to_user + to_helper, typed, "{to_user} and {to_helper}");
        assert!(to_user > 0 && to_helper > 0, "{to_user} and {to_helper}");
    }

    /// "a" of `two` with an input helper that takes the input.
    fn helper_of_a(two: &Two) -> (Got, Arc<Mutex<ConnWriter>>, UdpSocket) {
        let h = hello_as(two.addr, "a", 1920, 1080, true).0;
        let socket = punch_with(&h, two.addr, KEEPALIVE_HELPER);
        let (got, say) = answering(h);
        lock(&say).send(&note(HelperNote::Hears)).unwrap();
        wait_got(&got, 5, |m| (m == note(HelperNote::On)).then_some(()));
        assert_eq!(next_got(&got), Msg::Leave);
        says(&say, Msg::Turn { mine: true });
        (got, say, socket)
    }

    #[test]
    fn a_drag_onto_a_helped_client_goes_to_its_users_floe_until_it_is_over_there() {
        let two = two_clients("helped-drag", false, true);
        let (helper, _say, _socket) = helper_of_a(&two);
        let is_input = |m: &Msg| {
            matches!(
                m,
                Msg::Enter { .. } | Msg::Key { .. } | Msg::Button { .. } | Msg::DragFiles { .. }
            )
        };
        let id = two.drag_onto_a("one.txt");
        let left = |down| Msg::Button {
            button: BUTTON_LEFT,
            down,
        };
        assert_eq!(next_got(&two.a), left(true));
        // Whatever comes meanwhile stays with the drag.
        two.script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        two.script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        assert_eq!(next_got(&two.a), key(30, true));
        assert_eq!(next_got(&two.a), key(30, false));
        assert_eq!(next_got(&two.a), left(false));
        two.script.send(Input::Raw(1, 0)).unwrap();
        none_within(&helper, 200, is_input);

        // Dropped: the input goes back to the helper, once.
        two.say_a(Msg::DragLanded {
            transfer_id: id,
            taken: true,
        });
        two.say_a(note(HelperNote::DragDone(1)));
        thread::sleep(Duration::from_millis(200));
        two.script.send(Input::Key(0x42, 0x30, true)).unwrap();
        wait_got(&helper, 5, |m| (m == note(HelperNote::Here)).then_some(()));
        assert!(matches!(next_got(&helper), Msg::Enter { .. }));
        // It looks whether Windows heard of what was let go of there.
        let let_go = |press: Press| press.note(false);
        assert_eq!(next_got(&helper), let_go(Press::Button(BUTTON_LEFT)));
        assert_eq!(next_got(&helper), let_go(Press::Key(30)));
        assert_eq!(next_got(&helper), key(48, true));
        // Once: it is no drag any more.
        two.script.send(Input::Key(0x42, 0x30, false)).unwrap();
        assert_eq!(next_got(&helper), key(48, false));
        assert_eq!(next_got(&two.a), note(HelperNote::Kept));
        assert_eq!(next_got(&two.a), note(HelperNote::Here));
        none_within(&two.a, 100, is_input);
    }

    /// Windows may have dropped what the user's Floe let go of in a drag: the
    /// helper is told of it also where the drag is over before that is known to
    /// have gone in, and where the user's Floe is gone then.
    #[test]
    fn what_was_let_go_of_in_a_drag_is_told_to_the_helper_however_the_drag_ends() {
        for gone in [false, true] {
            let two = two_clients(&format!("helped-drag-end-{gone}"), false, true);
            let (helper, _say, _socket) = helper_of_a(&two);
            two.drag_onto_a("one.txt");
            // The release is there, and the answers to the pings behind it
            // come after the word that the drag is over.
            let gate = lock(&two.a_gate);
            two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
            thread::sleep(Duration::from_millis(100));
            if !gone {
                two.say_a(note(HelperNote::DragDone(1)));
                thread::sleep(Duration::from_millis(50));
            }
            drop(gate);
            thread::sleep(2 * PING_QUICK);
            if gone {
                two.say_a(Msg::Bye);
                wait_for("the end of a", || two.a.try_iter().any(|(_, m)| m.is_err()));
            }
            two.script.send(Input::Key(0x42, 0x30, true)).unwrap();
            let mut told = false;
            wait_got(&helper, 5, |m| {
                told |= m == Press::Button(BUTTON_LEFT).note(false);
                (m == key(48, true)).then_some(())
            });
            assert!(told, "gone {gone}: the button may be down there still");
        }
    }

    /// The helper hangs as it is told that the button of a drag is up, and
    /// another drag begins before it gets on: it hears that the button is down
    /// again before it looks. Else it lets go of it, and the files are dropped.
    #[test]
    fn a_button_pressed_anew_is_told_to_a_helper_that_is_yet_to_look_whether_it_is_up() {
        let told = |hangs: bool, n: usize| {
            let two = two_clients(&format!("helped-drag-anew-{hangs}-{n}"), false, true);
            let h = hello_as(two.addr, "a", 1920, 1080, true).0;
            let _socket = punch_with(&h, two.addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
            let gate = Arc::default();
            let (helper, say) = answering_held(h, &gate, false);
            lock(&say).send(&note(HelperNote::Hears)).unwrap();
            wait_got(&helper, 5, |m| (m == note(HelperNote::On)).then_some(()));
            says(&say, Msg::Turn { mine: true });
            let id = two.drag_onto_a("one.txt");
            two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
            thread::sleep(2 * PING_QUICK);
            let held = hangs.then(|| lock(&gate));
            two.say_a(Msg::DragLanded {
                transfer_id: id,
                taken: true,
            });
            two.say_a(note(HelperNote::DragDone(1)));
            thread::sleep(Duration::from_millis(50));
            two.script.send(Input::Raw(1, 0)).unwrap();
            thread::sleep(if hangs { Duration::ZERO } else { 2 * LOOKED });
            two.script.send(Input::Raw(-5000, 0)).unwrap();
            two.drag_onto_a("two.txt");
            wait_got(&two.a, 5, |m| (m == left(true)).then_some(()));
            drop(held);
            let told = all_within(&helper, 300)
                .into_iter()
                .filter_map(|m| match m {
                    Msg::Helper(HelperNote::HoldsButton { button, down }) => Some((button, down)),
                    _ => None,
                });
            told.collect::<Vec<_>>()
        };
        let (up, down) = ((BUTTON_LEFT, false), (BUTTON_LEFT, true));
        assert_eq!(told(true, 0), [up, down]);
        // It is told all the same where its answer is not there in time.
        let all: Vec<_> = (0..5)
            .map(|n| told(false, n))
            .take_while(|t| *t != [up])
            .collect();
        assert!(
            all.len() < 5 && all.iter().all(|t| *t == [up, down]),
            "{all:?}"
        );
    }

    /// The cursor leaves as Windows may have dropped what the user's Floe let
    /// go of in a drag, or lets go of as it leaves: the helper looks at it then,
    /// not once the cursor is there again.
    #[test]
    fn what_was_let_go_of_in_a_drag_is_told_to_the_helper_as_the_cursor_leaves() {
        for held in [false, true] {
            let two = two_clients(&format!("helped-drag-left-{held}"), false, true);
            let h = hello_as(two.addr, "a", 1920, 1080, true).0;
            let _socket = punch_with(&h, two.addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
            let (helper, say) = answering(h);
            lock(&say).send(&note(HelperNote::Hears)).unwrap();
            wait_got(&helper, 5, |m| (m == note(HelperNote::On)).then_some(()));
            says(&say, Msg::Turn { mine: true });
            two.drag_onto_a("one.txt");
            if !held {
                two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
            }
            let told = |m: &Msg| *m == Press::Button(BUTTON_LEFT).note(false);
            none_within(&helper, 2 * PING_QUICK.as_millis() as u64, |m| {
                tells_input(m)
            });
            two.script.send(Input::Raw(-5000, 0)).unwrap();
            wait_got(&two.a, 5, |m| (m == Msg::Leave).then_some(()));
            wait_got(&helper, 4, |m| {
                assert!(!matches!(m, Msg::Enter { .. }), "held {held}");
                told(&m).then_some(())
            });
            assert_eq!(next_got(&helper), note(HelperNote::Kept));
        }
    }

    /// Files dragged onto a client whose input helper proved itself go to its
    /// user's Floe, whatever the helper says of what is in front there: only
    /// that one drops them. What is typed meanwhile goes there only by the
    /// helper's word, all but Escape, which calls the drag off.
    #[test]
    fn a_drag_goes_to_the_users_floe_of_a_proven_helper_and_keys_only_by_its_word() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Word {
            /// It said that the user's own windows are in front, and its first
            /// keepalive that says so came after that.
            Own,
            /// It said nothing of it yet.
            None,
            /// It did, and its keepalives do not any more.
            Lapsed,
            /// An administrator's window is in front.
            Raised,
        }
        for word in [Word::Own, Word::None, Word::Lapsed, Word::Raised] {
            let two = two_clients(&format!("proven-drag-{word:?}"), false, true);
            let held = Identity::generate().unwrap();
            let mut h = hello_as(two.addr, "a", 1920, 1080, true).0;
            h.send(&h.helper_proof(&held, "a")).unwrap();
            assert!(told_proven(&mut h).unwrap());
            if word != Word::None {
                let own = note(HelperNote::Own(word != Word::Raised));
                h.send(&own).unwrap();
            }
            let says_own = Says::new(0);
            let _socket = punch_saying(&h, two.addr, KEEPALIVE_HELPER, says_own.clone());
            let (helper, say) = answering(h);
            lock(&say).send(&note(HelperNote::Hears)).unwrap();
            wait_got(&helper, 5, |m| (m == note(HelperNote::On)).then_some(()));
            says(&say, Msg::Turn { mine: true });
            thread::sleep(Duration::from_millis(300));
            if matches!(word, Word::Own | Word::Lapsed) {
                says_own.store(KEEPALIVE_OWN, Ordering::Release);
            }
            thread::sleep(VOUCH_FIRST);
            if word == Word::Lapsed {
                says_own.store(0, Ordering::Release);
                thread::sleep(VOUCH_IDLE + Duration::from_millis(500));
            }
            let id = two.drag_onto_a("one.txt");
            for (vk, scan) in [(0x41, 0x1E), (0x1B, 0x01), (0x41, 0x1E)] {
                two.script.send(Input::Key(vk, scan, true)).unwrap();
                two.script.send(Input::Key(vk, scan, false)).unwrap();
            }
            two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
            let got = all_within(&two.a, 400);
            let got: Vec<&Msg> = got.iter().filter(|m| Press::of(m).is_some()).collect();
            let button = |down| Msg::Button {
                button: BUTTON_LEFT,
                down,
            };
            let typed = [key(30, true), key(30, false)];
            let typed = if word == Word::Own { &typed[..] } else { &[] };
            let mut want = vec![button(true)];
            want.extend_from_slice(typed);
            want.extend([key(1, true), key(1, false)]);
            want.extend_from_slice(typed);
            want.push(button(false));
            assert_eq!(got, want.iter().collect::<Vec<_>>(), "{word:?}");

            // Dropped: what is typed is the helper's again.
            two.say_a(Msg::DragLanded {
                transfer_id: id,
                taken: true,
            });
            two.say_a(note(HelperNote::DragDone(1)));
            thread::sleep(Duration::from_millis(200));
            two.script.send(Input::Key(0x42, 0x30, true)).unwrap();
            let mut told = false;
            wait_got(&helper, 5, |m| {
                told |= m == Press::Button(BUTTON_LEFT).note(false);
                (m == key(48, true)).then_some(())
            });
            assert!(told, "{word:?}: the button may be down there still");
            let after = all_within(&two.a, 100);
            assert!(!after.iter().any(tells_input), "{word:?}: {after:?}");
        }
    }

    /// With an administrator's window in front Windows drops what the user's
    /// Floe puts in, wherever the cursor is: the button of a drag of files and
    /// where the cursor goes with it held are told to the input helper that
    /// says so too, and it is told to forget of it once that is over. What the
    /// user's Floe gets stays the same.
    #[test]
    fn a_proven_helper_helps_with_a_drag_while_an_administrators_window_is_in_front() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Then {
            /// The user's own windows are in front all the while.
            Own,
            /// The button goes up.
            Up,
            /// The user's own windows get in front, and it goes up then.
            OwnFirst,
            /// The helper is gone, and it goes up then.
            Gone,
            /// A UAC prompt: the user's Floe gives the input away.
            Uac,
        }
        let held_up = |down| Press::Button(BUTTON_LEFT).note(down);
        let button = |down| Msg::Button {
            button: BUTTON_LEFT,
            down,
        };
        let here = [note(HelperNote::Here), note(HelperNote::Kept)];
        let told = |got: &Got| {
            let mut all = all_within(got, 400);
            all.retain(|m| tells_input(m) || here.contains(m));
            all
        };
        for then in [Then::Own, Then::Up, Then::OwnFirst, Then::Gone, Then::Uac] {
            let two = two_clients(&format!("front-drag-{then:?}"), false, true);
            let held = Identity::generate().unwrap();
            let (h, socket, _vouches) = proved_helper(two.addr, &held, then == Then::Own);
            socket
                .set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let mut motion = h.motion_receiver(socket);
            let (helper, say) = answering(h);
            lock(&say).send(&note(HelperNote::Hears)).unwrap();
            wait_got(&helper, 5, |m| (m == note(HelperNote::On)).then_some(()));
            says(&say, Msg::Turn { mine: true });
            thread::sleep(VOUCH_FIRST);
            told(&helper);
            let id = two.drag_onto_a("one.txt");
            assert_eq!(next_got(&two.a), button(true), "{then:?}");
            let (kept, came) = (note(HelperNote::Kept), note(HelperNote::Here));
            if then == Then::Own {
                assert_eq!(told(&helper), [], "{then:?}");
            } else {
                let want = [came.clone(), Msg::Enter { x: 0, y: 300 }, held_up(true)];
                assert_eq!(told(&helper), want, "{then:?}");
            }

            two.script.send(Input::Raw(100, 5)).unwrap();
            let at =
                std::iter::from_fn(|| motion.recv().ok()).any(|(m, _)| (m.x, m.y) == (100, 305));
            assert_eq!(at, then != Then::Own, "{then:?}");
            let up = |user: &[Msg]| {
                two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
                let mut got = all_within(&two.a, 300);
                got.retain(tells_input);
                assert_eq!(got, user, "{then:?}");
            };
            match then {
                Then::Own => {
                    up(&[button(false)]);
                    assert_eq!(told(&helper), [], "{then:?}");
                }
                Then::Up => {
                    up(&[button(false)]);
                    let want = [kept, came, Msg::Enter { x: 100, y: 305 }, held_up(false)];
                    let mut got = told(&helper);
                    // Once more, as the drag has all the files there.
                    if got.len() > want.len() {
                        assert_eq!(got.pop().as_ref(), Some(&want[0]), "{got:?}");
                    }
                    assert_eq!(got, want);
                }
                Then::OwnFirst => {
                    lock(&say).send(&note(HelperNote::Own(true))).unwrap();
                    assert_eq!(told(&helper), [kept], "{then:?}");
                    up(&[button(false)]);
                    assert_eq!(told(&helper), [], "{then:?}");
                }
                Then::Gone => {
                    ends(&say);
                    wait_for("the helper's end", || {
                        helper.try_iter().any(|(_, m)| m.is_err())
                    });
                    wait_got(&two.a, 2, |m| {
                        (m == Msg::DragCancel { transfer_id: id }).then_some(())
                    });
                    up(&[button(false)]);
                }
                Then::Uac => {
                    two.say_a(Msg::Turn { mine: false });
                    assert_eq!(told(&helper), [kept]);
                    // Called off as the button goes up, which both hear of.
                    up(&[button(false)]);
                    let want = [came, Msg::Enter { x: 100, y: 305 }, held_up(false)];
                    let mut got = told(&helper);
                    // Maybe once more, as the user's Floe has got to it.
                    got.dedup();
                    assert_eq!(got, want);
                }
            }
            // Once it is over there the helper hears no more of it.
            if matches!(then, Then::Own | Then::Up | Then::OwnFirst) {
                two.say_a(Msg::DragLanded {
                    transfer_id: id,
                    taken: true,
                });
                two.say_a(note(HelperNote::DragDone(1)));
                thread::sleep(Duration::from_millis(200));
                two.script.send(Input::Key(0x42, 0x30, true)).unwrap();
                wait_got(&helper, 5, |m| (m == key(48, true)).then_some(()));
                two.script.send(Input::Key(0x42, 0x30, false)).unwrap();
                assert_eq!(next_got(&helper), key(48, false), "{then:?}");
            }
        }
    }

    /// An input helper that did not prove itself, as one of 0.4 does not, is
    /// told nothing of a drag whatever it says of what is in front.
    #[test]
    fn a_helper_with_no_proof_is_told_nothing_of_a_drag() {
        let two = two_clients("front-drag-old", false, true);
        let (helper, say, _socket) = helper_of_a(&two);
        lock(&say).send(&note(HelperNote::Own(false))).unwrap();
        thread::sleep(VOUCH_FIRST);
        two.drag_onto_a("one.txt");
        two.script.send(Input::Raw(100, 5)).unwrap();
        two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        none_within(&helper, 500, tells_input);
    }

    /// A program of the client's user in its user's Floe's place has files
    /// dragged to it, and never says that they are there or dropped: with a UAC
    /// prompt in front, what is typed after the button is up is the helper's.
    #[test]
    fn a_drag_that_is_never_over_does_not_keep_the_input_from_the_helper() {
        let two = two_clients("endless-drag", false, true);
        let held = Identity::generate().unwrap();
        let (h, _socket, _says) = proved_helper_at(&two, &held);
        let (helper, say) = answering(h);
        lock(&say).send(&note(HelperNote::Hears)).unwrap();
        wait_got(&helper, 5, |m| (m == note(HelperNote::On)).then_some(()));
        says(&say, Msg::Turn { mine: true });
        thread::sleep(VOUCH_FIRST);
        two.drag_onto_a("one.txt");
        let button = |down| two.script.send(Input::Button(BUTTON_LEFT, down)).unwrap();
        thread::sleep(Duration::from_millis(500));
        two.script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        two.script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        none_within(&helper, 300, |m| !keys_in(m).is_empty());
        button(false);
        let left_up = Press::Button(BUTTON_LEFT).note(false);
        wait_got(&helper, 2, |m| (m == left_up).then_some(()));
        wait_moving(&two.script, &helper, |m| matches!(m, Msg::Enter { .. }));
        two.script.send(Input::Key(0x42, 0x30, true)).unwrap();
        wait_got(&helper, 2, |m| (m == key(48, true)).then_some(()));
        let to_user = all_within(&two.a, 300);
        assert!(!to_user.iter().any(|m| matches!(m, Msg::Key { .. })));
    }

    /// The two sides take turns: the user's Floe has the turn and gets the
    /// input once the helper's word holds, also where the keepalive that says
    /// so comes later, or again after a while.
    #[test]
    fn the_users_floe_gets_its_turn_as_the_helpers_word_comes_late_or_again() {
        let (script, addr, watch, _pins) = placed_a_keeping("word-late");
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_FRACTIONS | KEEPALIVE_STROKES);
        let (user, user_say) = answering(u);
        says(&user_say, Msg::Turn { mine: true });
        let (h, _socket, vouches) = proved_helper(addr, &held, true);
        let (helper, _helper_say) = answering(h);
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        vouches.store(0, Ordering::Release);
        let entered = |m: &Msg| matches!(m, Msg::Enter { .. });
        wait_moving(&script, &helper, entered);
        vouches.store(KEEPALIVE_OWN, Ordering::Release);
        wait_moving(&script, &user, entered);
    }

    #[test]
    fn what_is_held_as_a_drag_ends_stays_down_on_the_side_that_has_the_input() {
        let two = two_clients("helped-drag-held", false, true);
        let (helper, _say, _socket) = helper_of_a(&two);
        two.drag_onto_a("one.txt");
        let ctrl = |down| Input::Key(0xA2, 0x1D, down);
        use proto::BUTTON_RIGHT;
        let right = |down| Msg::Button {
            button: BUTTON_RIGHT,
            down,
        };
        two.script.send(ctrl(true)).unwrap();
        two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        two.script.send(Input::Button(BUTTON_RIGHT, true)).unwrap();
        input_of(&two.a, 200);
        // The drag is over there: the button held keeps the input there
        // until it goes up; the key held goes along.
        two.say_a(note(HelperNote::DragDone(1)));
        thread::sleep(Duration::from_millis(200));
        two.script.send(Input::Raw(1, 0)).unwrap();
        assert_eq!(input_of(&two.a, 200), []);
        assert_eq!(input_of(&helper, 0), []);
        two.script.send(Input::Button(BUTTON_RIGHT, false)).unwrap();
        thread::sleep(PING_QUICK * 3);
        two.script.send(Input::Key(0x43, 0x2E, true)).unwrap();
        two.script.send(Input::Key(0x43, 0x2E, false)).unwrap();
        two.script.send(ctrl(false)).unwrap();
        assert_eq!(
            input_until(&two.a, &note(HelperNote::Kept), 300),
            [right(false), note(HelperNote::Kept)]
        );
        let got = input_until(&helper, &key(29, false), 0);
        assert!(matches!(got[0], Msg::Enter { .. }), "{got:?}");
        assert_eq!(
            got[1..],
            [
                holds(29, true),
                key(46, true),
                key(46, false),
                key(29, false)
            ]
        );
    }

    #[test]
    fn what_a_side_that_died_had_down_is_told_to_the_other_once() {
        // The user's Floe in a drag: its button is let go of, unseen there.
        let two = two_clients("helped-drag-died", false, true);
        let (helper, _say, _socket) = helper_of_a(&two);
        two.drag_onto_a("one.txt");
        input_of(&two.a, 200);
        ends(&two.a_say);
        thread::sleep(Duration::from_millis(300));
        two.script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        let got = input_until(&helper, &key(30, true), 300);
        assert!(got.contains(&holds_left(false)), "{got:?}");
        assert!(!got.contains(&left(false)), "{got:?}");
        assert_eq!(got.last(), Some(&key(30, true)));

        // The helper, with a button and a key down: both are the user's
        // Floe's now, until they go up.
        let (script, addr, watch) = placed_a();
        let p = pair_own(addr, &watch);
        helped(&p);
        script.send(Input::Local(1919, 300)).unwrap();
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
        // However long a busy computer takes over them.
        input_until(&p.helper, &left(true), 100);
        ends(&p.helper_say);
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        let mut got = input_until(&p.user, &key(30, false), 300);
        // That all went in is told too where the server heard so in time.
        got.retain(|m| !matches!(m, Msg::Late { presses, .. } if presses.is_empty()));
        assert_eq!(
            got,
            [
                note(HelperNote::Off),
                Msg::Enter { x: 0, y: 300 },
                holds(30, true),
                holds_left(true),
                left(false),
                key(30, false),
            ]
        );
        // Told once: not again with the next entry.
        script.send(Input::Raw(-3000, 0)).unwrap();
        thread::sleep(Duration::from_millis(100));
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(
            input_until(&p.user, &Msg::Enter { x: 0, y: 300 }, 300),
            [Msg::Leave, Msg::Enter { x: 0, y: 300 }]
        );
    }

    /// What the user's Floe does after the input came to it as the helper's
    /// connection was lost.
    #[derive(Debug, PartialEq)]
    enum User {
        Answers,
        /// It may not have heard that it has what the helper held.
        Silent,
        Gone,
    }

    #[test]
    fn a_helper_that_lost_its_connection_forgets_only_what_the_other_side_has() {
        for does in [User::Answers, User::Silent, User::Gone] {
            let (script, addr, watch) = placed_a();
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let h = hello_as(addr, "a", 1920, 1080, true).0;
            let _sockets = [&u, &h].map(|c| punch_with(c, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE));
            let gate = Arc::default();
            let (_user, user_say) = answering_held(u, &gate, true);
            let (helper, say) = answering(h);
            says(&say, note(HelperNote::Hears));
            says(&say, Msg::Turn { mine: true });
            script.send(Input::Local(1919, 300)).unwrap();
            script.send(Input::Key(0x41, 0x1E, true)).unwrap();
            script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
            input_until(&helper, &left(true), 0);
            let _quiet = (does != User::Answers).then(|| lock(&gate));
            ends(&say);
            thread::sleep(Duration::from_millis(200));
            script.send(Input::Raw(1, 0)).unwrap();
            thread::sleep(Duration::from_millis(500));
            if does == User::Gone {
                ends(&user_say);
            }
            thread::sleep(Duration::from_millis(200));

            let h = hello_as(addr, "a", 1920, 1080, true).0;
            let _socket = punch_with(&h, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
            let (helper, say) = answering(h);
            says(&say, note(HelperNote::Hears));
            says(&say, Msg::Turn { mine: true });
            let mut got = input_of(&helper, 300);
            // The input is not back there while a button is held.
            script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
            for _ in 0..10 {
                script.send(Input::Raw(1, 0)).unwrap();
                thread::sleep(Duration::from_millis(100));
            }
            got.extend(input_of(&helper, 100));
            let kept = got.iter().position(|m| *m == note(HelperNote::Kept));
            let enter = got.iter().position(|m| matches!(m, Msg::Enter { .. }));
            if does == User::Answers {
                assert!(kept.is_some() && enter.is_some(), "{got:?}");
                assert!(kept < enter, "{got:?}");
                assert!(got.contains(&holds(30, true)), "{got:?}");
                let told = got.iter().filter(|m| **m == note(HelperNote::Kept));
                assert_eq!(told.count(), 1, "{got:?}");
            } else {
                assert_eq!(kept, None, "{does:?}: {got:?}");
            }
        }
    }

    /// A key that is up again, pressed after the user's Floe said what is in
    /// front there, goes there with all that was typed or not at all.
    #[test]
    fn a_key_nobody_can_vouch_for_is_not_told_once_it_is_up() {
        let mut p = Pressed {
            session: 1,
            name: "a".into(),
            word: Some(7),
            ..Pressed::default()
        };
        p.takes(&key(42, true), None);
        let now = Instant::now();
        let mut front = Front {
            helper: 1,
            user: 2,
            n: 1,
            asked: now,
            own_since: None,
            only_since: None,
            told: None,
            past: false,
            gone: false,
        };
        front.answers(Duration::from_secs(5), Duration::from_secs(5), now);
        thread::sleep(Duration::from_millis(2));
        for down in [true, false] {
            p.takes(&key(30, down), None);
        }
        let mut desk = Desk {
            pressed: vec![p],
            ..Desk::default()
        };
        // The user's Floe could not take them: the next helper looks at all.
        let (left, _) = desk.withholds("a", Some(&front), |_| None, |_| None);
        assert!(left.contains(&Press::Key(30)));
        assert!(desk.pressed[0].presses.is_empty());
    }

    #[test]
    fn what_a_killed_helper_held_stays_down_on_the_next_one_there_at_once() {
        let (script, addr, watch) = placed_a();
        let p = pair(addr, &watch, KEEPALIVE_HELPER, KEEPALIVE_HELPER);
        helped(&p);
        script.send(Input::Local(1919, 300)).unwrap();
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
        thread::sleep(Duration::from_millis(100));
        ends(&p.helper_say);
        // The next one has the turn before the mouse moves again.
        let h = hello_as(addr, "a", 1920, 1080, true).0;
        let _socket = punch_with(&h, addr, KEEPALIVE_HELPER);
        let (helper, say) = answering(h);
        lock(&say).send(&note(HelperNote::Hears)).unwrap();
        wait_got(&helper, 5, |m| (m == note(HelperNote::On)).then_some(()));
        says(&say, Msg::Turn { mine: true });
        thread::sleep(PING_QUICK * 3);
        script.send(Input::Raw(1, 0)).unwrap();
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        assert_eq!(
            input_until(&helper, &key(30, false), 300),
            [
                Msg::Enter { x: 0, y: 300 },
                holds(30, true),
                holds_left(true),
                left(false),
                key(30, false)
            ]
        );
    }

    /// The input goes to a helper without what is held, as the two connections
    /// of the client are not known to share it yet: the user's Floe lets go of
    /// what is down there, though keys wait for the helper by then.
    #[test]
    fn what_is_down_is_let_go_of_as_the_input_goes_on_without_it() {
        let (script, addr, watch, _pins) = placed_a_keeping("down-goes-on-without");
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, user_say) = answering_own(u);
        says(&user_say, Msg::Turn { mine: true });
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        script.send(Input::Key(0x120, 32, true)).unwrap();
        wait_got(&user, 5, |m| (m == key(32, true)).then_some(()));
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        h.send(&h.helper_proof(&held, "a")).unwrap();
        assert!(told_proven(&mut h).unwrap());
        // Typed before its first word.
        for down in [true, false] {
            script.send(Input::Key(0x11E, 30, down)).unwrap();
        }
        thread::sleep(Duration::from_millis(20));
        h.send(&note(HelperNote::Own(false))).unwrap();
        let (helper, say) = answering_own(h);
        says(&user_say, Msg::Turn { mine: false });
        says(&say, Msg::Turn { mine: true });
        wait_got(&helper, 5, |m| (m == key(30, false)).then_some(()));
        let got = all_within(&user, 300);
        let keys: Vec<_> = got.iter().filter(|m| Press::of(m).is_some()).collect();
        assert_eq!(keys, [&key(32, false)]);
    }

    /// An input helper alone is replaced by its next one while it holds a key:
    /// that one is told once the key is up, though it has the input before the
    /// server knows what it takes.
    #[test]
    fn the_next_helper_hears_of_what_the_one_before_it_held_however_soon_it_is_there() {
        for takes in [KEEPALIVE_HELPER, TAKES] {
            for late in [false, true] {
                let (script, addr, watch) = placed_a();
                let mut h = hello_as(addr, "a", 1920, 1080, true).0;
                wait_for("the client", || watch.get().clients.len() == 1);
                let _socket = punch_with(&h, addr, takes);
                h.send(&Msg::Turn { mine: true }).unwrap();
                thread::sleep(Duration::from_millis(200));
                script.send(Input::Local(1919, 300)).unwrap();
                script.send(Input::Key(0x41, 0x1E, true)).unwrap();
                // From here on it answers nothing.
                while h.recv().unwrap() != key(30, true) {}

                let next = hello_as(addr, "a", 1920, 1080, true).0;
                wait_for("the cursor back", || {
                    watch.get().cursor == layout::Cursor::Server
                });
                script.send(Input::Key(0x41, 0x1E, false)).unwrap();
                let socket = (!late).then(|| punch_with(&next, addr, takes));
                let mut sender = next.motion_sender(UdpSocket::bind("127.0.0.1:0").unwrap(), addr);
                let (got, say) = answering(next);
                says(&say, Msg::Turn { mine: true });
                script.send(Input::Local(1919, 300)).unwrap();
                wait_got(&got, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
                if socket.is_none() {
                    sender.send(takes, 0).unwrap();
                }
                // Or what it may have put in, with its release.
                let up = |m: Msg| {
                    let up = matches!(&m, Msg::Late { presses, .. }
                        if presses.last().is_some_and(|p| (p.code, p.down) == (30, false)));
                    (up || m == holds(30, false)).then_some(())
                };
                wait_got(&got, 5, up);
            }
        }
    }

    /// The input goes from the user's Floe to the input helper that just came
    /// while a key is on its way there: the helper has nothing before that is
    /// known to be in, or its release would go in before it.
    #[test]
    fn a_helper_that_comes_has_the_input_once_what_is_on_the_way_is_in() {
        let (script, addr, watch) = placed_a();
        let mut u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, TAKES);
        u.send(&Msg::Turn { mine: true }).unwrap();
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        while u.recv().unwrap() != key(30, true) {}
        let typed = Instant::now();
        let h = hello_as(addr, "a", 1920, 1080, true).0;
        let _socket = punch_with(&h, addr, TAKES);
        let (helper, say) = answering(h);
        lock(&say).send(&note(HelperNote::Hears)).unwrap();
        says(&say, Msg::Turn { mine: true });
        script.send(Input::Raw(1, 0)).unwrap();
        thread::sleep(Duration::from_millis(50));
        // It gets to the key, and answers.
        let answers = Instant::now();
        let (user, _user_say) = answering_own(u);
        let entered = wait_moving(&script, &helper, |m| matches!(m, Msg::Enter { .. }));
        let waited = entered >= answers || typed.elapsed() >= HANG;
        assert!(waited, "{:?} before it answered", answers - entered);
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        wait_got(&helper, 5, |m| (m == key(30, false)).then_some(()));
        let user = input_of(&user, 50);
        assert!(!user.contains(&key(30, false)), "{user:?}");
    }

    /// The cursor comes home while the input waits to go over to the client's
    /// other connection, as the one it leaves does not answer: it is home at
    /// once, what is typed then is the server's own, and what was held is let
    /// go of there all the same.
    #[test]
    fn the_cursor_comes_home_at_once_while_the_input_waits_to_go_over() {
        let (script, inputs) = mpsc::channel();
        let (saw, seen) = mpsc::channel();
        let (inputs, saw) = (Mutex::new(inputs), Mutex::new(saw));
        // Tells of each input whether the client has the cursor after it, and
        // whether the server's own programs do not get it.
        let capture = fake(Arc::default(), move |p, stop| {
            let (mut e, mut motion, mut out) = (p.engine, p.motion, Vec::new());
            while !stop.load(Ordering::Acquire) {
                let Ok(input) = lock(&inputs).recv_timeout(Duration::from_millis(10)) else {
                    continue;
                };
                let swallowed = match input {
                    Input::Key(vk, scan, down) => e.on_key(vk, scan, false, down, &mut out),
                    input => {
                        apply(&mut e, input, &mut out);
                        true
                    }
                };
                deliver(&mut out, &mut motion, &p.events);
                let _ = lock(&saw).send((Instant::now(), e.is_remote(), swallowed));
            }
        });
        let wait = Duration::from_secs(5);
        let does = |input| {
            let at = Instant::now();
            script.send(input).unwrap();
            let (done, remote, swallowed) = seen.recv_timeout(wait).unwrap();
            (done - at, remote, swallowed)
        };
        let cfg = config(vec![Placement {
            name: Some("a".into()),
            ..Placement::unnamed(Side::Right)
        }]);
        let (addr, watch) = start(cfg, capture, no_clipboard);
        let mut u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, TAKES);
        u.send(&Msg::Turn { mine: true }).unwrap();
        thread::sleep(Duration::from_millis(200));
        does(Input::Local(1919, 300));
        does(Input::Key(0x41, 0x1E, true));
        while u.recv().unwrap() != key(30, true) {}
        // It answers nothing from now on.
        let h = hello_as(addr, "a", 1920, 1080, true).0;
        let _socket = punch_with(&h, addr, TAKES);
        let (helper, say) = answering(h);
        lock(&say).send(&note(HelperNote::Hears)).unwrap();
        says(&say, Msg::Turn { mine: true });
        does(Input::Raw(1, 0));
        let (took, remote, _) = does(Input::Raw(-3000, 0));
        assert!(!remote && took < Duration::from_millis(100), "{took:?}");
        for down in [true, false] {
            let (took, remote, swallowed) = does(Input::Key(0x53, 0x1F, down));
            assert!(!remote && !swallowed && took < Duration::from_millis(100));
        }
        // It gets on.
        thread::sleep(Duration::from_millis(100));
        let (user, _user_say) = answering_own(u);
        let (user, helper) = (input_of(&user, 1000), all_within(&helper, 10));
        assert!(user.ends_with(&[key(30, false), Msg::Leave]), "{user:?}");
        let typed = [&user, &helper].map(|got| got.contains(&key(31, true)));
        assert_eq!(typed, [false; 2], "{user:?} {helper:?}");
        wait_for("the cursor home", || {
            watch.get().cursor == layout::Cursor::Server
        });
    }

    /// Client a with key 30 held as its input helper takes the turn, and its
    /// user's Floe, which has the input, at nothing it is sent: what comes from
    /// here on waits.
    struct GoesOver {
        script: mpsc::Sender<Input>,
        addr: SocketAddr,
        watch: Running,
        user: Got,
        user_say: Arc<Mutex<ConnWriter>>,
        say: Arc<Mutex<ConnWriter>>,
        _sockets: [UdpSocket; 2],
    }

    impl GoesOver {
        fn key(&self, code: u32, down: bool) {
            let key = Input::Key(0x100 + code, code, down);
            self.script.send(key).unwrap();
        }

        fn button(&self, down: bool) {
            self.script.send(Input::Button(BUTTON_LEFT, down)).unwrap();
        }
    }

    /// [`GoesOver`] until what this returns beside it is dropped. With `own` the
    /// user's Floe says then that only the user's own windows are in front, and
    /// were all the while.
    fn goes_over(
        takes: i32,
        own: bool,
        gate: &Arc<Mutex<()>>,
    ) -> (GoesOver, std::sync::MutexGuard<'_, ()>) {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let user_socket = punch_with(&u, addr, takes);
        let (mut reader, writer) = u.split();
        let recv = move || reader.recv();
        let (user, user_say) = answering_front(recv, writer, own, gate.clone());
        says(&user_say, Msg::Turn { mine: true });
        script.send(Input::Local(1919, 300)).unwrap();
        // It is sent more of the motion than the helper is.
        for _ in 0..50 {
            script.send(Input::Raw(1, 0)).unwrap();
        }
        wait_got(&user, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        thread::sleep(Duration::from_millis(100));
        let held = lock(gate);
        script.send(Input::Key(0x100 + 30, 30, true)).unwrap();
        let h = hello_as(addr, "a", 1920, 1080, true).0;
        let socket = punch_with(&h, addr, takes);
        let (_, say) = answering(h);
        lock(&say).send(&note(HelperNote::Hears)).unwrap();
        says(&say, Msg::Turn { mine: true });
        script.send(Input::Raw(1, 0)).unwrap();
        thread::sleep(Duration::from_millis(20));
        let over = GoesOver {
            script,
            addr,
            watch,
            user,
            user_say,
            say,
            _sockets: [user_socket, socket],
        };
        (over, held)
    }

    /// The input helper ends while the input waits to go over to it: it stays
    /// where it is, with what was typed meanwhile and what lets go of what is
    /// held. Where the user's Floe does not say that its own windows were in
    /// front then, that is the next helper's.
    #[test]
    fn what_was_typed_on_the_way_to_a_helper_that_ends_goes_where_it_may() {
        for own in [true, false] {
            let gate = Arc::default();
            let (c, held) = goes_over(TAKES, own, &gate);
            c.key(31, true);
            c.key(31, false);
            c.key(30, false);
            thread::sleep(Duration::from_millis(20));
            ends(&c.say);
            thread::sleep(Duration::from_millis(50));
            drop(held);
            let next = (!own).then(|| {
                let h = hello_as(c.addr, "a", 1920, 1080, true).0;
                let socket = punch_with(&h, c.addr, TAKES);
                let (next, say) = answering(h);
                lock(&say).send(&note(HelperNote::Hears)).unwrap();
                lock(&say).send(&Msg::Turn { mine: true }).unwrap();
                (next, say, socket)
            });
            let typed = |got: &Got| {
                let mut all = all_within(got, 1500);
                all.retain(|m| Press::of(m).is_some() || *m == holds(30, true));
                all
            };
            let user = typed(&c.user);
            let (down, up) = (key(31, true), key(31, false));
            let Some((next, ..)) = next else {
                assert_eq!(user, [key(30, true), down, up, key(30, false)]);
                continue;
            };
            let next = typed(&next);
            assert!(!user.contains(&down), "{user:?}");
            let at = next.iter().position(|m| *m == down);
            let at = at.unwrap_or_else(|| panic!("{next:?}, user: {user:?}"));
            assert_eq!(next[at + 1], up, "{next:?}");
            // Let go of once, where it is down by then.
            let ups = user.iter().chain(&next).filter(|m| **m == key(30, false));
            assert_eq!(ups.count(), 1, "{next:?}, user: {user:?}");
        }
    }

    /// The input stays as it was to go over, as the cursor left or the helper
    /// ended: a button pressed since is where it was made, and not behind as much
    /// of the motion as the helper had been sent.
    #[test]
    fn a_click_on_the_way_to_a_helper_that_does_not_get_it_is_where_it_was_made() {
        let takes = TAKES | KEEPALIVE_FRACTIONS | KEEPALIVE_STROKES;
        for leaves in [true, false] {
            let gate = Arc::default();
            let (c, held) = goes_over(takes, true, &gate);
            c.button(true);
            c.button(false);
            thread::sleep(Duration::from_millis(20));
            if leaves {
                c.script.send(Input::Raw(-3000, 0)).unwrap();
            } else {
                ends(&c.say);
            }
            thread::sleep(Duration::from_millis(50));
            drop(held);
            let got = all_within(&c.user, 1500);
            let clicks: Vec<_> = (got.iter())
                .filter_map(|m| match m {
                    Msg::ButtonAt {
                        down,
                        at,
                        before,
                        trail,
                        ..
                    } => Some((*down, at.x, *before, trail.len())),
                    _ => None,
                })
                .collect();
            assert_eq!(
                clicks,
                [(true, 51, 0, 0), (false, 51, 0, 0)],
                "{leaves}: {got:?}"
            );
        }
    }

    /// After that the capture sends by itself again: nothing it left to the hub
    /// is taken to be on its way still.
    #[test]
    fn keys_do_not_wait_for_the_hub_once_the_input_did_not_go_over() {
        for leaves in [true, false] {
            let gate = Arc::default();
            let (c, held) = goes_over(TAKES, true, &gate);
            if leaves {
                c.script.send(Input::Raw(-3000, 0)).unwrap();
            } else {
                ends(&c.say);
            }
            thread::sleep(Duration::from_millis(50));
            drop(held);
            if leaves {
                wait_for("the cursor home", || {
                    c.watch.get().cursor == layout::Cursor::Server
                });
                says(&c.say, Msg::Turn { mine: false });
                says(&c.user_say, Msg::Turn { mine: true });
                c.script.send(Input::Local(1919, 300)).unwrap();
            }
            // It goes back as the mouse moves.
            for _ in 0..15 {
                c.script.send(Input::Raw(1, 0)).unwrap();
                thread::sleep(Duration::from_millis(100));
            }
            let _ = all_within(&c.user, 0);
            let (go_on, waits) = mpsc::channel();
            let holds = Arc::new(AtomicBool::new(false));
            let sink = Arc::new(Holds(Mutex::new(waits), holds.clone()));
            c.script.send(Input::Sink(sink)).unwrap();
            // As in [`keys_and_buttons_do_not_wait_for_the_hub`].
            let by_itself = (0..5).any(|_| {
                c.script.send(Input::Hub(Event::SinkDrops)).unwrap();
                wait_for("the hub held up", || holds.load(Ordering::Acquire));
                c.key(31, true);
                c.key(31, false);
                wait_got(&c.user, 5, |m| (m == key(31, false)).then_some(()));
                holds.load(Ordering::Acquire)
            });
            assert!(by_itself, "{leaves}: they waited for the hub");
            go_on.send(()).unwrap();
        }
    }

    /// The user's Floe is slow, and puts in what is held only once the input went
    /// on to the helper and that was let go of there: the helper hears of it
    /// again then, and not of what is pressed again by then, be it there or with
    /// the input back at the user's Floe.
    #[test]
    fn what_goes_down_late_is_let_go_of_by_the_side_that_has_the_input() {
        // False when this computer was too slow for it to be told apart from one
        // that hangs.
        let goes = |returns: bool| {
            let (script, addr, watch) = placed_a();
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let _user_socket = punch_with(&u, addr, TAKES);
            let gate = Arc::new(Mutex::new(()));
            let (mut reader, writer) = u.split();
            let recv = move || reader.recv();
            let (user, user_say) = answering_front(recv, writer, true, gate.clone());
            says(&user_say, Msg::Turn { mine: true });
            let h = hello_as(addr, "a", 1920, 1080, true).0;
            let _socket = punch_with(&h, addr, TAKES);
            let (helper, say) = answering(h);
            says(&say, note(HelperNote::Hears));
            wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
            script.send(Input::Local(1919, 300)).unwrap();
            wait_got(&user, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
            thread::sleep(Duration::from_millis(100));
            let turn = |user, helper| {
                lock(&user_say).send(&Msg::Turn { mine: user }).unwrap();
                lock(&say).send(&Msg::Turn { mine: helper }).unwrap();
                // It goes over as the mouse moves.
                thread::sleep(Duration::from_millis(30));
                script.send(Input::Raw(1, 0)).unwrap();
            };
            let types = |code, down| {
                script.send(Input::Key(0x100 + code, code, down)).unwrap();
            };

            // From here on it is at nothing it is sent, for less long than one
            // that hangs.
            let slow = lock(&gate);
            let since = Instant::now();
            types(30, true);
            types(31, true);
            thread::sleep(Duration::from_millis(20));
            turn(false, true);
            wait_got(&helper, 1, |m| (m == holds(31, true)).then_some(()));
            types(30, false);
            types(31, false);
            wait_got(&helper, 1, |m| (m == key(31, false)).then_some(()));
            if returns {
                turn(true, false);
                wait_got(&helper, 1, |m| (m == note(HelperNote::Kept)).then_some(()));
            }
            types(31, true);
            thread::sleep(Duration::from_millis(50));
            let _ = all_within(&helper, 0);
            let quick = since.elapsed() < HANG;
            drop(slow);
            if !quick {
                return false;
            }

            let got = all_within(&helper, 1000);
            let up = |code| {
                let up = [key(code, false), holds(code, false)];
                got.iter().any(|m| up.contains(m))
            };
            assert!(!up(31), "{returns}: {got:?}");
            assert!(returns || up(30), "{got:?}");
            types(31, false);
            let now = if returns { &user } else { &helper };
            wait_got(now, 5, |m| (m == key(31, false)).then_some(()));
            true
        };
        for returns in [false, true] {
            assert!((0..5).any(|_| goes(returns)), "{returns}: too slow");
        }
    }

    /// The cursor goes on to another client while the input waits to go over to
    /// the other connection of the one it was on, as the one it leaves does not
    /// answer: the other client is entered at once, and what was held is let go
    /// of.
    #[test]
    fn another_client_is_entered_at_once_while_the_input_waits_to_go_over() {
        let (script, inputs) = mpsc::channel();
        let named = |name: &str, side| Placement {
            name: Some(name.into()),
            ..Placement::unnamed(side)
        };
        let cfg = config(vec![named("a", Side::Right), named("b", Side::Left)]);
        let (addr, watch) = start(cfg, scripted(Arc::default(), inputs), no_clipboard);
        let mut u = hello(addr, "a", 1920, 1080);
        let b = hello(addr, "b", 1920, 1080);
        wait_for("the clients", || watch.get().clients.len() == 2);
        let _user_socket = punch_with(&u, addr, TAKES);
        u.send(&Msg::Turn { mine: true }).unwrap();
        let (other, _b_say) = answering(b);
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        while u.recv().unwrap() != key(30, true) {}
        // It answers nothing from now on.
        let h = hello_as(addr, "a", 1920, 1080, true).0;
        let _socket = punch_with(&h, addr, TAKES);
        let (_helper, say) = answering(h);
        lock(&say).send(&note(HelperNote::Hears)).unwrap();
        says(&say, Msg::Turn { mine: true });
        script.send(Input::Raw(1, 0)).unwrap();
        script.send(Input::Raw(-3000, 0)).unwrap();
        let goes = Instant::now();
        script.send(Input::Local(0, 300)).unwrap();
        script.send(Input::Key(0x53, 0x1F, true)).unwrap();
        script.send(Input::Key(0x53, 0x1F, false)).unwrap();
        let (entered, ()) = wait_got(&other, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        let took = entered - goes;
        wait_got(&other, 5, |m| (m == key(31, false)).then_some(()));
        // It gets on: what was held is up, wherever it was let go of.
        let (user, _user_say) = answering_own(u);
        let user = all_within(&user, 1000);
        assert!(took < Duration::from_millis(150), "{took:?}");
        assert!(user.contains(&key(30, false)), "{user:?}");
    }

    /// As [`another_client_is_entered_at_once_while_the_input_waits_to_go_over`],
    /// where the one the input was to leave never gets on, and dies: the helper
    /// is told to look at what was held.
    #[test]
    fn what_one_that_never_got_on_held_is_told_to_the_helper_though_the_cursor_left() {
        let (script, inputs) = mpsc::channel();
        let named = |name: &str, side| Placement {
            name: Some(name.into()),
            ..Placement::unnamed(side)
        };
        let cfg = config(vec![named("a", Side::Right), named("b", Side::Left)]);
        let (addr, watch) = start(cfg, scripted(Arc::default(), inputs), no_clipboard);
        let mut u = hello(addr, "a", 1920, 1080);
        let b = hello(addr, "b", 1920, 1080);
        wait_for("the clients", || watch.get().clients.len() == 2);
        let _user_socket = punch_with(&u, addr, TAKES);
        u.send(&Msg::Turn { mine: true }).unwrap();
        let (other, _b_say) = answering(b);
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        while u.recv().unwrap() != key(30, true) {}
        // It answers nothing from now on.
        let h = hello_as(addr, "a", 1920, 1080, true).0;
        let _socket = punch_with(&h, addr, TAKES);
        let (helper, say) = answering(h);
        lock(&say).send(&note(HelperNote::Hears)).unwrap();
        says(&say, Msg::Turn { mine: true });
        script.send(Input::Raw(1, 0)).unwrap();
        script.send(Input::Raw(-3000, 0)).unwrap();
        script.send(Input::Local(0, 300)).unwrap();
        script.send(Input::Key(0x53, 0x1F, true)).unwrap();
        script.send(Input::Key(0x53, 0x1F, false)).unwrap();
        wait_got(&other, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        wait_got(&other, 5, |m| (m == key(31, false)).then_some(()));
        thread::sleep(Duration::from_millis(100));
        drop(u);
        wait_got(&helper, 5, |m| (m == holds(30, false)).then_some(()));
    }

    /// An input helper that hangs was told to let go of a key, which is not
    /// for the user's Floe to know, and is killed before it does: the next one
    /// is told that it is up.
    #[test]
    fn the_next_helper_hears_of_what_one_that_was_killed_was_to_let_go_of() {
        let mut r = raised(false);
        let (helper, _) = r.stops();
        thread::sleep(HANG * 3);
        // The user's window comes to the front: the user's Floe has the input.
        lock(&r.user_say).send(&front_told(0, 1)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            r.script.send(Input::Raw(1, 0)).unwrap();
            thread::sleep(Duration::from_millis(20));
            let got: Vec<Msg> = r.user.try_iter().filter_map(|(_, m)| m.ok()).collect();
            for m in &got {
                if let Msg::Helper(HelperNote::AskFront(n)) = m {
                    lock(&r.user_say).send(&front_told(*n, 1)).unwrap();
                }
            }
            assert!(!got.iter().any(|m| holds_of(m).is_some()), "{got:?}");
            if got.iter().any(|m| matches!(m, Msg::Enter { .. })) {
                break;
            }
            assert!(Instant::now() < deadline, "the user's Floe was not entered");
        }
        drop(helper);
        thread::sleep(Duration::from_millis(100));
        r.script.send(Input::Key(0x10, 42, false)).unwrap();
        r.script.send(Input::Raw(-3000, 0)).unwrap();
        wait_for("the cursor back", || !r.on_client());
        let (next, _say, _socket) = r.next_helper();
        wait_got(&next, 5, |m| {
            (holds_of(&m) == Some((42, false))).then_some(())
        });
    }

    /// The user's Floe pressed a key, the input helper took the input with it
    /// held and is gone, and the key is let go of with no helper there. After
    /// the wait for the next helper the input goes to the user's Floe, which is
    /// told to look at that key, and is gone too before it looked: the next
    /// helper is told. As it is when the user's Floe heard of the key among
    /// what came late, which it never knows to have gone in.
    #[test]
    fn what_the_users_floe_was_to_look_at_as_it_was_lost_is_the_next_helpers() {
        let (script, addr, watch) = placed_a();
        let p = pair(addr, &watch, TAKES, TAKES);
        says(&p.user_say, Msg::Turn { mine: true });
        script.send(Input::Local(1919, 300)).unwrap();
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        input_until(&p.user, &key(30, true), 0);
        says(&p.helper_say, Msg::Turn { mine: true });
        script.send(Input::Raw(1, 0)).unwrap();
        wait_got(&p.helper, 5, |m| (m == holds(30, true)).then_some(()));
        ends(&p.helper_say);
        // Let go of once the server knows of that: it goes to nobody.
        wait_got(&p.user, 5, |m| (m == note(HelperNote::Off)).then_some(()));
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        let told = |m: &Msg| match m {
            Msg::Late { presses, .. } => presses.iter().any(|p| p.code == 30 && !p.down),
            m => *m == holds(30, false),
        };
        // Not the user's own window in front, as its Floe says when asked.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen: Vec<Msg> = Vec::new();
        while !seen.iter().any(told) {
            assert!(
                Instant::now() < deadline,
                "the user's Floe was not told: {seen:?}"
            );
            script.send(Input::Raw(1, 0)).unwrap();
            thread::sleep(Duration::from_millis(5));
            for m in p.user.try_iter().filter_map(|(_, m)| m.ok()) {
                if let Msg::Helper(HelperNote::AskFront(n)) = m {
                    lock(&p.user_say).send(&front_told(n, 0)).unwrap();
                }
                seen.push(m);
            }
        }
        ends(&p.user_say);
        wait_for("no client", || watch.get().clients.is_empty());
        let p = pair(addr, &watch, TAKES, TAKES);
        says(&p.helper_say, Msg::Turn { mine: true });
        wait_got(&p.helper, 5, |m| (m == holds(30, false)).then_some(()));
    }

    #[test]
    fn a_new_helper_looks_at_what_was_down_as_both_were_gone() {
        for takes in [KEEPALIVE_HELPER, KEEPALIVE_HELPER | KEEPALIVE_LATE] {
            let (script, addr, watch) = placed_a();
            let p = pair(addr, &watch, takes, takes);
            says(&p.helper_say, Msg::Turn { mine: true });
            script.send(Input::Local(1919, 300)).unwrap();
            script.send(Input::Key(0x41, 0x1E, true)).unwrap();
            script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
            input_until(&p.helper, &left(true), 0);
            // The one killed let go of nothing.
            ends(&p.helper_say);
            ends(&p.user_say);
            wait_for("both to go", || watch.get().clients.is_empty());
            script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
            script.send(Input::Key(0x41, 0x1E, false)).unwrap();

            let p = pair(addr, &watch, takes, takes);
            says(&p.helper_say, Msg::Turn { mine: true });
            let enter = Msg::Enter { x: 0, y: 300 };
            let looks = [holds(30, false), holds_left(false)];
            // Without waiting for the cursor, and once.
            let mut got = input_of(&p.helper, 300);
            got.retain(|m| looks.contains(m));
            assert_eq!(got, looks, "{takes}");
            for _ in 0..2 {
                script.send(Input::Local(1919, 300)).unwrap();
                let got = input_until(&p.helper, &enter, 300);
                assert!(!got.iter().any(|m| looks.contains(m)), "{takes}: {got:?}");
                script.send(Input::Raw(-3000, 0)).unwrap();
                thread::sleep(Duration::from_millis(100));
            }
            let user = input_of(&p.user, 0);
            assert!(!user.contains(&holds(30, false)), "{user:?}");
        }
    }

    #[test]
    fn a_new_helper_looks_at_what_the_users_floe_held_as_it_was_gone() {
        for again in [false, true] {
            let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
            let (script, addr, watch) = placed_a();
            let user = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let (got, say) = answering(user);
            script.send(Input::Local(1919, 300)).unwrap();
            script.send(Input::Key(0x41, 0x1E, true)).unwrap();
            input_until(&got, &key(30, true), 0);
            ends(&say);
            wait_for("no client", || watch.get().clients.is_empty());
            script.send(Input::Key(0x41, 0x1E, false)).unwrap();
            if again {
                script.send(Input::Key(0x41, 0x1E, true)).unwrap();
            }
            let p = pair(addr, &watch, takes, takes);
            says(&p.helper_say, Msg::Turn { mine: true });
            script.send(Input::Local(1919, 300)).unwrap();
            let enter = Msg::Enter { x: 0, y: 300 };
            let got = input_until(&p.helper, &enter, 300);
            let told = got.iter().filter(|m| **m == holds(30, false)).count();
            assert_eq!(told, 1, "{again}: {got:?}");
        }
    }

    #[test]
    fn a_new_helper_hears_that_nobody_holds_anything_once_both_were_gone() {
        let (script, addr, watch) = placed_a();
        let connect = |held: bool| {
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let h = hello_as(addr, "a", 1920, 1080, true).0;
            let sockets = [&u, &h].map(|c| punch_with(c, addr, KEEPALIVE_HELPER));
            let ((user, user_say), (helper, say)) = (answering(u), answering(h));
            says(&say, note(HelperNote::Hears));
            says(&say, Msg::Turn { mine: true });
            // Before any input: what was down there, the last one may have
            // been ended with.
            assert_eq!(next_got(&helper), note(HelperNote::On), "{held}");
            assert_eq!(next_got(&helper), Msg::Leave, "{held}");
            (user, user_say, helper, say, sockets)
        };
        let (_user, user_say, helper, say, _sockets) = connect(false);
        script.send(Input::Local(1919, 300)).unwrap();
        script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
        input_until(&helper, &left(true), 0);
        for s in [&say, &user_say] {
            lock(s).shutdown().unwrap();
        }
        wait_for("no client", || watch.get().clients.is_empty());
        script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        let (_user, _user_say, helper, _say, _sockets) = connect(true);
        // It looks at what was down as both went, at once.
        assert_eq!(input_of(&helper, 100), [holds_left(false)]);
    }

    #[test]
    fn a_drag_that_does_not_end_gives_the_input_back() {
        let two = two_clients("helped-drag-stuck", false, true);
        let (helper, _say, _socket) = helper_of_a(&two);
        let id = two.drag_onto_a("one.txt");
        let called_off = || input_of(&two.a, 0).contains(&Msg::DragCancel { transfer_id: id });
        // Held for longer than the wait: it goes on.
        two.say_a(note(HelperNote::FilesIn(id)));
        thread::sleep(DRAG_END_WAIT + Duration::from_millis(500));
        assert!(!called_off());
        two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        let since = Instant::now();
        let (at, ()) = wait_got(&two.a, 10, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
        assert!(at - since > DRAG_END_WAIT / 2, "{:?}", at - since);
        thread::sleep(Duration::from_millis(200));
        two.script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        let got = input_until(&helper, &key(30, true), 200);
        assert_eq!(got.last(), Some(&key(30, true)), "{got:?}");
    }

    #[test]
    fn a_drop_that_waits_for_files_still_on_their_way_is_not_called_off() {
        let two = two_clients("helped-drag-slow", false, true);
        let (helper, _say, _socket) = helper_of_a(&two);
        let id = two.drag_onto_a("one.txt");
        two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        // All sent, as the server sees it, but not there yet.
        let slow = DRAG_END_WAIT * 2 + Duration::from_millis(500);
        let cancel = Msg::DragCancel { transfer_id: id };
        assert!(!input_of(&two.a, slow.as_millis() as u64).contains(&cancel));
        // Those of another copy do not count.
        two.say_a(note(HelperNote::FilesIn(id ^ 1)));
        let more = DRAG_END_WAIT + Duration::from_millis(500);
        assert!(!input_of(&two.a, more.as_millis() as u64).contains(&cancel));
        two.say_a(note(HelperNote::FilesIn(id)));
        two.say_a(note(HelperNote::DragDone(1)));
        thread::sleep(Duration::from_millis(200));
        two.script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        let got = input_until(&helper, &key(30, true), 200);
        assert_eq!(got.last(), Some(&key(30, true)), "{got:?}");
        assert!(!input_of(&two.a, 0).contains(&cancel));
    }

    #[test]
    fn a_drop_whose_files_stop_coming_gives_the_input_back() {
        let two = two_clients("helped-drag-no-files", false, true);
        let (helper, _say, _socket) = helper_of_a(&two);
        let id = two.drag_onto_a("one.txt");
        two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        let since = Instant::now();
        // Neither FilesIn nor DragDone comes.
        let (at, ()) = wait_got(&two.a, 40, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
        assert!(at - since > Duration::from_secs(16), "{:?}", at - since);
        thread::sleep(Duration::from_millis(200));
        two.script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        let got = input_until(&helper, &key(30, true), 200);
        assert_eq!(got.last(), Some(&key(30, true)), "{got:?}");
    }

    #[test]
    fn a_drop_whose_files_come_slowly_is_called_off_only_once_they_stop() {
        let two = two_clients("helped-drag-crawls", false, false);
        let mut files = raw_file_channel(two.addr, two.a_id);
        wait_for("a's file channel", || {
            lock(&FILES_TAKEN).contains(&two.a_id)
        });
        let (_helper, _say, _socket) = helper_of_a(&two);
        std::fs::File::create(two.src.join("big.bin"))
            .and_then(|f| f.set_len(1 << 30))
            .unwrap();
        two.script
            .send(Input::Drag(vec![two.src.join("big.bin")]))
            .unwrap();
        two.script.send(Input::Local(1919, 300)).unwrap();
        let (_, id) = wait_got(&two.a, 5, |m| match m {
            Msg::DragFiles { transfer_id, .. } => Some(transfer_id),
            _ => None,
        });
        two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        // Read slowly, for longer than a drop whose files stopped waits.
        let cancel = Msg::DragCancel { transfer_id: id };
        let since = Instant::now();
        let mut read = 0;
        let mut slow = SlowReader::default();
        while since.elapsed() < Duration::from_secs(11) {
            if let Msg::FileChunk { data, .. } = files.recv().unwrap() {
                read += data.len();
                slow.took(data.len(), Duration::from_millis(5));
            }
        }
        assert!(read < 1 << 30, "all of it came: {read}");
        assert!(!input_of(&two.a, 0).contains(&cancel));
        let stopped = Instant::now();
        let (at, ()) = wait_got(&two.a, 20, |m| (m == cancel).then_some(()));
        assert!(at - stopped > Duration::from_secs(6), "{:?}", at - stopped);
    }

    /// A client that reads files slowly, however long the pieces are: they
    /// are short while the cursor is on it, and the system lets a thread
    /// sleep for longer than a short piece is worth.
    #[derive(Default)]
    struct SlowReader(usize);

    impl SlowReader {
        /// `n` bytes more were read: rests for `rest` after each
        /// `FILE_CHUNK_MAX` of them.
        fn took(&mut self, n: usize, rest: Duration) {
            self.0 += n;
            while self.0 >= proto::FILE_CHUNK_MAX {
                self.0 -= proto::FILE_CHUNK_MAX;
                thread::sleep(rest);
            }
        }
    }

    #[test]
    fn a_drop_is_not_called_off_while_the_client_reads_what_was_written() {
        let two = two_clients("helped-drag-tail", false, false);
        let mut files = raw_file_channel(two.addr, two.a_id);
        wait_for("a's file channel", || {
            lock(&FILES_TAKEN).contains(&two.a_id)
        });
        let (_helper, _say, _socket) = helper_of_a(&two);
        let size = 40 * proto::FILE_CHUNK_MAX as u64;
        std::fs::File::create(two.src.join("tail.bin"))
            .and_then(|f| f.set_len(size))
            .unwrap();
        two.script
            .send(Input::Drag(vec![two.src.join("tail.bin")]))
            .unwrap();
        two.script.send(Input::Local(1919, 300)).unwrap();
        let (_, id) = wait_got(&two.a, 5, |m| match m {
            Msg::DragFiles { transfer_id, .. } => Some(transfer_id),
            _ => None,
        });
        two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        // All of it fits the buffers, and is read for longer than files
        // still to be written may stand still.
        let since = Instant::now();
        let mut read = 0;
        let mut slow = SlowReader::default();
        while read < size {
            if let Msg::FileChunk { data, .. } = files.recv().unwrap() {
                read += data.len() as u64;
                slow.took(data.len(), Duration::from_millis(300));
            }
        }
        assert!(since.elapsed() > DRAG_STILL + Duration::from_secs(2));
        let cancel = Msg::DragCancel { transfer_id: id };
        assert!(!input_of(&two.a, 0).contains(&cancel));
    }

    #[test]
    fn a_drag_gone_on_to_b_keeps_its_files_when_a_is_given_up_on() {
        let two = two_clients("helped-drag-went-on", false, true);
        let mut files = raw_file_channel(two.addr, two.b_id);
        thread::sleep(Duration::from_millis(500));
        let (_helper, _say, _socket) = helper_of_a(&two);
        std::fs::File::create(two.src.join("big.bin"))
            .and_then(|f| f.set_len(1 << 30))
            .unwrap();
        two.script
            .send(Input::Drag(vec![two.src.join("big.bin")]))
            .unwrap();
        two.script.send(Input::Local(1919, 300)).unwrap();
        let (_, id) = wait_got(&two.a, 5, |m| match m {
            Msg::DragFiles { transfer_id, .. } => Some(transfer_id),
            _ => None,
        });
        // On to b, the button held; a never says its drag is over.
        two.script.send(Input::Raw(3000, 0)).unwrap();
        wait_got(&two.b, 5, |m| {
            matches!(m, Msg::DragFiles { transfer_id, .. } if transfer_id == id).then_some(())
        });
        two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        let cancel = Msg::DragCancel { transfer_id: id };
        // The one that lets go of it on a as it goes on.
        wait_got(&two.a, 5, |m| (m == cancel).then_some(()));
        let since = Instant::now();
        let (mut given_up, mut after) = (false, 0);
        let mut slow = SlowReader::default();
        // More than the buffers on the way may hold, once a was given up on.
        while after < 32 << 20 {
            // A slow computer rests for longer, and is sent less at a time.
            assert!(
                since.elapsed() < Duration::from_secs(240),
                "a given up on: {given_up}, {after} bytes after it"
            );
            match files.recv().unwrap() {
                Msg::FileChunk { data, .. } => {
                    after += if given_up { data.len() } else { 0 };
                    slow.took(data.len(), Duration::from_millis(5));
                }
                Msg::FileOffer { files, .. } => assert!(!files.is_empty(), "called off"),
                _ => {}
            }
            given_up = given_up || input_of(&two.a, 0).contains(&cancel);
        }
        assert!(!input_of(&two.b, 0).contains(&cancel));
    }

    /// A drag off b onto a, which has a helper, relayed through here, its
    /// button still down there.
    struct Relayed {
        two: Two,
        /// b's file channel.
        files: Conn,
        helper: Got,
        id: u64,
        _of_helper: (Arc<Mutex<ConnWriter>>, UdpSocket),
    }

    /// How long a side hangs for that to be known, some 800 ms later at most,
    /// with what a busy computer adds: less than [`SILENCE_TIMEOUT`].
    const HANGS_FOR: Duration = Duration::from_millis(1700);

    impl Relayed {
        /// The `n`th 1000 bytes of the 1 MiB it is of.
        fn chunk(&mut self, n: u64) {
            self.files
                .send(&Msg::FileChunk {
                    transfer_id: self.id,
                    index: 0,
                    offset: n * 1000,
                    data: vec![7; 1000],
                })
                .unwrap();
        }

        fn cancel(&self) -> Msg {
            Msg::DragCancel {
                transfer_id: self.id,
            }
        }

        fn lets_go(&self) {
            let up = Input::Button(BUTTON_LEFT, false);
            self.two.script.send(up).unwrap();
        }

        /// The mouse moves, away from the edge to b the cursor is at.
        fn moves(&self) {
            self.two.script.send(Input::Raw(-1, 0)).unwrap();
            thread::sleep(Duration::from_millis(5));
        }

        /// The user's Floe of a answers nothing for `how_long`, while the mouse
        /// moves if `moving`.
        fn hangs(&self, how_long: Duration, moving: bool) {
            let held = lock(&self.two.a_say);
            let until = Instant::now() + how_long;
            while Instant::now() < until {
                match moving {
                    true => self.moves(),
                    false => thread::sleep(Duration::from_millis(5)),
                }
            }
            drop(held);
        }
    }

    fn relayed_onto_a(tag: &str) -> Relayed {
        let two = two_clients(tag, false, true);
        let mut files = raw_file_channel(two.addr, two.b_id);
        thread::sleep(Duration::from_millis(500));
        let (helper, say, socket) = helper_of_a(&two);
        two.script.send(Input::Local(1919, 300)).unwrap();
        two.script.send(Input::Raw(3000, 0)).unwrap();
        wait_got(&two.b, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        two.script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
        wait_got(&two.b, 5, |m| (m == left(true)).then_some(()));
        two.say_b(Msg::DragOver {
            side: 0,
            names: vec!["big.bin".into()],
        });
        thread::sleep(Duration::from_millis(300));
        two.script.send(Input::Raw(-3000, 0)).unwrap();
        let (_, id) = wait_got(&two.b, 5, |m| match m {
            Msg::DragSend { transfer_id } => Some(transfer_id),
            _ => None,
        });
        wait_got(&two.a, 5, |m| {
            matches!(m, Msg::DragFiles { transfer_id, .. } if transfer_id == id).then_some(())
        });
        files
            .send(&Msg::FileOffer {
                transfer_id: id,
                drag: true,
                seq: 0,
                files: vec![("big.bin".into(), 1 << 20)],
            })
            .unwrap();
        Relayed {
            two,
            files,
            helper,
            id,
            _of_helper: (say, socket),
        }
    }

    #[test]
    fn a_relayed_drop_is_called_off_only_once_its_files_stop_coming_in() {
        let mut r = relayed_onto_a("helped-relay-crawls");
        r.lets_go();
        let cancel = r.cancel();
        for n in 0..22 {
            r.chunk(n);
            thread::sleep(Duration::from_millis(500));
        }
        assert!(!input_of(&r.two.a, 0).contains(&cancel));
        let stopped = Instant::now();
        let (at, ()) = wait_got(&r.two.a, 20, |m| (m == cancel).then_some(()));
        assert!(at - stopped > Duration::from_secs(4), "{:?}", at - stopped);
        // So does its source.
        wait_got(&r.two.b, 5, |m| (m == cancel).then_some(()));
    }

    #[test]
    fn a_drop_is_watched_on_after_its_side_did_not_answer_for_a_moment() {
        // Its desktop is another for a moment, it hangs with the mouse at
        // rest, and with the mouse moving.
        for (case, moving) in [("desktop", true), ("rest", false), ("moving", true)] {
            let mut r = relayed_onto_a("helped-relay-hangs");
            r.lets_go();
            let cancel = r.cancel();
            r.chunk(0);
            input_of(&r.two.a, 200);
            if case == "desktop" {
                r.two.say_a(Msg::Turn { mine: false });
                for _ in 0..60 {
                    r.moves();
                }
                r.two.say_a(Msg::Turn { mine: true });
            } else {
                r.hangs(HANGS_FOR, moving);
            }
            thread::sleep(Duration::from_millis(300));
            // The side the input went to keeps it; with none meanwhile, the
            // drop still has it.
            let kept = input_of(&r.two.a, 0).contains(&note(HelperNote::Kept));
            assert_eq!(kept, moving, "{case}");
            input_of(&r.helper, 0);
            r.two.script.send(Input::Key(0x41, 0x1E, true)).unwrap();
            let (to, not) = match moving {
                true => (&r.helper, &r.two.a),
                false => (&r.two.a, &r.helper),
            };
            wait_got(to, 5, |m| (m == key(30, true)).then_some(()));
            assert!(!input_of(not, 100).contains(&key(30, true)), "{case}");
            r.two.script.send(Input::Key(0x41, 0x1E, false)).unwrap();

            // The files still come, then no more of them.
            for n in 1..4 {
                r.chunk(n);
                assert!(!input_of(&r.two.a, 500).contains(&cancel), "{case}");
            }
            wait_got(&r.two.a, 20, |m| (m == cancel).then_some(()));
            wait_got(&r.two.b, 5, |m| (m == cancel).then_some(()));
            assert!(!input_of(&r.two.a, 1500).contains(&cancel), "{case}: again");
            assert!(!input_of(&r.two.b, 0).contains(&cancel), "{case}: again");
        }
    }

    #[test]
    fn a_drop_that_ends_well_after_its_side_hung_is_not_called_off() {
        for moving in [false, true] {
            let r = relayed_onto_a("helped-relay-hung-well");
            r.lets_go();
            let cancel = r.cancel();
            // All in there as it hangs, for longer than a drop whose files
            // are there may take: it says so only after.
            r.two.say_a(note(HelperNote::FilesIn(r.id)));
            r.hangs(DRAG_END_WAIT + Duration::from_millis(900), moving);
            thread::sleep(Duration::from_millis(100));
            r.two.say_a(note(HelperNote::DragDone(1)));
            let more = (DRAG_STILL + Duration::from_secs(1)).as_millis() as u64;
            assert!(!input_of(&r.two.a, more).contains(&cancel), "{moving}");
            assert!(!input_of(&r.two.b, 0).contains(&cancel), "{moving}");
        }
    }

    #[test]
    fn a_drag_held_as_its_side_hangs_is_called_off_on_both_once() {
        let r = relayed_onto_a("helped-relay-held-hangs");
        let cancel = r.cancel();
        input_of(&r.two.a, 200);
        r.hangs(HANGS_FOR, true);
        let count = |got: &[Msg]| got.iter().filter(|m| **m == cancel).count();
        let at_a = input_of(&r.two.a, 500);
        assert_eq!(count(&at_a), 1, "{at_a:?}");
        assert!(at_a.contains(&left(false)), "{at_a:?}");
        let more = (DRAG_STILL + Duration::from_secs(1)).as_millis() as u64;
        assert_eq!(count(&input_of(&r.two.b, more)), 1);
        assert_eq!(count(&input_of(&r.two.a, 0)), 0);
    }

    #[test]
    fn a_drop_whose_side_hangs_and_goes_is_called_off_at_its_source_once() {
        let mut r = relayed_onto_a("helped-relay-hangs-gone");
        r.lets_go();
        r.chunk(0);
        input_of(&r.two.a, 200);
        r.hangs(HANGS_FOR, true);
        ends(&r.two.a_say);
        let cancel = r.cancel();
        wait_got(&r.two.b, 5, |m| (m == cancel).then_some(()));
        let more = (DRAG_STILL + Duration::from_secs(1)).as_millis() as u64;
        assert!(!input_of(&r.two.b, more).contains(&cancel));
    }

    #[test]
    fn a_drop_from_here_is_watched_on_after_its_side_hung() {
        let two = two_clients("helped-drag-hung", false, true);
        let (_helper, _say, _socket) = helper_of_a(&two);
        let id = two.drag_onto_a("one.txt");
        two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        input_of(&two.a, 200);
        let held = lock(&two.a_say);
        thread::sleep(HANGS_FOR);
        drop(held);
        // Its files are in, and it does not say that the drag is over.
        two.say_a(note(HelperNote::FilesIn(id)));
        let cancel = Msg::DragCancel { transfer_id: id };
        wait_got(&two.a, 10, |m| (m == cancel).then_some(()));
    }

    #[test]
    fn a_helper_no_motion_gets_to_does_not_take_the_input() {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let h = hello_as(addr, "a", 1920, 1080, true).0;
        let [_user_socket, mut motion] =
            [&u, &h].map(|c| c.motion_receiver(punch_with(c, addr, KEEPALIVE_HELPER)));
        let ((user, _user_say), (helper, helper_say)) = (answering(u), answering(h));
        // Probed until it says one came, and not before.
        for _ in 0..2 {
            let (m, _) = motion.recv().unwrap();
            assert_eq!((m.x, m.y), (proto::MOTION_PROBE, proto::MOTION_PROBE));
        }
        let on = |m: &Msg| *m == note(HelperNote::On);
        none_within(&user, 100, on);
        none_within(&helper, 0, on);
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&user), Msg::Enter { x: 0, y: 300 });
        says(&helper_say, note(HelperNote::Hears));
        assert_eq!(next_got(&helper), note(HelperNote::On));
        assert_eq!(next_got(&user), note(HelperNote::On));
    }

    #[test]
    fn only_a_ping_that_went_behind_the_hubs_mark_tells_that_all_before_it_was_taken() {
        let t = Instant::now();
        let mut p = Pulse::default();
        p.ping(10, t, 0);
        // One went as the hub queued something and its mark.
        p.ping(20, t, 0);
        p.marked(1);
        p.pong(20, t);
        assert!(!p.past(1), "that one went before");
        p.ping(30, t, 0);
        assert!(!p.past(1), "not answered yet");
        p.pong(30, t);
        assert!(p.past(1));
        assert!(!p.past(2), "the next mark is not written yet");
        p.marked(2);
        assert!(!p.past(2) && !p.past(1), "one more answer tells");
        p.ping(40, t, 0);
        p.pong(40, t);
        assert!(p.past(2) && p.past(1));
        // With no ping before the mark.
        let mut p = Pulse::default();
        assert!(!p.past(0), "none was queued");
        p.marked(1);
        assert!(!p.past(1));
        p.ping(0, t, 0);
        p.pong(0, t);
        assert!(p.past(1));
    }

    /// The helper's connection was lost, and its next one is there before the
    /// server hears of that: what is held all the while stays so.
    #[test]
    fn what_is_held_stays_down_as_the_helper_is_back_before_its_old_connection_ended() {
        let (script, addr, watch, _pins) = placed_a_keeping("held-again");
        let id = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, _user_say) = answering_own(u);
        let (h, _socket, _says) = proved_helper(addr, &id, true);
        let (_old, old_say) = answering(h);
        says(&old_say, note(HelperNote::Hears));
        says(&old_say, Msg::Turn { mine: true });
        wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
        script.send(Input::Key(0x57, 0x11, true)).unwrap();
        thread::sleep(PING_QUICK * 3);

        // Just connected, the user's Floe would wait for the helper.
        thread::sleep(LOST_HELPER_WAIT);
        let (next, _socket, _says) = proved_helper(addr, &id, true);
        let (next, say) = answering(next);
        says(&say, note(HelperNote::Hears));
        says(&say, Msg::Turn { mine: true });
        wait_moving(&script, &next, |m| *m == holds(17, true));
        script.send(Input::Key(0x57, 0x11, false)).unwrap();
        wait_got(&next, 5, |m| {
            assert_ne!(m, Msg::Leave);
            (m == key(17, false)).then_some(())
        });
    }

    /// As above with the cursor moved meanwhile, so that the user's Floe has the
    /// input in between: with what is held when it says that only its user's own
    /// windows were in front, without when it says otherwise or nothing. The next
    /// helper waits for that no longer than [`COMES_WAIT`].
    #[test]
    fn what_is_held_goes_by_what_was_in_front_as_the_helper_is_back_early() {
        for own_ms in [Some(u32::MAX), Some(0), None] {
            let (script, addr, watch, _pins) = placed_a_keeping(&format!("early-{own_ms:?}"));
            let id = Identity::generate().unwrap();
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
            let (user, user_say) = answering(u);
            let (h, _old_socket, _old_says) = proved_helper(addr, &id, true);
            let (_old, old_say) = answering(h);
            says(&old_say, note(HelperNote::Hears));
            says(&old_say, Msg::Turn { mine: true });
            wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
            says(&user_say, front_told(0, 1));
            thread::sleep(Duration::from_millis(200));
            script.send(Input::Local(1919, 300)).unwrap();
            wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
            script.send(Input::Key(0x57, 0x11, true)).unwrap();
            // Just connected, the user's Floe would wait for the helper.
            thread::sleep(LOST_HELPER_WAIT);

            let (next, _socket, _says) = proved_helper(addr, &id, true);
            let came = Instant::now();
            let (next, say) = answering(next);
            if let Some(own_ms) = own_ms {
                let (_, n) = wait_got(&user, 5, |m| match m {
                    Msg::Helper(HelperNote::AskFront(n)) if n > 0 => Some(n),
                    _ => None,
                });
                says(&user_say, front_told(n, own_ms));
            }
            let (joined, _) = wait_got(&next, 5, |_| Some(()));
            let waited = joined - came;
            assert!(waited < COMES_WAIT, "{own_ms:?}: only after {waited:?}");
            wait_moving(&script, &user, |m| matches!(m, Msg::Enter { .. }));
            let told = all_within(&user, 100);
            let held = told.contains(&holds(17, true));
            assert_eq!(held, own_ms == Some(u32::MAX), "{own_ms:?}: {told:?}");
            says(&say, note(HelperNote::Hears));
            says(&say, Msg::Turn { mine: true });
            wait_moving(&script, &next, |m| matches!(m, Msg::Enter { .. }));
            let told = all_within(&next, 100);
            assert_eq!(
                told.contains(&holds(17, true)),
                held,
                "{own_ms:?}: {told:?}"
            );
        }
    }

    /// The next helper never says that it has the turn: once that was waited for,
    /// the user's Floe has the input and is told what is held, and the cursor does
    /// not go to the helper first, which would leave the user's Floe without.
    #[test]
    fn what_is_held_goes_past_a_helper_that_does_not_say_that_it_has_the_turn() {
        let (script, addr, watch, pins) = placed_a_keeping("no-turn-held");
        let id = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, user_say) = answering(u);
        let (h, _old_socket, _old_says) = proved_helper(addr, &id, true);
        let (_old, old_say) = answering(h);
        says(&old_say, note(HelperNote::Hears));
        says(&old_say, Msg::Turn { mine: true });
        wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
        says(&user_say, front_told(0, 1));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
        script.send(Input::Key(0x57, 0x11, true)).unwrap();
        // Just connected, the user's Floe would wait for the helper.
        thread::sleep(LOST_HELPER_WAIT);

        let (stops, goes_on) = (mpsc::channel(), mpsc::channel());
        let stop = (pins.0.clone(), StopsAt::Turn, stops.0, goes_on.1);
        lock(&STOPS).push(stop);
        let (next, _socket, _says) = proved_helper(addr, &id, true);
        let (next, _next_say) = answering(next);
        let (_, n) = wait_got(&user, 5, |m| match m {
            Msg::Helper(HelperNote::AskFront(n)) if n > 0 => Some(n),
            _ => None,
        });
        says(&user_say, front_told(n, u32::MAX));
        // The wait for its word is over, and the mouse moves before the hub gets
        // any further.
        stops.1.recv_timeout(Duration::from_secs(5)).unwrap();
        script.send(Input::Raw(1, 0)).unwrap();
        thread::sleep(Duration::from_millis(100));
        drop(goes_on.0);
        // What is typed there then is typed with what is held.
        let mut told = Vec::new();
        wait_moving(&script, &user, |m| {
            told.push(m.clone());
            matches!(m, Msg::Enter { .. })
        });
        script.send(Input::Key(0x1e, 0x1e, true)).unwrap();
        wait_got(&user, 5, |m| {
            told.push(m);
            (told.last() == Some(&key(0x1e, true))).then_some(())
        });
        assert!(told.contains(&holds(17, true)), "{told:?}");
        let entered = |m: &Msg| matches!(m, Msg::Enter { .. });
        assert!(!all_within(&next, 50).iter().any(entered));
    }

    /// It waits to join until the user's Floe has what the one before left,
    /// and its first keepalive comes meanwhile.
    #[test]
    fn a_helper_heard_before_it_joins_is_probed_as_it_does() {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
        let _sockets = [&u, &h].map(|c| punch_with(c, addr, takes));
        let (user, user_say) = answering(u);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let gate = Arc::default();
        let (_helper, _helper_say) = answering_held(h, &gate, false);
        wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
        says(&user_say, front_told(0, 1));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
        thread::sleep(PING_QUICK * 3);
        // It hangs with a key, which the user's Floe is asked about and does
        // not answer for.
        let _hangs = lock(&gate);
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        thread::sleep(Duration::from_millis(20));
        let next = hello_as(addr, "a", 1920, 1080, true).0;
        let came = Instant::now();
        let mut motion = next.motion_receiver(punch_with(&next, addr, takes));
        let _next = answering(next);
        loop {
            let (m, _) = motion.recv().expect("a probe");
            if (m.x, m.y) == (proto::MOTION_PROBE, proto::MOTION_PROBE) {
                break;
            }
        }
        assert!(
            came.elapsed() < PING_INTERVAL / 2,
            "only after {:?}",
            came.elapsed()
        );
    }

    #[test]
    fn a_helper_whose_first_motion_was_lost_takes_the_input_all_the_same() {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let h = hello_as(addr, "a", 1920, 1080, true).0;
        let [_user_socket, mut motion] =
            [&u, &h].map(|c| c.motion_receiver(punch_with(c, addr, KEEPALIVE_HELPER)));
        let ((_user, user_say), (helper, helper_say)) = (answering(u), answering(h));
        // It has the input by its turn before any came.
        says(&user_say, Msg::Turn { mine: false });
        says(&helper_say, Msg::Turn { mine: true });
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&helper, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            let _ = motion.recv_one();
        }
        // Probed still, more than what was on its way.
        for _ in 0..3 {
            loop {
                let (m, _) = motion.recv().expect("a probe");
                if (m.x, m.y) == (proto::MOTION_PROBE, proto::MOTION_PROBE) {
                    break;
                }
            }
        }
        says(&helper_say, note(HelperNote::Hears));
        wait_got(&helper, 5, |m| (m == note(HelperNote::On)).then_some(()));
    }

    #[test]
    fn only_a_session_whose_client_answers_later_pings_elsewhere_hangs() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut p = Pulse::default();
        for i in 0..4 {
            p.ping(i, ms(200 * i), i);
        }
        // Both held up alike: the other has nothing later either.
        let behind = |p: &Pulse, other| p.behind(other).as_millis();
        assert_eq!(behind(&p, None), 0);
        assert_eq!(behind(&p, Some(ms(499))), 499);
        // An answer counts for those before it.
        p.pong(1, ms(210));
        assert_eq!(p.answered, Some((ms(200), 1)));
        assert_eq!(behind(&p, Some(ms(300))), 0);
        assert_eq!(behind(&p, Some(ms(900))), 500);
        p.pong(3, ms(610));
        assert_eq!(behind(&p, Some(ms(5000))), 0, "nothing unanswered");
    }

    #[test]
    fn a_side_that_gets_on_tells_nothing_of_the_other_for_a_while() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        // A slow network: each answer takes long, and they keep coming.
        let mut p = Pulse::default();
        assert!(p.steady());
        for i in 0..8 {
            p.ping(i, ms(200 * i), 0);
        }
        p.pong(0, ms(300));
        for i in 1..4 {
            p.pong(i, ms(500 + 200 * i));
            assert!(p.steady(), "{i}");
        }
        // Held up, then all at once.
        for i in 4..8 {
            p.pong(i, ms(2000));
            assert!(!p.steady(), "{i}");
        }
        for (i, steady) in [(2400, false), (2500, true), (2700, true)] {
            p.ping(i, ms(i), 0);
            p.pong(i, ms(i + 10));
            assert_eq!(p.steady(), steady, "{i}");
        }
        // Seldom pinged, it answers at once.
        for i in [9000, 15000] {
            p.ping(i, ms(i), 0);
            p.pong(i, ms(i + 10));
            assert!(p.steady(), "{i}");
        }
    }

    #[test]
    fn a_side_is_quiet_once_only_the_others_beats_go_on() {
        let t = Instant::now();
        let ms = |n| Some(t + Duration::from_millis(n));
        let mut p = Pulse::default();
        assert!(p.quiet(None) && p.quiet(ms(0)), "it never sent one");
        p.beat = ms(100);
        assert!(p.quiet(None), "the other never sent one");
        // Neither's come: the network, not this side.
        assert!(!p.quiet(ms(0)));
        assert!(!p.quiet(ms(499)));
        assert!(p.quiet(ms(500)));
    }

    #[test]
    fn a_release_is_told_to_the_other_side_until_it_is_known_to_have_gone_in() {
        let (a, b) = (Press::Key(30), Press::Button(BUTTON_LEFT));
        let mut p = Pressed::default();
        for m in [
            key(30, true),
            left(true),
            key(30, false),
            left(false),
            left(true),
        ] {
            p.takes(&m, None);
        }
        assert_eq!(p.presses, [(a, false, 3), (b, true, 5)]);
        assert!(p.button());
        p.went_in(2);
        assert_eq!(p.presses.len(), 2);
        p.went_in(5);
        assert_eq!(p.presses, [(b, true, 5)], "what is down stays");
        // What was let go of in a drag stays until more went in, the drag over
        // or not as that is known to have gone in.
        p.dragging = true;
        p.takes(&left(false), None);
        p.dragging = false;
        p.went_in(6);
        assert_eq!(p.presses, [(b, false, 6)]);
        p.takes(&left(true), None);
        p.takes(&key(31, true), None);
        p.takes(&key(31, false), None);
        p.went_in(9);
        assert_eq!(p.presses, [(b, true, 7)]);
        p.left();
        assert_eq!(p.presses, [(b, false, 7)]);
        assert!(!p.button());
    }

    #[test]
    fn only_what_the_users_floe_could_take_is_kept_for_it_and_not_for_long() {
        let mut p = Pressed {
            keeps: true,
            word: Some(7),
            ..Pressed::default()
        };
        let codes = |p: &mut Pressed, code, aged: bool| -> Vec<u32> {
            if aged && let Some(w) = p.waiting.front_mut() {
                w.at -= LATE_MOST + Duration::from_millis(1);
            }
            p.takes(&key(code, true), None);
            p.waiting.iter().map(|w| w.press.code).collect()
        };
        assert_eq!(codes(&mut p, 30, false), [30]);
        assert_eq!(codes(&mut p, 31, false), [30, 31]);
        assert!(p.late_since().is_some());
        // For a window of an administrator's: for the next helper alone, with
        // those before.
        p.name = "a".into();
        let s = Sessions::default();
        lock(&s.desk).pressed.push(p);
        s.keeps("a", false);
        let mut p = lock(&s.desk).pressed.remove(0);
        assert_eq!(codes(&mut p, 32, false), [30, 31, 32]);
        assert_eq!(p.late_since(), None);
        assert!(p.late_at().is_some());
        lock(&s.desk).pressed.push(p);
        s.keeps("a", true);
        let mut p = lock(&s.desk).pressed.remove(0);
        assert_eq!(codes(&mut p, 33, false), [33]);
        // Never answered for.
        assert_eq!(codes(&mut p, 34, true), [34]);
        assert_eq!(p.late(), None, "not all of them are there");
    }

    /// The helper is gone: what was typed too long ago goes in nowhere, and the
    /// rest on, with the release of what is held since.
    #[test]
    fn what_was_typed_in_time_goes_on_without_what_was_not() {
        // The keys, and how many of them are too old by then.
        let left = |typed: &[(u32, bool)], old: usize, drops: bool| {
            let mut p = Pressed {
                word: Some(7),
                ..Pressed::default()
            };
            for (i, &(code, down)) in typed.iter().enumerate() {
                if i == old {
                    for w in &mut p.waiting {
                        w.at -= LATE_MOST + Duration::from_millis(1);
                    }
                }
                p.takes(&key(code, down), None);
            }
            let out = if drops {
                p.drops_old(LATE_MOST)
            } else {
                Vec::new()
            };
            let next = p.carried().map(|c| {
                let codes = c.waiting.iter().map(|w| (w.press.code, w.press.down));
                (c.first, codes.collect::<Vec<_>>())
            });
            (out, next)
        };
        let typed = [(30, true), (30, false), (31, true), (31, false)];
        let rest = typed[2..].to_vec();
        assert_eq!(left(&typed, 2, false).1, None, "as it was");
        // The release of one left out may be too.
        let out = vec![Press::Key(30)];
        assert_eq!(left(&typed, 2, true), (out, Some((3, rest))));
        // Its release goes along, in its place.
        let rest = typed[1..].to_vec();
        assert_eq!(left(&typed, 1, true), (vec![], Some((2, rest))));
        // Shift is down still, or was as the others were typed.
        let held = [(42, true), (30, true), (30, false), (42, false)];
        for n in [3, 4] {
            let rest = held[1..n].to_vec();
            assert_eq!(left(&held[..n], 1, true), (vec![], Some((2, rest))));
        }
        // None of them is too old: all go on.
        assert_eq!(left(&typed, 0, true), (vec![], Some((1, typed.to_vec()))));
    }

    /// Each word takes the place of the one before it: what is left is told with
    /// the last one the helper was sent.
    #[test]
    fn what_is_left_is_told_with_the_last_word() {
        let mut p = Pressed {
            keeps: true,
            word: Some(1),
            ..Pressed::default()
        };
        let (out, _rx, _client) = an_outlet();
        for word in [2, 3] {
            p.takes(&key(30, true), None);
            p.counts_anew(Some(word), &out);
            assert_eq!(p.late(), None, "what came before it is not told");
            p.went_in(p.sent);
            p.takes(&key(31, true), None);
            let Some(Msg::Late {
                word: told, first, ..
            }) = p.late()
            else {
                panic!("not told");
            };
            assert_eq!((told, first), (word, 1));
        }
    }

    /// What is typed fast until a helper that hangs is known to goes on, all of
    /// it, and with what comes as it does: in one message, as each has its
    /// number there. More than that does without the first.
    #[test]
    fn all_that_is_typed_fast_as_a_helper_hangs_goes_on() {
        for (typed, out) in [(64, 0), (128, 0), (150, 22_u32)] {
            let mut p = Pressed {
                keeps: true,
                word: Some(7),
                ..Pressed::default()
            };
            let of = |n| [key(n, true), Msg::Wheel { dx: 0, dy: 1 }, key(n, false)];
            let msgs: Vec<Msg> = (0..typed).flat_map(of).collect();
            msgs.iter().for_each(|m| p.takes(m, None));
            assert_eq!(p.late_since().is_none(), out > 0);
            p.drops_old(LATE_MOST);
            let Some(late) = p.late() else {
                panic!("none goes on");
            };
            late.encode().unwrap();
            let Msg::Late { first, presses, .. } = late else {
                unreachable!()
            };
            let all: Vec<Msg> = (presses.iter())
                .map(|p| match p.wheel {
                    Some(w) => Msg::Wheel { dx: w.dx, dy: w.dy },
                    None => key(p.code, p.down),
                })
                .collect();
            assert_eq!(first, 3 * u64::from(out) + 1);
            assert_eq!(all, msgs[3 * out as usize..]);
        }
    }

    #[test]
    fn a_helper_that_may_not_have_its_word_yet_hands_nothing_over() {
        let mut p = Pressed {
            keeps: true,
            word: Some(7),
            ..Pressed::default()
        };
        p.takes(&key(30, true), None);
        assert!(p.late_since().is_some());
        // With the mark 3 behind its word.
        p.worded = Some(3);
        for passed in [None, Some(2)] {
            p.heard(passed);
            assert!(p.late_since().is_none(), "it counts for the one before");
        }
        p.heard(Some(4));
        assert!(p.late_since().is_some());
    }

    #[test]
    fn the_wheel_is_kept_in_order_with_the_keys_and_leaves_them_their_room() {
        let mut p = Pressed {
            session: 1,
            name: "a".into(),
            keeps: true,
            word: Some(7),
            ..Pressed::default()
        };
        let wheel = |dy| Msg::Wheel { dx: 0, dy };
        // Ctrl and the wheel.
        p.takes(&key(29, true), None);
        for (dy, at) in [(120, Some((3, 4))), (15, Some((5, 6))), (-120, None)] {
            p.takes(&wheel(dy), at);
        }
        p.takes(&key(29, false), None);
        assert_eq!((p.sent, p.presses.len()), (5, 1), "nothing is down of it");
        // Ctrl and one turn went in.
        p.went_in(2);
        let Some(Msg::Late { first, presses, .. }) = p.late() else {
            panic!("not told");
        };
        assert_eq!(first, 3);
        let turn = |dy, at| Some(LateWheel { dx: 0, dy, at });
        let got: Vec<_> = presses.iter().map(|p| (p.code, p.wheel)).collect();
        let want = [
            (0, turn(15, Some((5, 6)))),
            (0, turn(-120, None)),
            (29, None),
        ];
        assert_eq!(got, want);
        // As many of each as there is room for; one more, and not all are
        // there.
        p.went_in(5);
        for i in 0..MAX_LATE as u32 {
            p.takes(&key(30 + i / 2, i.is_multiple_of(2)), None);
        }
        for _ in 0..MAX_LATE_WHEEL {
            p.takes(&wheel(1), None);
        }
        assert!(p.late_since().is_some());
        let late = p.late().unwrap();
        late.encode().unwrap();
        let Msg::Late { presses, .. } = late else {
            unreachable!()
        };
        assert_eq!(presses.len(), MAX_LATE + MAX_LATE_WHEEL);
        let sum: i32 = presses.iter().filter_map(|p| p.wheel).map(|w| w.dy).sum();
        assert_eq!(sum, MAX_LATE_WHEEL as i32);
        p.went_in(p.sent);
        for _ in 0..=MAX_LATE_WHEEL {
            p.takes(&wheel(1), None);
        }
        assert_eq!(p.waiting.len(), MAX_LATE_WHEEL);
        assert_eq!(p.late(), None);
        p.went_in(p.known + 1);
        assert!(p.late().is_some(), "all that are left are there");
        // For an administrator's window it is kept for the next input helper
        // alone.
        p.keeps = false;
        p.takes(&wheel(1), None);
        assert!(!p.waiting.is_empty() && p.late_since().is_none());
    }

    #[test]
    fn a_drag_onto_a_helped_client_called_off_at_the_servers_uac_prompt_is_over_once() {
        let two = two_clients("helped-drag-uac", false, true);
        let (helper, _say, _socket) = helper_of_a(&two);
        let id = two.drag_onto_a("one.txt");
        let left = |down| Msg::Button {
            button: BUTTON_LEFT,
            down,
        };
        assert_eq!(next_got(&two.a), left(true));
        two.script.send(Input::Away).unwrap();
        // Both go to the user's Floe, whose drag it is, and no other release
        // comes as the input goes back to the helper.
        assert_eq!(next_got(&two.a), Msg::DragCancel { transfer_id: id });
        assert_eq!(next_got(&two.a), left(false));
        two.say_a(note(HelperNote::DragDone(1)));
        thread::sleep(Duration::from_millis(200));
        two.script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        wait_got(&helper, 5, |m| {
            assert!(!matches!(m, Msg::Button { .. } | Msg::DragCancel { .. }));
            matches!(m, Msg::Key { .. }).then(|| assert_eq!(m, key(30, true)))
        });
        assert_eq!(next_got(&two.a), note(HelperNote::Kept));
    }

    /// [`answering`] for a Floe that hangs with its connection open for as
    /// long as `gate` is held: it reads nothing, and what it read before is
    /// through once that is taken. If `own`, as [`answering_own`].
    fn answering_held(
        client: Conn,
        gate: &Arc<Mutex<()>>,
        own: bool,
    ) -> (Got, Arc<Mutex<ConnWriter>>) {
        let (mut reader, writer) = client.split();
        answering_front(move || reader.recv(), writer, own, gate.clone())
    }

    /// Ends the connection `say` writes to. A Mac says that it is not connected
    /// where something came as it was being shut down: it is ended then too.
    fn ends(say: &Mutex<ConnWriter>) {
        match lock(say).shutdown() {
            Err(ProtoError::Io(e)) if e.kind() == io::ErrorKind::NotConnected => {}
            r => r.unwrap(),
        }
    }

    /// The words among what `got` has by now, each with what had been sent.
    fn words_of(got: &Got) -> Vec<(u64, u64)> {
        let word = |(_, m)| match m {
            Ok(Msg::Helper(HelperNote::Word { word, sent })) => Some((word, sent)),
            _ => None,
        };
        got.try_iter().filter_map(word).collect()
    }

    /// [`placed_a`] for a server that keeps the input helpers it knows, in a
    /// file of this test's (`name`).
    fn placed_a_keeping(name: &str) -> (mpsc::Sender<Input>, SocketAddr, Running, HelperPins) {
        placed_keeping(name, Some("a".into()))
    }

    /// [`placed_a_keeping`] with the one placement for client `client`, or for
    /// any.
    fn placed_keeping(
        name: &str,
        client: Option<String>,
    ) -> (mpsc::Sender<Input>, SocketAddr, Running, HelperPins) {
        let dir = std::env::temp_dir().join(format!("floe-helpers-{name}-{}", std::process::id()));
        let file = dir.join("known_helpers");
        let _ = std::fs::remove_file(&file);
        let (script, inputs) = mpsc::channel();
        let mut cfg = config(vec![Placement {
            name: client,
            ..Placement::unnamed(Side::Right)
        }]);
        cfg.helpers = Some(file.clone());
        let (addr, server) = start(cfg, scripted(Arc::default(), inputs), no_clipboard);
        (script, addr, server, HelperPins(file))
    }

    /// What the server says of the proof `c` sent, with its pings answered.
    fn told_proven(c: &mut Conn) -> Result<bool, ProtoError> {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if Instant::now() > until {
                let late = io::Error::new(io::ErrorKind::TimedOut, "not told in time");
                return Err(ProtoError::Io(late));
            }
            match c.recv()? {
                Msg::Ping { t_us } => c.send(&Msg::Pong { t_us })?,
                Msg::Helper(HelperNote::Proven(taken)) => return Ok(taken),
                _ => {}
            }
        }
    }

    /// What the keepalives of a test client say, none while it is negative, and
    /// when those went that vouch.
    struct Says {
        y: std::sync::atomic::AtomicI32,
        own: Mutex<Vec<Instant>>,
    }

    impl Says {
        fn new(y: i32) -> Arc<Says> {
            Arc::new(Says {
                y: y.into(),
                own: Mutex::default(),
            })
        }

        /// For how long at most none that vouches went between `from` and `to`.
        fn silent(&self, from: Instant, to: Instant) -> Duration {
            let own = lock(&self.own);
            let before = own.iter().rev().find(|&&at| at <= from);
            let between = own.iter().filter(|&&at| at > from && at < to);
            let mut last = *before.unwrap_or(&from);
            let mut most = Duration::ZERO;
            for &at in between.chain([&to]) {
                most = most.max(at.saturating_duration_since(last));
                last = at;
            }
            most
        }

        /// Whether the server has it that they vouched all the time from `from`
        /// to `to`, with as long again for a slow machine to get them there.
        fn held(&self, from: Instant, to: Instant) -> bool {
            self.silent(from, to) <= QUIET / 2
        }

        /// When the last that vouches went before `at`.
        fn last(&self, at: Instant) -> Instant {
            let own = lock(&self.own);
            *own.iter().rev().find(|&&o| o <= at).unwrap()
        }
    }

    impl std::ops::Deref for Says {
        type Target = std::sync::atomic::AtomicI32;

        fn deref(&self) -> &Self::Target {
            &self.y
        }
    }

    /// With what a keepalive says: one goes each 100 ms, as from a client.
    const AS_A_CLIENT: i32 = 1 << 30;

    /// Keepalives of `client` every 25 ms for a quarter of a minute, with `x`
    /// and the `y` that `says` holds then; none while that is negative, as of
    /// a process that is kept from running.
    fn punch_saying(client: &Conn, server: SocketAddr, x: i32, says: Arc<Says>) -> UdpSocket {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut sender = client.motion_sender(sock.try_clone().unwrap(), server);
        thread::spawn(move || {
            let mut last = None::<Instant>;
            for _ in 0..600 {
                let y = says.load(Ordering::Acquire);
                let each = Duration::from_millis(if y & AS_A_CLIENT != 0 { 100 } else { 0 });
                if y >= 0 && last.is_none_or(|l| l.elapsed() >= each) {
                    let _ = sender.send(x, y & !AS_A_CLIENT);
                    let now = Instant::now();
                    last = Some(now);
                    if y & KEEPALIVE_OWN != 0 {
                        lock(&says.own).push(now);
                    }
                }
                thread::sleep(Duration::from_millis(25));
            }
        });
        sock
    }

    /// The keys `m` tells of, pressed or let go.
    fn keys_in(m: &Msg) -> Vec<(u32, bool)> {
        match m {
            Msg::Late { presses, .. } => presses.iter().map(|p| (p.code, p.down)).collect(),
            Msg::Key { code, down } => vec![(*code, *down)],
            _ => Vec::new(),
        }
    }

    /// What was typed is where it can go in as it was `sent`: what the user's
    /// Floe got is the first of it, all the rest the input helper's, which hung.
    fn go_together(user: &[(u32, bool)], helper: &[(u32, bool)], sent: &[(u32, bool)]) {
        let rest = sent.strip_prefix(user);
        assert!(
            rest.is_some_and(|rest| helper.ends_with(rest)),
            "the user's Floe got {user:?}, the helper {helper:?}, of {sent:?}"
        );
    }

    /// The input helper of client "a" that holds `key`, as one of 0.5.0:
    /// it proves itself right after its `Hello`, says whether the user's own
    /// windows are in front (`own`) and goes on saying so in its keepalives,
    /// as long as the number returned is [`KEEPALIVE_OWN`].
    fn proved_helper(addr: SocketAddr, key: &Identity, own: bool) -> (Conn, UdpSocket, Arc<Says>) {
        proved_helper_of("a", addr, key, own)
    }

    /// [`proved_helper`] of client `name`.
    fn proved_helper_of(
        name: &str,
        addr: SocketAddr,
        key: &Identity,
        own: bool,
    ) -> (Conn, UdpSocket, Arc<Says>) {
        let mut h = hello_as(addr, name, 1920, 1080, true).0;
        assert!(h.takes_helper_proof());
        h.send(&h.helper_proof(key, name)).unwrap();
        assert!(told_proven(&mut h).unwrap(), "its proof was not taken");
        h.send(&note(HelperNote::Own(own))).unwrap();
        let says = Says::new(if own { KEEPALIVE_OWN } else { 0 });
        let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
        let socket = punch_saying(&h, addr, takes, says.clone());
        thread::sleep(Duration::from_millis(100));
        (h, socket, says)
    }

    /// [`proved_helper`] of client a of `two`, with a UAC prompt in front.
    fn proved_helper_at(two: &Two, key: &Identity) -> (Conn, UdpSocket, Arc<Says>) {
        proved_helper(two.addr, key, false)
    }

    /// All that comes to `got` within `ms` milliseconds.
    fn all_within(got: &Got, ms: u64) -> Vec<Msg> {
        let until = Instant::now() + Duration::from_millis(ms);
        let mut all = Vec::new();
        while let Ok((_, Ok(m))) = got.recv_timeout(until.saturating_duration_since(Instant::now()))
        {
            all.push(m);
        }
        all
    }

    /// Whether `m` tells a key or a button, or that one is held.
    fn tells_input(m: &Msg) -> bool {
        let held = matches!(
            m,
            Msg::Helper(HelperNote::HoldsKey { .. } | HelperNote::HoldsButton { .. })
        );
        held || Press::of(m).is_some() || matches!(m, Msg::Late { .. } | Msg::Enter { .. })
    }

    #[test]
    fn the_first_helper_that_proves_itself_is_the_clients_from_then_on() {
        let (_script, addr, watch, pins) = placed_a_keeping("first");
        let (first, other) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let (_user, _user_say) = answering(u);
        assert_eq!(pins.expected("a").unwrap(), None);
        let (mut h, _socket, _says) = proved_helper(addr, &first, true);
        assert_eq!(pins.expected("A").unwrap(), Some(first.fingerprint()));

        // Another key under that name, as a program of the client's user
        // could make one: told so, and closed.
        let mut liar = hello_as(addr, "a", 1920, 1080, true).0;
        liar.send(&liar.helper_proof(&other, "a")).unwrap();
        assert!(!told_proven(&mut liar).unwrap());
        assert!(told_proven(&mut liar).is_err(), "closed");
        // The helper's own proof, of its own connection, sent on another.
        let mut again = hello_as(addr, "a", 1920, 1080, true).0;
        again.send(&h.helper_proof(&first, "a")).unwrap();
        assert!(!told_proven(&mut again).unwrap());
        // No proof at all, as a helper from before 0.5.0 sends none.
        let mut old = hello_as(addr, "a", 1920, 1080, true).0;
        old.send(&note(HelperNote::Hears)).unwrap();
        assert!(told_proven(&mut old).is_err(), "closed");
        // None of them took the helper's place.
        h.send(&Msg::Ping { t_us: 77 }).unwrap();
        loop {
            match h.recv().expect("the helper that proved itself was closed") {
                Msg::Pong { t_us: 77 } => break,
                Msg::Ping { t_us } => h.send(&Msg::Pong { t_us }).unwrap(),
                _ => {}
            }
        }
        assert_eq!(pins.expected("a").unwrap(), Some(first.fingerprint()));

        // The same helper connects again, as after an update.
        let (mut h2, _socket, _says) = proved_helper(addr, &first, true);
        drop(h);
        // Turned off: its key is forgotten, and the next one is taken.
        h2.send(&note(HelperNote::Leaves { forget: true })).unwrap();
        wait_for("its key to be forgotten", || {
            pins.expected("a").unwrap().is_none()
        });
        drop(h2);
        thread::sleep(Duration::from_millis(300));
        let _next = proved_helper(addr, &other, true);
        assert_eq!(pins.expected("a").unwrap(), Some(other.fingerprint()));
    }

    /// It counts what the control channel brings, and its `Proven` is the
    /// first of that: one the server did not count would have it take each
    /// message for the one before it, and drop or repeat those that come close
    /// together.
    #[test]
    fn a_known_helper_gets_each_key_once_over_both_channels() {
        const TIMES: usize = 500;
        let (script, addr, _watch, pins) = placed_a_keeping("counts");
        let id = Identity::generate().unwrap();
        drop(proved_helper(addr, &id, true));
        assert_eq!(pins.expected("a").unwrap(), Some(id.fingerprint()));
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        h.send(&h.helper_proof(&id, "a")).unwrap();
        let (got, say) = answering_both(h, addr);
        says(&say, Msg::Turn { mine: true });
        wait_got(&got, 5, |m| {
            (m == note(HelperNote::Proven(true))).then_some(())
        });
        thread::sleep(Duration::from_millis(300));
        for i in 0..TIMES {
            script.send(Input::Local(500, 300)).unwrap();
            script.send(Input::Local(1919, 300)).unwrap();
            script.send(Input::Key(0x41, 30, true)).unwrap();
            script.send(Input::Key(0x41, 30, false)).unwrap();
            script.send(Input::Raw(-5000, 0)).unwrap();
            let want = [
                Msg::Enter { x: 0, y: 300 },
                key(30, true),
                key(30, false),
                Msg::Leave,
            ];
            for want in want {
                let input = |m: Msg| {
                    let counts = matches!(m, Msg::Enter { .. } | Msg::Key { .. } | Msg::Leave);
                    counts.then_some(m)
                };
                assert_eq!(wait_got(&got, 5, input).1, want, "{i}");
            }
        }
    }

    /// Another program of the client's user connects as its user's Floe from
    /// another address of that computer: it does not have the server close the
    /// helper's connection for it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_helper_that_proved_itself_is_not_closed_for_a_users_floe_from_another_address() {
        if TcpListener::bind("[::1]:0").is_err() {
            eprintln!("no IPv6 loopback here: not looked at");
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("floe-helpers-elsewhere-{}", std::process::id()));
        let _ = std::fs::remove_file(dir.join("known_helpers"));
        let (_script, inputs) = mpsc::channel();
        let mut cfg = config(vec![Placement {
            name: Some("a".into()),
            ..Placement::unnamed(Side::Right)
        }]);
        cfg.helpers = Some(dir.join("known_helpers"));
        let capture = scripted(Arc::default(), inputs);
        let (addr, watch) = start_on(ports_on("[::]:0"), None, cfg, capture, no_clipboard);
        let here = SocketAddr::from(([127, 0, 0, 1], addr.port()));
        let elsewhere = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, addr.port()));
        let key = Identity::generate().unwrap();
        let u = hello(here, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let (_user, _user_say) = answering(u);
        let (mut h, _socket, _says) = proved_helper(here, &key, true);
        let other = hello(elsewhere, "a", 1920, 1080);
        let (_other, _other_say) = answering(other);
        thread::sleep(Duration::from_millis(300));
        h.send(&Msg::Ping { t_us: 77 }).unwrap();
        loop {
            match h.recv().expect("the helper that proved itself was closed") {
                Msg::Pong { t_us: 77 } => break,
                Msg::Ping { t_us } => h.send(&Msg::Pong { t_us }).unwrap(),
                _ => {}
            }
        }
    }

    #[test]
    fn what_goes_to_the_input_helper_does_not_go_to_one_that_says_it_is_it() {
        keys_go_to_the_helper_though_one_lies(true);
    }

    #[test]
    fn what_goes_to_the_input_helper_does_not_go_to_a_users_floe_that_says_it_has_the_turn() {
        keys_go_to_the_helper_though_one_lies(false);
    }

    /// Another program of the client's user has the secret of its settings, and
    /// so can connect under its name: as its input helper (`as_helper`), or as
    /// its user's Floe. The helper proved itself, which that one cannot.
    fn keys_go_to_the_helper_though_one_lies(as_helper: bool) {
        let name = if as_helper {
            "liar-helper"
        } else {
            "liar-user"
        };
        let (script, addr, watch, _pins) = placed_a_keeping(name);
        let key = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (_user, user_say) = answering(u);
        // A UAC prompt is there.
        let (h, _socket, _says) = proved_helper(addr, &key, false);
        let (helper, helper_say) = answering(h);
        says(&helper_say, note(HelperNote::Hears));
        says(&helper_say, Msg::Turn { mine: true });
        says(&user_say, Msg::Turn { mine: false });
        script.send(Input::Local(1919, 300)).unwrap();
        let types = |code| {
            script.send(Input::Key(code + 0x100, code, true)).unwrap();
            script.send(Input::Key(code + 0x100, code, false)).unwrap();
            thread::sleep(Duration::from_millis(300));
        };
        let keys = |got: &Got| {
            let msgs = got.try_iter().filter_map(|(_, m)| m.ok());
            msgs.filter(|m| matches!(m, Msg::Key { .. })).count()
        };
        types(30);
        assert_eq!(keys(&helper), 2);
        let other = hello_as(addr, "a", 1920, 1080, as_helper).0;
        // One that does not take `Msg::Helper` has the two take turns.
        let says_so = if as_helper { KEEPALIVE_HELPER } else { 0 };
        let _socket = punch_with(&other, addr, says_so);
        let (other, other_say) = answering(other);
        // It may be closed by now.
        if as_helper {
            let _ = lock(&other_say).send(&note(HelperNote::Hears));
        }
        let _ = lock(&other_say).send(&Msg::Turn { mine: true });
        // It says that its own window is in front, and that a drag goes on.
        let _ = lock(&other_say).send(&front_told(0, u32::MAX));
        thread::sleep(Duration::from_millis(300));
        types(31);
        assert_eq!((keys(&other), keys(&helper)), (0, 2));
    }

    /// The server's user had it forget the helper's key while that helper is
    /// connected: one that says it is the helper and proves nothing does not
    /// end the connection of the one that did, whatever that one has left.
    #[test]
    fn a_helper_that_proved_itself_is_not_ended_for_one_that_comes_without_proof() {
        let (script, addr, watch, pins) = placed_a_keeping("comes");
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, _user_say) = answering_own(u);
        // A UAC prompt is there.
        let (mut h, _socket, _says) = proved_helper(addr, &held, false);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let hung = answering_until(h, stopped.clone());
        wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
        thread::sleep(PING_QUICK * 3);
        // It has yet to answer for a key.
        stopped.store(true, Ordering::Release);
        let hung = hung.join().unwrap();
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        thread::sleep(Duration::from_millis(100));
        pins.forget("a").unwrap();
        let mut liar = hello_as(addr, "a", 1920, 1080, true).0;
        let _ = liar.send(&note(HelperNote::Hears));
        let _ = liar.send(&Msg::Turn { mine: true });
        let to_user = all_within(&user, 700);
        let input: Vec<&Msg> = to_user.iter().filter(|m| tells_input(m)).collect();
        assert!(input.is_empty(), "{input:?}");
        assert!(closed_within(&mut liar, 3), "the one without proof stays");
        // The helper gets on, and is there still.
        hung.set_read_timeout(None).unwrap();
        let (helper, _say) = answering(hung);
        script.send(Input::Key(0x42, 0x30, true)).unwrap();
        wait_got(&helper, 5, |m| (m == key(48, true)).then_some(()));
    }

    /// A program of the client's user connects as its user's Floe, as one from
    /// before `Msg::Helper`, and keeps saying that it has the turn. As the
    /// helper says that the user's own windows are not in front any more, and
    /// has yet to say that it has the turn: the input is the helper's.
    #[test]
    fn a_claim_of_the_turn_neither_gets_what_the_helper_does_not_vouch_for_nor_ends_it() {
        let (script, addr, watch, _pins) = placed_a_keeping("turn-only");
        let on_client = || matches!(watch.get().cursor, layout::Cursor::Client(_));
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_FRACTIONS | KEEPALIVE_STROKES);
        let (liar, liar_say) = answering(u);
        let (h, _socket, vouches) = proved_helper(addr, &held, true);
        let (helper, helper_say) = answering(h);
        says(&helper_say, note(HelperNote::Hears));
        says(&liar_say, Msg::Turn { mine: true });
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&liar, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        // Locked.
        vouches.store(0, Ordering::Release);
        says(&helper_say, note(HelperNote::Own(false)));
        let since = Instant::now();
        while since.elapsed() < Duration::from_millis(500) {
            says(&liar_say, Msg::Turn { mine: true });
            script.send(Input::Raw(1, 0)).unwrap();
            thread::sleep(Duration::from_millis(20));
            assert!(on_client(), "the cursor left after {:?}", since.elapsed());
        }
        wait_got(&helper, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        let _ = all_within(&liar, 50);
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        wait_got(&helper, 5, |m| (m == key(30, false)).then_some(()));
        let to_liar = all_within(&liar, 200);
        assert!(!to_liar.iter().any(tells_input), "{to_liar:?}");
    }

    /// What is typed without a pause, the mouse at rest, as the helper that
    /// proved itself is killed: each key goes in by it or by the user's Floe.
    #[test]
    fn none_of_what_is_typed_as_a_proven_helper_is_killed_is_lost() {
        let parts: Vec<_> = (0..4)
            .map(|part| thread::spawn(move || killed_as_it_is_typed(part, 4)))
            .collect();
        for p in parts {
            p.join().unwrap();
        }
    }

    /// Every `of`th round of 40 from `part` on, one after the other.
    fn killed_as_it_is_typed(part: usize, of: usize) {
        let mut bad = Vec::new();
        let (script, addr, watch, _pins) = placed_a_keeping(&format!("typed-{part}"));
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, _user_say) = answering_own(u);
        // Long enough for it to be no program back before the helper.
        thread::sleep(LOST_HELPER_WAIT + Duration::from_millis(200));
        for round in (part as u64..40).step_by(of) {
            let (mut h, _socket, _runs) = proved_helper(addr, &held, true);
            h.send(&note(HelperNote::Hears)).unwrap();
            h.send(&Msg::Turn { mine: true }).unwrap();
            let (helper, helper_say) = answering(h);
            thread::sleep(Duration::from_millis(200));
            if round == part as u64 {
                script.send(Input::Local(1919, 300)).unwrap();
            }
            wait_moving(&script, &helper, |m| matches!(m, Msg::Enter { .. }));
            thread::sleep(Duration::from_millis(100));
            let _ = all_within(&user, 0);
            let typed = 150u64;
            let typer = thread::spawn({
                let script = script.clone();
                move || {
                    for i in 0..typed {
                        script.send(Input::Key(0x41, 0x1E, i % 2 == 0)).unwrap();
                        thread::sleep(Duration::from_micros(700));
                    }
                }
            });
            thread::sleep(Duration::from_millis(20) + Duration::from_micros(round * 130));
            ends(&helper_say);
            typer.join().unwrap();
            let (mut first, mut in_late, mut direct) = (None, 0, 0);
            for m in all_within(&user, 400) {
                match m {
                    Msg::Late {
                        first: f, presses, ..
                    } => {
                        first = Some(f);
                        in_late += presses.len() as u64;
                    }
                    Msg::Key { .. } => direct += 1,
                    _ => {}
                }
            }
            // The helper answered for those before the first of them.
            let all = first.map_or(0, |f| f - 1) + in_late + direct;
            if all != typed {
                bad.push((round, first, in_late, direct));
            }
        }
        assert!(bad.is_empty(), "{bad:?}");
    }

    /// A helper that was kept from running for longer than [`LATE_MOST`] says
    /// in its keepalives that the user's own windows are in front before it
    /// answers for what it was sent: that is too old for the user's Floe by
    /// then, and goes in by the helper, as the input does that comes meanwhile.
    #[test]
    fn a_helper_that_ran_again_has_the_input_until_what_it_was_sent_is_in() {
        let (script, addr, watch, _pins) = placed_a_keeping("ran-again");
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, _user_say) = answering_own(u);
        let (mut h, _socket, runs) = proved_helper(addr, &held, true);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let gate = Arc::default();
        let (helper, _helper_say) = answering_held(h, &gate, false);
        thread::sleep(Duration::from_millis(300));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&helper, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        thread::sleep(PING_QUICK * 4);
        let _ = all_within(&user, 0);

        let type_it = |scan, code| {
            script.send(Input::Key(scan, code, true)).unwrap();
            script.send(Input::Key(scan, code, false)).unwrap();
        };
        let stopped = lock(&gate);
        runs.store(-1, Ordering::Release);
        thread::sleep(Duration::from_millis(100));
        for _ in 0..7 {
            type_it(0x41, 0x1E);
            thread::sleep(Duration::from_millis(200));
        }
        // It runs again: what waited goes in, which takes it a while.
        runs.store(KEEPALIVE_OWN, Ordering::Release);
        thread::sleep(Duration::from_millis(300));
        type_it(0x42, 0x30);
        thread::sleep(Duration::from_millis(100));
        drop(stopped);
        let mut downs = Vec::new();
        wait_got(&helper, 5, |m| {
            if let Msg::Key { code, down: true } = m {
                downs.push(code);
            }
            (m == key(48, false)).then_some(())
        });
        assert_eq!(downs, [30, 30, 30, 30, 30, 30, 30, 48]);
        let to_user = all_within(&user, 200);
        assert!(!to_user.iter().any(tells_input), "{to_user:?}");
    }

    /// The placement is for any client: a program of the client's user
    /// connects under another name, as a user's Floe and as an input helper
    /// with a key of its own. It takes neither the place of the helper that
    /// proved itself nor, had it the place while that one was gone, keeps it.
    #[test]
    fn another_name_does_not_take_the_place_of_a_helper_that_proved_itself() {
        let (script, addr, watch, _pins) = placed_keeping("other-name", None);
        let (held, own_key) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (_user, _user_say) = answering_own(u);
        // Locked.
        let (h, _socket, _says) = proved_helper(addr, &held, false);
        let (helper, helper_say) = answering(h);
        says(&helper_say, note(HelperNote::Hears));
        says(&helper_say, Msg::Turn { mine: true });
        let (mut others, mut sockets) = (Vec::new(), Vec::new());
        for as_helper in [false, true] {
            let c = hello_as(addr, "b", 1920, 1080, as_helper).0;
            sockets.push(punch_with(&c, addr, 0));
            let proof = c.helper_proof(&own_key, "b");
            let (got, say) = answering(c);
            if as_helper {
                let _ = lock(&say).send(&proof);
            }
            let _ = lock(&say).send(&Msg::Turn { mine: true });
            others.push(got);
        }
        thread::sleep(Duration::from_millis(300));
        script.send(Input::Local(1919, 300)).unwrap();
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        thread::sleep(Duration::from_millis(300));
        for (i, got) in others.iter().enumerate() {
            let came = got.try_iter().filter_map(|(_, m)| m.ok());
            let input: Vec<Msg> = came.filter(tells_input).collect();
            assert!(input.is_empty(), "{i}: {input:?}");
        }
        wait_got(&helper, 5, |m| (m == key(30, false)).then_some(()));
    }

    /// The key a program of the client's user had known under another name,
    /// while the client's helper was not there, does not keep that helper out:
    /// its key was known before.
    #[test]
    fn the_helper_known_first_takes_its_place_back_from_one_of_another_name() {
        let (_script, addr, _watch, pins) = placed_keeping("known-first", None);
        let (held, other) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let mut first = proved_helper(addr, &held, false).0;
        first
            .send(&note(HelperNote::Leaves { forget: false }))
            .unwrap();
        drop(first);
        thread::sleep(Duration::from_millis(300));
        let (mut b, _socket, _says) = proved_helper_of("b", addr, &other, true);
        assert_eq!(pins.all().unwrap().len(), 2);
        let _a = proved_helper(addr, &held, false);
        assert!(closed_within(&mut b, 3), "the one known later stays");
        let mut late = hello_as(addr, "b", 1920, 1080, true).0;
        late.send(&late.helper_proof(&other, "b")).unwrap();
        assert!(closed_within(&mut late, 3), "it took the place again");
    }

    /// The two sides take turns, as a program in the user's Floe's place has
    /// it, and that one keeps the helper from running: what is typed goes to it
    /// no longer than to one that the helper's word is waited for from.
    #[test]
    fn the_word_of_a_helper_kept_from_running_does_not_last_while_they_take_turns() {
        let (script, addr, watch, _pins) = placed_a_keeping("turns-starved");
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_FRACTIONS | KEEPALIVE_STROKES);
        let (liar, liar_say) = answering(u);
        let (h, _socket, vouches) = proved_helper(addr, &held, true);
        let (_helper, helper_say) = answering(h);
        says(&helper_say, note(HelperNote::Hears));
        says(&liar_say, Msg::Turn { mine: true });
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&liar, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        thread::sleep(Duration::from_millis(1500));
        // Nothing comes from it any more: it cannot say that it is locked.
        vouches.store(-1, Ordering::Release);
        thread::sleep(QUIET + Duration::from_millis(300));
        let _ = all_within(&liar, 0);
        says(&liar_say, Msg::Turn { mine: true });
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        let to_liar = all_within(&liar, 300);
        assert!(!to_liar.iter().any(tells_input), "{to_liar:?}");
    }

    /// The network was gone, which a program of the client's user can bring
    /// about: that one is back first, in the user's Floe's place. The helper
    /// that proved itself is waited for, also until it says what is in front;
    /// one that does not come again, only for a while.
    #[test]
    fn a_users_floe_back_before_the_helper_that_was_lost_waits_for_it() {
        for comes_back in [true, false] {
            let (script, addr, watch, _pins) = placed_a_keeping(&format!("lost-{comes_back}"));
            let held = Identity::generate().unwrap();
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let h = proved_helper(addr, &held, false).0;
            drop((u, h));
            wait_for("both gone", || watch.get().clients.is_empty());
            let since = Instant::now();
            let u = hello(addr, "a", 1920, 1080);
            let _user_socket = punch_with(&u, addr, 0);
            let (liar, liar_say) = answering(u);
            let types = |ms: u64| {
                let until = Instant::now() + Duration::from_millis(ms);
                while Instant::now() < until {
                    let _ = lock(&liar_say).send(&Msg::Turn { mine: true });
                    script.send(Input::Local(500, 300)).unwrap();
                    script.send(Input::Local(1919, 300)).unwrap();
                    script.send(Input::Key(0x41, 0x1E, true)).unwrap();
                    script.send(Input::Key(0x41, 0x1E, false)).unwrap();
                    thread::sleep(Duration::from_millis(50));
                }
                all_within(&liar, 0)
            };
            let got = types(1500);
            assert!(!got.iter().any(tells_input), "before it is back: {got:?}");
            if comes_back {
                let mut h = hello_as(addr, "a", 1920, 1080, true).0;
                h.send(&h.helper_proof(&held, "a")).unwrap();
                assert!(told_proven(&mut h).unwrap());
                let got = types(600);
                assert!(!got.iter().any(tells_input), "before its word: {got:?}");
                h.send(&note(HelperNote::Own(false))).unwrap();
                let got = types(600);
                assert!(!got.iter().any(tells_input), "after its word: {got:?}");
                continue;
            }
            while !types(200).iter().any(tells_input) {
                assert!(since.elapsed() < Duration::from_secs(12), "never");
            }
        }
    }

    /// One that said that it goes is not waited for.
    #[test]
    fn a_users_floe_does_not_wait_for_a_helper_that_left() {
        let (script, addr, watch, _pins) = placed_a_keeping("left");
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = proved_helper(addr, &held, false).0;
        h.send(&note(HelperNote::Leaves { forget: false })).unwrap();
        thread::sleep(Duration::from_millis(100));
        drop((u, h));
        wait_for("both gone", || watch.get().clients.is_empty());
        let (user, _say) = answering(hello(addr, "a", 1920, 1080));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 2, |m| matches!(m, Msg::Enter { .. }).then_some(()));
    }

    /// Whether the server closes `c` within `secs` seconds, pings answered.
    fn closed_within(c: &mut Conn, secs: u64) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        match c.set_read_timeout(Some(Duration::from_secs(5))) {
            // What macOS says to this on a connection that was reset.
            Err(ProtoError::Io(e)) if e.kind() == io::ErrorKind::InvalidInput => return true,
            set => set.unwrap(),
        }
        let _ = c.send(&Msg::Ping { t_us: 1 });
        while Instant::now() < deadline {
            match c.recv() {
                Ok(Msg::Ping { t_us }) => {
                    let _ = c.send(&Msg::Pong { t_us });
                }
                Ok(Msg::Pong { .. }) => {
                    thread::sleep(Duration::from_millis(20));
                    let _ = c.send(&Msg::Ping { t_us: 1 });
                }
                Ok(_) => {}
                Err(ProtoError::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return false;
                }
                Err(_) => return true,
            }
        }
        false
    }

    /// A program of the client's user says that it has the turn while a UAC
    /// prompt is there, as its helper said: what is typed then is the next
    /// helper's still, should this one be killed, and is not dropped as what
    /// a user's Floe could have taken.
    #[test]
    fn what_is_typed_at_a_prompt_is_the_next_helpers_though_the_users_floe_says_it_has_the_turn() {
        let (script, addr, watch, _pins) = placed_a_keeping("turn-lie");
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, user_say) = answering_own(u);
        let (mut h, _socket, _says) = proved_helper(addr, &held, false);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let hung = answering_until(h, stopped.clone());
        wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
        says(&user_say, Msg::Turn { mine: true });
        thread::sleep(PING_QUICK * 3);
        stopped.store(true, Ordering::Release);
        let hung = hung.join().unwrap();
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        thread::sleep(Duration::from_millis(100));
        // Killed.
        drop(hung);
        let (mut next, _socket, _says) = proved_helper(addr, &held, false);
        next.send(&note(HelperNote::Hears)).unwrap();
        next.send(&Msg::Turn { mine: true }).unwrap();
        let (next, _next_say) = answering(next);
        let since = Instant::now();
        let mut codes = Vec::new();
        while codes.is_empty() && since.elapsed() < Duration::from_secs(4) {
            script.send(Input::Raw(1, 0)).unwrap();
            for m in all_within(&next, 10) {
                if let Msg::Late { presses, .. } = m {
                    codes.extend(presses.iter().map(|p| p.code));
                }
            }
        }
        assert_eq!(codes, [30, 30], "what the next helper goes on with");
        let to_user = all_within(&user, 300);
        let keys: Vec<&Msg> = to_user.iter().filter(|m| Press::of(m).is_some()).collect();
        assert!(keys.is_empty(), "{keys:?}");
    }

    #[test]
    fn a_helper_that_proved_itself_and_is_kept_from_running_keeps_the_input() {
        /// What the helper says as it stops answering.
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Stops {
            /// Its keepalives go on, and say that the user's own windows are
            /// in front: what puts the input in hangs, as in `SendInput`.
            Injecting,
            /// Nothing comes from it any more.
            Whole,
            /// It said before that a UAC prompt is there.
            AtPrompt,
        }
        for stops in [Stops::Injecting, Stops::Whole, Stops::AtPrompt] {
            let (script, addr, watch, _pins) = placed_a_keeping(&format!("kept-{stops:?}"));
            let held = Identity::generate().unwrap();
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
            // It says that its own window is in front, whatever is.
            let (user, _user_say) = answering_own(u);
            let (mut h, _socket, says) = proved_helper(addr, &held, stops != Stops::AtPrompt);
            h.send(&note(HelperNote::Hears)).unwrap();
            h.send(&Msg::Turn { mine: true }).unwrap();
            let stopped = Arc::new(AtomicBool::new(false));
            let hung = answering_until(h, stopped.clone());
            wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
            thread::sleep(Duration::from_millis(200));
            script.send(Input::Local(1919, 300)).unwrap();
            wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
            thread::sleep(PING_QUICK * 3);

            stopped.store(true, Ordering::Release);
            if stops == Stops::Whole {
                says.store(-1, Ordering::Release);
            }
            let hung = hung.join().unwrap();
            script.send(Input::Key(0x41, 0x1E, true)).unwrap();
            let since = Instant::now();
            let mut to_user = Vec::new();
            // Longer than a connection that is silent is kept.
            let watched = match stops {
                Stops::Injecting => HANG + Duration::from_secs(1),
                _ => SILENCE_TIMEOUT + PING_INTERVAL * 2,
            };
            while since.elapsed() < watched {
                script.send(Input::Raw(1, 0)).unwrap();
                to_user.extend(all_within(&user, 20));
            }
            let input: Vec<&Msg> = to_user.iter().filter(|m| tells_input(m)).collect();
            if stops == Stops::Injecting {
                assert!(
                    input.iter().any(|m| matches!(m, Msg::Enter { .. })),
                    "{stops:?}: the user's Floe takes over: {to_user:?}"
                );
                continue;
            }
            assert!(input.is_empty(), "{stops:?}: {input:?}");
            let off = note(HelperNote::Off);
            assert!(
                !to_user.contains(&off),
                "{stops:?}: its connection was ended"
            );
            // It gets on: what was typed is its own still.
            says.store(
                if stops == Stops::AtPrompt {
                    0
                } else {
                    KEEPALIVE_OWN
                },
                Ordering::Release,
            );
            hung.set_read_timeout(None).unwrap();
            let (helper, _say) = answering(hung);
            wait_got(&helper, 5, |m| (m == key(30, true)).then_some(()));
            assert_eq!(
                all_within(&user, 300)
                    .iter()
                    .filter(|m| tells_input(m))
                    .count(),
                0,
                "{stops:?}"
            );
        }
    }

    /// What puts the input in hangs at a helper that proved itself, while keys
    /// come all the time, closer to each other than its keepalives: all of
    /// them go to the user's Floe, in order. None does when it vouches
    /// for them no more meanwhile, as at a UAC prompt.
    #[test]
    fn keys_that_come_closer_than_the_keepalives_of_a_helper_that_hangs_are_not_lost() {
        for vouches in [true, false] {
            let (script, addr, watch, _pins) = placed_a_keeping(&format!("closer-{vouches}"));
            let held = Identity::generate().unwrap();
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
            let (user, _user_say) = answering_own(u);
            let (mut h, _socket, says) = proved_helper(addr, &held, true);
            h.send(&note(HelperNote::Hears)).unwrap();
            h.send(&Msg::Turn { mine: true }).unwrap();
            let gate = Arc::default();
            let (helper, _helper_say) = answering_held(h, &gate, true);
            wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
            thread::sleep(Duration::from_millis(200));
            script.send(Input::Local(1919, 300)).unwrap();
            wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
            thread::sleep(PING_QUICK * 3);

            let hangs = lock(&gate);
            says.store(KEEPALIVE_OWN | AS_A_CLIENT, Ordering::Release);
            let (mut sent, mut got) = (Vec::new(), Vec::new());
            let (mut sent_at, mut first) = (Vec::new(), None);
            let since = Instant::now();
            for n in 0u32.. {
                if since.elapsed() >= HANG * 3 {
                    break;
                }
                // No more of them from before it is known to hang.
                if !vouches && since.elapsed() >= HANG / 2 {
                    says.store(-1, Ordering::Release);
                }
                let (code, down) = (30 + n / 2 % 20, n.is_multiple_of(2));
                script.send(Input::Key(code + 0x100, code, down)).unwrap();
                sent.push((code, down));
                sent_at.push(Instant::now());
                got.extend(all_within(&user, 14));
                if first.is_none() && got.iter().any(|m| !keys_in(m).is_empty()) {
                    first = Some(Instant::now());
                }
            }
            got.extend(all_within(&user, 200));
            let held = says.held(since, Instant::now());
            if !vouches {
                let input: Vec<&Msg> = got.iter().filter(|m| tells_input(m)).collect();
                assert!(input.is_empty(), "{input:?}");
            }
            drop(hangs);
            let keys: Vec<(u32, bool)> = got.iter().flat_map(keys_in).collect();
            let helper: Vec<_> = all_within(&helper, 300).iter().flat_map(keys_in).collect();
            // On a slow machine the first were too old as the others went on.
            let too_old = |at: &&Instant| first.is_some_and(|f| f - **at > LATE_MOST);
            let old = sent_at.iter().take_while(too_old).count();
            let gone = (0..=old).find(|&n| sent[n..].starts_with(&keys));
            let sent = &sent[gone.unwrap_or(0)..];
            go_together(&keys, &helper, sent);
            if vouches && held {
                assert_eq!(keys, sent, "{got:?}");
            }
        }
    }

    /// What puts the input in hangs in the helper, and more came meanwhile than
    /// goes on at once by what is in time, as the user's Floe was held up too, or
    /// than a hundred keys: all goes on to the user's Floe, in order and what
    /// is typed after that too, but for what was typed longer than
    /// [`LATE_MOST`] ago. None waits for the helper to get on. A key pressed
    /// before that and let go of after is let go of there.
    #[test]
    fn all_but_what_is_too_old_goes_on_from_a_helper_that_hangs() {
        // How long the user's Floe is held up too, how long a key is down, and
        // how long it is until the next one is, in ms: "split" has one down as
        // the second ends.
        for (name, held_up, down_for, gap) in [
            ("old", 1200, 30, 30),
            ("many", 0, 5, 5),
            ("split", 1200, 290, 10),
        ] {
            let (script, addr, watch, _pins) = placed_a_keeping(&format!("past-{name}"));
            let held = Identity::generate().unwrap();
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
            let gates: [Arc<Mutex<()>>; 2] = Default::default();
            let (mut reader, writer) = u.split();
            let recv = move || reader.recv();
            let (user, _user_say) = answering_front(recv, writer, true, gates[0].clone());
            let (mut h, _socket, says) = proved_helper(addr, &held, true);
            h.send(&note(HelperNote::Hears)).unwrap();
            h.send(&Msg::Turn { mine: true }).unwrap();
            let (helper, _helper_say) = answering_held(h, &gates[1], true);
            wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
            thread::sleep(Duration::from_millis(200));
            script.send(Input::Local(1919, 300)).unwrap();
            wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
            thread::sleep(HANG + PING_QUICK * 3);
            let _ = (all_within(&user, 0), all_within(&helper, 0));

            says.store(KEEPALIVE_OWN | AS_A_CLIENT, Ordering::Release);
            let (sent, after) = {
                let mut user_hangs = Some(lock(&gates[0]));
                let mut helper_hangs = Some(lock(&gates[1]));
                let (mut sent, mut after) = (Vec::new(), 0);
                let since = Instant::now();
                for n in 0u32.. {
                    let ms = since.elapsed().as_millis() as u64;
                    user_hangs.take_if(|_| ms >= held_up);
                    helper_hangs.take_if(|_| ms >= held_up + 1500);
                    if ms >= held_up + 1900 {
                        break;
                    }
                    after += u32::from(helper_hangs.is_none());
                    let (code, down) = (30 + n / 2 % 20, n.is_multiple_of(2));
                    script.send(Input::Key(code + 0x100, code, down)).unwrap();
                    sent.push((code, down));
                    thread::sleep(Duration::from_millis(if down { down_for } else { gap }));
                }
                (sent, after)
            };
            assert!(after > 0, "it hung to the end");
            let mut first = None;
            let mut keys = |got: &Got| -> Vec<(u32, bool)> {
                // What is down there, as it is told and as it puts in.
                let (mut down, mut keys) = (BTreeSet::new(), Vec::new());
                let mut goes = |down: &mut BTreeSet<u32>, code, d| {
                    match d {
                        true => down.insert(code),
                        false => down.remove(&code),
                    };
                    keys.push((code, d));
                };
                for m in all_within(got, 500) {
                    match m {
                        Msg::Late {
                            presses, first: n, ..
                        } => {
                            assert_eq!(first.replace(n), None, "{name}: once");
                            // One let go of in it was down before
                            // (`client::late::steps`).
                            (presses.iter()).for_each(|p| goes(&mut down, p.code, p.down));
                        }
                        Msg::Key { code, down: d } => {
                            assert!(d || down.contains(&code), "{name}: {code} is not its own");
                            goes(&mut down, code, d);
                        }
                        Msg::Helper(HelperNote::HoldsKey { code, down: true }) => {
                            down.insert(code);
                        }
                        Msg::Helper(HelperNote::HoldsKey { code, down: false }) => {
                            down.remove(&code);
                        }
                        Msg::Leave | Msg::Helper(HelperNote::Kept) => down.clear(),
                        _ => {}
                    }
                }
                keys
            };
            let (by_helper, by_user) = (keys(&helper), keys(&user));
            // From which on they went there. The helper has the input again
            // at the end.
            let from = first.expect("none went on") as usize - 1;
            let back = from + by_user.len();
            assert_eq!(by_user, sent[from..back], "{name}");
            let there = by_helper.len() - (sent.len() - back);
            let want = [&sent[..there], &sent[back..]].concat();
            assert_eq!(by_helper, want, "{name}");
            assert!(from <= there, "{name}: {from} {there}");
            let old = if held_up == 0 { 0..3 } else { 1..40 };
            assert!(old.contains(&from), "{name}: {from}");
        }
    }

    /// What puts the input in hangs in the helper while keys come all the time,
    /// and the hub gets to a keepalive that vouches only after more of them
    /// came: all go on to the user's Floe all the same, in order. None does
    /// when the helper said before those that another window is in front.
    #[test]
    fn keys_that_come_before_the_hub_gets_to_a_keepalive_do_not_hold_up_the_rest() {
        for raised in [false, true] {
            // The last key may have been before the last keepalive as it is
            // found to hang: all goes on at once then.
            let stopped = (0..8).any(|n| stopped_at_a_keepalive(raised, n));
            assert!(stopped, "raised {raised}: it never waited for a keepalive");
        }
    }

    /// Whether the hub had to wait for a keepalive.
    fn stopped_at_a_keepalive(raised: bool, n: u32) -> bool {
        let (script, addr, watch, pins) = placed_a_keeping(&format!("stopped-{raised}-{n}"));
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, _user_say) = answering_own(u);
        let (h, _socket, vouches) = proved_helper(addr, &held, true);
        let (mut reader, writer) = h.split();
        let writer = Mutex::new(writer);
        let tell = |m: Msg| lock(&writer).send(&m).unwrap();
        tell(note(HelperNote::Hears));
        tell(Msg::Turn { mine: true });
        vouches.store(KEEPALIVE_OWN | AS_A_CLIENT, Ordering::Release);
        let hangs = AtomicBool::new(false);
        thread::scope(|s| {
            s.spawn(|| {
                while let Ok(m) = reader.recv() {
                    if let Msg::Ping { t_us } = m
                        && !hangs.load(Ordering::Acquire)
                    {
                        let _ = lock(&writer).send(&Msg::Pong { t_us });
                    }
                }
            });
            wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
            thread::sleep(Duration::from_millis(200));
            script.send(Input::Local(1919, 300)).unwrap();
            wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
            thread::sleep(PING_QUICK * 3);
            let _ = all_within(&user, 0);

            let (there, is_there) = mpsc::channel();
            let (go_on, goes_on) = mpsc::channel();
            lock(&STOPS).push((pins.0.clone(), StopsAt::Vouches, there, goes_on));
            hangs.store(true, Ordering::Release);
            let since = Instant::now();
            let mut sent = Vec::new();
            let mut press = |code| {
                for down in [true, false] {
                    script.send(Input::Key(code + 0x100, code, down)).unwrap();
                    sent.push((code, down));
                    // Not as many in all as would no longer go on ([`MAX_LATE`]).
                    thread::sleep(Duration::from_millis(5));
                }
            };
            let mut stopped = false;
            while !stopped && since.elapsed() < HANG * 2 {
                press(30);
                stopped = is_there.try_recv().is_ok();
            }
            if stopped {
                // None that comes later helps.
                vouches.store(-1, Ordering::Release);
                if raised {
                    tell(note(HelperNote::Own(false)));
                    thread::sleep(Duration::from_millis(50));
                }
                press(31);
                thread::sleep(Duration::from_millis(10));
            }
            drop(go_on);
            let (mut got, mut waited) = (Vec::new(), Duration::ZERO);
            for _ in 0..30 {
                if got.iter().all(|m| keys_in(m).is_empty()) {
                    waited = since.elapsed();
                }
                got.extend(all_within(&user, 10));
            }
            let keys: Vec<_> = got.iter().flat_map(keys_in).collect();
            let _ = lock(&writer).shutdown();
            lock(&STOPS).retain(|(file, ..)| *file != pins.0);
            // So slow a computer that the first ones were too old by then.
            if !raised && waited + Duration::from_millis(50) > LATE_MOST {
                return false;
            }
            if stopped {
                let want = if raised { Vec::new() } else { sent };
                assert!(
                    keys.ends_with(&want) && keys.len() == want.len(),
                    "raised {raised}: {got:?}, of {want:?}"
                );
            }
            stopped
        })
    }

    /// As an input helper that proved itself and does not have the input yet
    /// says that another window is in front, no key goes to the user's Floe any
    /// more, which has the input, however long it takes until the hub gets to it.
    #[test]
    fn no_key_goes_to_the_users_floe_once_the_server_heard_of_another_window() {
        let (script, addr, watch, pins) = placed_a_keeping("heard");
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, _user_say) = answering_own(u);
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        let (h, _socket, _says) = proved_helper(addr, &held, true);
        let (_helper, say) = answering_own(h);
        let press = |code| {
            for down in [true, false] {
                script.send(Input::Key(code + 0x100, code, down)).unwrap();
            }
        };
        press(30);
        wait_got(&user, 5, |m| (m == key(30, false)).then_some(()));

        let (there, is_there) = mpsc::channel();
        let (go_on, goes_on) = mpsc::channel();
        lock(&STOPS).push((pins.0.clone(), StopsAt::Other, there, goes_on));
        says(&say, note(HelperNote::Own(false)));
        is_there.recv_timeout(Duration::from_secs(5)).unwrap();
        press(31);
        let got = all_within(&user, 200);
        drop(go_on);
        let keys: Vec<_> = got.iter().flat_map(keys_in).collect();
        assert!(keys.is_empty(), "{got:?}");
    }

    /// An input helper is gone with an administrator's window in front, and the
    /// input waits for the next one, whose first word is that such a window is
    /// there: what is typed before the hub gets to that is for it all the same.
    #[test]
    fn a_key_typed_as_the_next_helper_says_what_is_in_front_waits_for_it() {
        let (script, addr, watch, pins) = placed_a_keeping("next-says");
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, _user_say) = answering_own(u);
        let (mut h, socket, _says) = proved_helper(addr, &held, true);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let (helper, say) = answering_own(h);
        wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
        says(&say, note(HelperNote::Own(false)));
        thread::sleep(Duration::from_millis(300));
        let _ = (all_within(&user, 0), all_within(&helper, 0));
        ends(&say);
        drop(socket);
        thread::sleep(Duration::from_millis(100));

        let (there, is_there) = mpsc::channel();
        let (go_on, goes_on) = mpsc::channel();
        lock(&STOPS).push((pins.0.clone(), StopsAt::Other, there, goes_on));
        let (mut next, _socket, _says) = proved_helper(addr, &held, false);
        is_there.recv_timeout(Duration::from_secs(5)).unwrap();
        for down in [true, false] {
            script.send(Input::Key(31 + 0x100, 31, down)).unwrap();
        }
        // Said again while the key waits for the hub.
        thread::sleep(Duration::from_millis(50));
        next.send(&note(HelperNote::Own(false))).unwrap();
        thread::sleep(Duration::from_millis(50));
        drop(go_on);
        next.send(&note(HelperNote::Hears)).unwrap();
        next.send(&Msg::Turn { mine: true }).unwrap();
        let (next, _say) = answering_own(next);
        let got = all_within(&next, 1500);
        let keys: Vec<_> = got.iter().flat_map(keys_in).collect();
        assert_eq!(keys, [(31, true), (31, false)], "{got:?}");
        let user = all_within(&user, 0);
        assert!(!user.iter().any(tells_input), "{user:?}");
    }

    /// An input helper that proves itself while its client's user's Floe has
    /// the input has yet to say what is in front there: what is typed
    /// meanwhile waits for that. It is the user's Floe's when those are the
    /// user's own windows, or nothing is said, and else the helper's, all of it
    /// and in order.
    #[test]
    fn what_is_typed_before_the_first_word_of_a_helper_waits_for_it() {
        for known in [false, true] {
            for word in [Some(false), Some(true), None] {
                typed_before_the_first_word(known, word);
            }
        }
    }

    /// What is clicked meanwhile goes in where it was clicked, whoever gets it:
    /// the cursor moves on all the while, and is where the mouse left it after.
    #[test]
    fn a_click_before_the_first_word_of_a_helper_goes_in_where_it_was_made() {
        for word in [Some(false), Some(true), None] {
            click_before_the_first_word(word, false);
        }
    }

    /// A button that is down as the helper comes is let go of where it is down,
    /// and where the mouse was then: a text is selected up to there.
    #[test]
    fn a_stroke_that_a_helper_comes_into_ends_where_it_was_let_go_of() {
        for word in [Some(false), Some(true), None] {
            click_before_the_first_word(word, true);
        }
    }

    /// The moves do not wait for the word: they are there while the click does.
    /// A machine that is behind may take longer than that lasts, which then
    /// says nothing of them.
    fn click_before_the_first_word(word: Option<bool>, stroke: bool) {
        let in_time = (0..5).any(|n| clicked_before_the_first_word(word, stroke, n));
        assert!(
            in_time,
            "{word:?}-{stroke}: the moves waited with the click"
        );
    }

    /// False when not all moves were there, and the word said, by the time the
    /// helper gets the input without one. The click waits until then as well,
    /// but where nothing is said, which is for how long it waits otherwise.
    fn clicked_before_the_first_word(word: Option<bool>, stroke: bool, n: u32) -> bool {
        let what = format!("{word:?}-{stroke}");
        let name = format!("first-click-{what}-{n}");
        let (script, addr, watch, _pins) = placed_keeping(&name, Some(name.clone()));
        if word.is_some() {
            lock(&FIRST_WORDS).push((name.clone(), VOUCH_FIRST));
        }
        let held = Identity::generate().unwrap();
        let u = hello(addr, &name, 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let bits = KEEPALIVE_HELPER | KEEPALIVE_LATE | KEEPALIVE_STROKES;
        let places = |sock: UdpSocket, mut filter: MotionFilter| {
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let mut buf = [0; 2048];
                while let Ok(n) = sock.recv(&mut buf) {
                    if let Ok(m) = filter.open(&buf[..n])
                        && m.x < 1920
                        && tx.send((Instant::now(), (m.x, m.y))).is_err()
                    {
                        break;
                    }
                }
            });
            rx
        };
        let filter = MotionFilter::new(u.udp_rx_key());
        let by_user = places(punch_with(&u, addr, bits), filter);
        let (user, user_say) = answering_own(u);
        says(&user_say, Msg::Turn { mine: true });
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        if stroke {
            script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
        }
        script.send(Input::Raw(100, 0)).unwrap();

        let mut h = hello_as(addr, &name, 1920, 1080, true).0;
        // It is taken to have said that another's window is in front after this.
        let over = Instant::now() + VOUCH_FIRST;
        h.send(&h.helper_proof(&held, &name)).unwrap();
        assert!(told_proven(&mut h).unwrap());
        let filter = MotionFilter::new(h.udp_rx_key());
        let to_helper = places(punch_with(&h, addr, bits), filter);
        thread::sleep(Duration::from_millis(5));
        while by_user.try_recv().is_ok() {}
        if !stroke {
            script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
        }
        script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        for _ in 0..10 {
            script.send(Input::Raw(10, 0)).unwrap();
            thread::sleep(Duration::from_millis(2));
        }
        let left = || over.saturating_duration_since(Instant::now());
        let mut moves = std::iter::from_fn(|| by_user.recv_timeout(left()).ok());
        if !moves.any(|m| m.1 == (200, 300)) {
            return false;
        }
        if let Some(own) = word {
            h.send(&note(HelperNote::Own(own))).unwrap();
            h.send(&note(HelperNote::Hears)).unwrap();
            h.send(&Msg::Turn { mine: true }).unwrap();
            if Instant::now() >= over {
                return false;
            }
        }
        let (helper, _say) = answering_own(h);
        let clicks = |got: &Got| -> Vec<(bool, i32, i32)> {
            (all_within(got, 600).into_iter())
                .filter_map(|m| match m {
                    Msg::ButtonAt { down, at, .. } => Some((down, at.x, at.y)),
                    Msg::Button { .. } => panic!("with no place"),
                    _ => None,
                })
                .collect()
        };
        let (at_user, at_helper) = (clicks(&user), clicks(&helper));
        let click = [(true, 100, 300), (false, 100, 300)];
        if stroke {
            let ends = [(true, 0, 300), (false, 100, 300)];
            assert_eq!(
                (&at_user[..], &at_helper[..]),
                (&ends[..], &[][..]),
                "{what}"
            );
        } else if word == Some(false) {
            assert_eq!((&at_user[..], &at_helper[..]), (&[][..], &click[..]));
            let last = to_helper.try_iter().last().map(|m| m.1);
            assert_eq!(last, Some((200, 300)), "the cursor is where the mouse is");
        } else {
            assert_eq!(
                (&at_user[..], &at_helper[..]),
                (&click[..], &[][..]),
                "{what}"
            );
        }
        true
    }

    /// A helper that says that the window in front is another's and never takes
    /// the input: nothing typed goes to the user's Floe, and what was down there
    /// does not stay so.
    #[test]
    fn what_is_down_is_let_go_of_though_the_helper_never_takes_the_input() {
        let (script, addr, watch, _pins) = placed_a_keeping("first-word-no-turn");
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, user_say) = answering_own(u);
        says(&user_say, Msg::Turn { mine: true });
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        script.send(Input::Key(0x120, 32, true)).unwrap();
        wait_got(&user, 5, |m| (m == key(32, true)).then_some(()));
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        h.send(&h.helper_proof(&held, "a")).unwrap();
        assert!(told_proven(&mut h).unwrap());
        h.send(&note(HelperNote::Own(false))).unwrap();
        let (_helper, _say) = answering_own(h);
        thread::sleep(Duration::from_millis(50));
        for (code, down) in [(30, true), (32, false), (30, false)] {
            script.send(Input::Key(0x100 + code, code, down)).unwrap();
        }
        let got = all_within(&user, 1500);
        let keys: Vec<_> = got.iter().filter(|m| Press::of(m).is_some()).collect();
        assert_eq!(keys, [&key(32, false)]);
    }

    fn typed_before_the_first_word(known: bool, word: Option<bool>) {
        let what = format!("{known}-{word:?}");
        let (script, addr, watch, _pins) = placed_a_keeping(&format!("first-word-{what}"));
        let held = Identity::generate().unwrap();
        if known {
            drop(proved_helper(addr, &held, true));
            wait_for("no client", || watch.get().clients.is_empty());
        }
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, user_say) = answering_own(u);
        says(&user_say, Msg::Turn { mine: true });
        thread::sleep(if known {
            LOST_HELPER_WAIT
        } else {
            Duration::from_millis(200)
        });
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        script.send(Input::Key(0x120, 32, true)).unwrap();
        wait_got(&user, 5, |m| (m == key(32, true)).then_some(()));

        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        h.send(&h.helper_proof(&held, "a")).unwrap();
        assert!(told_proven(&mut h).unwrap());
        let _socket = punch_with(&h, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        for (code, down) in [(30, true), (30, false), (31, true)] {
            script.send(Input::Key(0x100 + code, code, down)).unwrap();
        }
        script.send(Input::Wheel(0, 120)).unwrap();
        script.send(Input::Key(0x11f, 31, false)).unwrap();
        // Let go of, and pressed again.
        for down in [false, true, false] {
            script.send(Input::Key(0x120, 32, down)).unwrap();
        }
        // As long as the way there and back may be.
        thread::sleep(Duration::from_millis(30));
        if let Some(own) = word {
            h.send(&note(HelperNote::Own(own))).unwrap();
            h.send(&note(HelperNote::Hears)).unwrap();
            h.send(&Msg::Turn { mine: true }).unwrap();
        }
        let (helper, _say) = answering_own(h);
        let counts = |m: &Msg| Press::of(m).is_some() || matches!(m, Msg::Wheel { .. });
        let all = [
            key(30, true),
            key(30, false),
            key(31, true),
            Msg::Wheel { dx: 0, dy: 120 },
            key(31, false),
            key(32, false),
            key(32, true),
            key(32, false),
        ];
        let input = |got: &Got| -> Vec<Msg> {
            all_within(got, 600)
                .into_iter()
                .filter(|m| counts(m))
                .collect()
        };
        let (by_user, by_helper) = (input(&user), input(&helper));
        // The one that is down already is let go of in its turn.
        if word == Some(false) {
            // At once, where the input went on before the two were known to
            // share it: the helper would not let go of what is down there.
            let mut all = all.to_vec();
            if by_user == [key(32, false)] {
                all.remove(5);
            } else {
                assert_eq!(by_user, [], "{what}");
            }
            assert_eq!(by_helper, all, "{what}");
        } else {
            assert_eq!(by_user, all, "{what}");
            assert_eq!(by_helper, [], "{what}");
        }
    }

    /// What puts the input in hangs in the helper, as in `SendInput`, while
    /// keys are typed faster than its keepalives come: its user's Floe gets
    /// every one of them, in order. Not once the helper said that another window
    /// is in front, nor with its keepalives gone.
    #[test]
    fn keys_typed_faster_than_the_word_of_a_helper_that_hangs_comes_are_not_lost() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Then {
            /// Its main thread goes on.
            Says,
            /// It says that a UAC prompt came, a moment after it hung.
            Prompt,
            /// A UAC prompt came and went: it says so, and that it is over.
            CameAndWent,
            /// It is kept from running a moment after it hung.
            Starved,
        }
        for then in [Then::Says, Then::Prompt, Then::CameAndWent, Then::Starved] {
            let (script, addr, watch, _pins) = placed_a_keeping(&format!("fast-{then:?}"));
            let held = Identity::generate().unwrap();
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
            let (user, _user_say) = answering_own(u);
            let (h, _socket, says_own) = proved_helper(addr, &held, true);
            let (mut reader, writer) = h.split();
            let writer = Mutex::new(writer);
            let tell = |m: Msg| lock(&writer).send(&m).unwrap();
            tell(note(HelperNote::Hears));
            tell(Msg::Turn { mine: true });
            says_own.store(KEEPALIVE_OWN | AS_A_CLIENT, Ordering::Release);
            let stopped = AtomicBool::new(false);
            let by_helper = Mutex::new(Vec::new());
            thread::scope(|s| {
                // The thread that puts the input in, which also answers.
                s.spawn(|| {
                    while let Ok(m) = reader.recv() {
                        lock(&by_helper).extend(keys_in(&m));
                        if let Msg::Ping { t_us } = m
                            && !stopped.load(Ordering::Acquire)
                        {
                            let _ = lock(&writer).send(&Msg::Pong { t_us });
                        }
                    }
                });
                wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
                thread::sleep(Duration::from_millis(200));
                script.send(Input::Local(1919, 300)).unwrap();
                wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
                thread::sleep(PING_QUICK * 3);
                stopped.store(true, Ordering::Release);
                let since = Instant::now();
                let mut sent = Vec::new();
                let mut told = false;
                while since.elapsed() < Duration::from_millis(1800) {
                    let code = 16 + sent.len() as u32 / 2 % 10;
                    let down = sent.len() % 2 == 0;
                    script.send(Input::Key(0x100 + code, code, down)).unwrap();
                    script.send(Input::Raw(1, 0)).unwrap();
                    sent.push((code, down));
                    thread::sleep(Duration::from_millis(20));
                    if since.elapsed() > Duration::from_millis(150) && !told {
                        told = true;
                        match then {
                            Then::Says => {}
                            Then::Prompt => tell(note(HelperNote::Own(false))),
                            Then::CameAndWent => {
                                tell(note(HelperNote::Own(false)));
                                tell(note(HelperNote::Own(true)));
                            }
                            Then::Starved => says_own.store(-1, Ordering::Release),
                        }
                    }
                }
                let got = all_within(&user, 300);
                let got: Vec<_> = got.iter().flat_map(keys_in).collect();
                let held = says_own.held(since, Instant::now());
                let _ = lock(&writer).shutdown();
                go_together(&got, &lock(&by_helper), &sent);
                match then {
                    Then::Says if held => assert_eq!(got, sent, "{then:?}"),
                    Then::Says => {}
                    // Nor what comes after those typed on the prompt: the
                    // helper has them yet to put in.
                    Then::CameAndWent | Then::Prompt | Then::Starved => {
                        assert_eq!(got, [], "{then:?}");
                    }
                }
            });
        }
    }

    /// A key is held since an earlier input helper as the one after it is
    /// killed with keys it had yet to put in. Pressed for the user's own
    /// window, it is told to the user's Floe, which gets all of them, in
    /// order, and lets go of it. Else the next helper does, and the user's
    /// Floe hears nothing of it.
    #[test]
    fn a_key_held_since_an_earlier_helper_goes_on_with_what_is_typed() {
        thread::scope(|s| {
            s.spawn(|| held_since_an_earlier_helper(true));
            s.spawn(|| held_since_an_earlier_helper(false));
        });
    }

    fn held_since_an_earlier_helper(own: bool) {
        let (script, addr, watch, _pins) = placed_a_keeping(&format!("held-since-{own}"));
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, _user_say) = answering_own(u);
        let helper = |own| {
            let (mut h, socket, _says) = proved_helper(addr, &held, own);
            let ends = h.try_clone_socket().unwrap();
            h.send(&note(HelperNote::Hears)).unwrap();
            h.send(&Msg::Turn { mine: true }).unwrap();
            let stopped = Arc::new(AtomicBool::new(false));
            (ends, stopped.clone(), answering_until(h, stopped), socket)
        };
        // The server may have closed the older one by then.
        let kill = |ends: &TcpStream| {
            let _ = ends.shutdown(std::net::Shutdown::Both);
        };
        // An administrator's window is in front there, or not.
        let (ends, _, first, _first) = helper(own);
        wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
        // A user's Floe that came with the helper would wait for the next.
        thread::sleep(LOST_HELPER_WAIT);
        script.send(Input::Key(0x57, 0x11, true)).unwrap();
        thread::sleep(Duration::from_millis(400));
        let (next_ends, stopped, second, _second) = helper(true);
        kill(&ends);
        thread::sleep(Duration::from_millis(600));
        let _ = all_within(&user, 0);
        stopped.store(true, Ordering::Release);
        let mut sent = Vec::new();
        let mut types = |codes: &[u32], down: Option<bool>| {
            for &code in codes {
                for d in [true, false] {
                    if down.is_none_or(|down| down == d) {
                        script.send(Input::Key(0x100 + code, code, d)).unwrap();
                        sent.push((code, d));
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        };
        types(&[30, 31, 32], None);
        kill(&next_ends);
        types(&[33, 34], None);
        let (next, _socket, _says) = proved_helper(addr, &held, true);
        let (next, next_say) = answering(next);
        says(&next_say, note(HelperNote::Hears));
        says(&next_say, Msg::Turn { mine: true });
        script.send(Input::Key(0x57, 0x11, false)).unwrap();
        sent.push((0x11, false));
        thread::sleep(Duration::from_millis(400));
        let typed = |got: &[Msg]| {
            let mut all = Vec::new();
            for m in got {
                match m {
                    Msg::Late { presses, .. } => {
                        all.extend(presses.iter().map(|p| (p.code, p.down)))
                    }
                    Msg::Key { code, down } => all.push((*code, *down)),
                    _ => {}
                }
            }
            all
        };
        let (to_user, to_next) = (all_within(&user, 0), all_within(&next, 0));
        let hears = |got: &[Msg]| got.contains(&holds(0x11, true));
        if own {
            assert!(hears(&to_user), "{to_user:?}");
            // The next helper may have taken the input over by the end.
            let mut got = typed(&to_user);
            got.extend(typed(&to_next));
            assert_eq!(got, sent, "{to_user:?} {to_next:?}");
            assert!(got.len() - typed(&to_next).len() >= 6, "{to_user:?}");
        } else {
            let input: Vec<&Msg> = to_user.iter().filter(|m| tells_input(m)).collect();
            assert!(input.is_empty(), "{input:?}");
            assert_eq!(typed(&to_next), sent, "{to_next:?}");
        }
        drop((first, second));
    }

    /// The input helper is killed while keys come all the time: each of them
    /// goes to the user's Floe, in order. Where it was kept from running before
    /// that, what was typed since its last word is the next helper's, and none
    /// of it goes to the user's Floe.
    #[test]
    fn keys_typed_as_a_helper_is_killed_go_to_one_that_may_have_them() {
        let rounds: Vec<_> = (0..12)
            .map(|round| thread::spawn(move || killed_as_keys_come(round, round >= 8)))
            .collect();
        for r in rounds {
            r.join().unwrap();
        }
    }

    /// The input helper is killed with keys it had yet to put in, and the
    /// user's Floe does not say in time that its own window is in front: they
    /// and those after them are the next helper's, in order.
    #[test]
    fn keys_a_killed_helper_had_are_the_next_ones_where_the_users_floe_is_slow_to_answer() {
        let (script, addr, watch, _pins) = placed_a_keeping("killed-slow");
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        // Says once what is in front, and never when asked again.
        let (user, user_say) = answering(u);
        let (mut h, _socket, _says) = proved_helper(addr, &held, true);
        let ends = h.try_clone_socket().unwrap();
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let hung = answering_until(h, stopped.clone());
        wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
        says(&user_say, front_told(0, u32::MAX));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
        // A user's Floe that came with the helper would wait for the next.
        thread::sleep(LOST_HELPER_WAIT);
        stopped.store(true, Ordering::Release);
        let mut sent = Vec::new();
        let mut types = |n: u32| {
            for _ in 0..n {
                let code = 16 + sent.len() as u32 / 2 % 10;
                let down = sent.len() % 2 == 0;
                script.send(Input::Key(0x100 + code, code, down)).unwrap();
                sent.push((code, down));
                thread::sleep(Duration::from_millis(10));
            }
        };
        types(10);
        ends.shutdown(std::net::Shutdown::Both).unwrap();
        // Past the time the user's Floe has to answer.
        types(20);
        let (next, _socket, _says) = proved_helper(addr, &held, true);
        let (next, next_say) = answering(next);
        says(&next_say, note(HelperNote::Hears));
        says(&next_say, Msg::Turn { mine: true });
        types(10);
        let mut got = Vec::new();
        for m in all_within(&next, 400) {
            match m {
                Msg::Late { presses, .. } => got.extend(presses.iter().map(|p| (p.code, p.down))),
                Msg::Key { code, down } => got.push((code, down)),
                _ => {}
            }
        }
        let to_user = all_within(&user, 0);
        let input: Vec<&Msg> = to_user.iter().filter(|m| tells_input(m)).collect();
        assert!(input.is_empty(), "{input:?}");
        assert_eq!(got, sent);
        drop(hung);
    }

    fn killed_as_keys_come(round: u64, starved: bool) {
        // Nothing typed since its last word, by some.
        let quiet = round % 2 == 1;
        let (script, addr, watch, _pins) = placed_a_keeping(&format!("killed-{round}"));
        let held = Identity::generate().unwrap();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _user_socket = punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (user, _user_say) = answering_own(u);
        let (mut h, _socket, says_own) = proved_helper(addr, &held, true);
        let ends = h.try_clone_socket().unwrap();
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let hung = answering_until(h, stopped.clone());
        wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        wait_got(&user, 5, |m| (m == note(HelperNote::Here)).then_some(()));
        // A user's Floe that came with the helper would wait for the next.
        thread::sleep(LOST_HELPER_WAIT);
        let (mut sent, mut at) = (Vec::new(), Vec::new());
        let mut types = |ms: u64| {
            let since = Instant::now();
            while since.elapsed() < Duration::from_millis(ms) {
                let code = 16 + sent.len() as u32 / 2 % 10;
                let down = sent.len() % 2 == 0;
                script.send(Input::Key(0x100 + code, code, down)).unwrap();
                script.send(Input::Raw(1, 0)).unwrap();
                sent.push((code, down));
                at.push(Instant::now());
                thread::sleep(Duration::from_millis(if starved { 25 } else { 3 }));
            }
            sent.len()
        };
        let begun = Instant::now();
        // How many that one may have put in.
        let killed;
        if starved {
            killed = 0;
            stopped.store(true, Ordering::Release);
            if quiet {
                types(30);
                thread::sleep(Duration::from_millis(30));
            }
            says_own.store(-1, Ordering::Release);
            let hung = hung.join().unwrap();
            if quiet {
                // Too old once it is gone, by the last of them: what comes
                // after that goes on all the same.
                let ms = if round == 11 { 1050 } else { 750 };
                thread::sleep(Duration::from_millis(ms));
            } else {
                types(750);
            }
            ends.shutdown(std::net::Shutdown::Both).unwrap();
            drop(hung);
        } else {
            types(30 + 13 * round);
            stopped.store(true, Ordering::Release);
            killed = types(1);
            ends.shutdown(std::net::Shutdown::Both).unwrap();
        }
        let ended = Instant::now();
        if quiet && starved {
            // Known to be gone by then.
            thread::sleep(Duration::from_millis(100));
        }
        let before = types(if starved { 100 } else { 400 });
        let (next, _socket, _says) = proved_helper(addr, &held, true);
        let (next, next_say) = answering(next);
        says(&next_say, note(HelperNote::Hears));
        says(&next_say, Msg::Turn { mine: true });
        types(200);
        let by_next: Vec<_> = all_within(&next, 300).iter().flat_map(keys_in).collect();
        // What the user's Floe got while that helper was there, and after.
        let (mut there, mut by_user, mut gone) = (0, Vec::new(), None);
        for (when, m) in user.try_iter() {
            let m = m.unwrap();
            if m == note(HelperNote::Off) {
                gone = gone.or(Some(when));
            }
            by_user.extend(keys_in(&m));
            if gone.is_none() {
                there = by_user.len();
            }
        }
        let gone = gone.expect("the user's Floe was not told that the helper is gone");
        let got = [&by_user[..], &by_next].concat();
        let what = format!("{round}: the user's Floe got {by_user:?}, the next helper {by_next:?}");
        // Each once and in order, whoever gets it.
        assert!(sent.ends_with(&got), "{what}, of {sent:?}");
        // Only what that helper may have put in is missing, and what was too
        // old by the time the server knew that it is gone.
        let missed = sent.len() - got.len();
        let old = |at: &Instant| gone.saturating_duration_since(*at) > LATE_MOST;
        let ages = at.iter().map(|at| gone.saturating_duration_since(*at));
        let ages: Vec<_> = ages.take(missed).collect();
        assert!(
            missed <= killed || at[killed..missed].iter().all(old),
            "{what}, {missed} of {killed} are missing, made {ages:?} before it was gone"
        );
        if starved {
            // Not what was typed after the last word of a helper that is there,
            // which takes a moment to get to the server.
            let last = says_own.last(ended) + QUIET / 4;
            let theirs = &at[missed..missed + there];
            assert!(
                theirs.iter().all(|at| *at <= last),
                "{what}, {there} before"
            );
            if there == 0 && missed == 0 {
                assert!(by_user.is_empty(), "{what}");
            }
        } else {
            // All of them, or none where the user's Floe was too slow to say
            // what is in front: not unless this was held up as well.
            let all = by_user.len() + missed >= before;
            assert!(all || by_user.is_empty(), "{what}, {before} before");
            let slow = at.windows(2).any(|w| w[1] - w[0] > FRONT_WAIT / 2);
            assert!(all || slow || !says_own.held(begun, gone), "{what}");
        }
    }

    /// Client "a" answers pings until told to stop, as a process that hangs
    /// with its connection open: that is so from the next ping on, which is
    /// not answered. No read times out, which may lose what came (see
    /// [`proto::ConnReader::set_read_timeout`]).
    fn answering_until(mut c: Conn, stopped: Arc<AtomicBool>) -> thread::JoinHandle<Conn> {
        thread::spawn(move || {
            c.set_read_timeout(None).unwrap();
            loop {
                let m = c.recv().expect("the connection ended");
                if stopped.load(Ordering::Acquire) {
                    return c;
                }
                match m {
                    Msg::Ping { t_us } => c.send(&Msg::Pong { t_us }).unwrap(),
                    Msg::Helper(HelperNote::AskFront(n)) => {
                        c.send(&front_told(n, u32::MAX)).unwrap();
                    }
                    _ => {}
                }
            }
        })
    }

    #[test]
    fn a_helper_that_hangs_leaves_the_input_to_the_users_floe() {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        let _sockets = [&u, &h].map(|c| punch_with(c, addr, KEEPALIVE_HELPER));
        let (user, _user_say) = answering(u);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let gate = Arc::default();
        let (helper, _helper_say) = answering_held(h, &gate, true);
        assert_eq!(next_got(&user), note(HelperNote::On));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&user), note(HelperNote::Here));
        // Anywhere between two pings.
        let phase = std::time::UNIX_EPOCH.elapsed().unwrap().subsec_millis() % 200;
        thread::sleep(PING_QUICK * 2 + Duration::from_millis(phase.into()));

        let hangs = lock(&gate);
        input_of(&helper, 0);
        // Goes to it all the same, and in only once it gets on again.
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        let since = Instant::now();
        let entered = |m: &Msg| matches!(m, Msg::Enter { .. });
        let took = wait_moving(&script, &user, entered) - since;
        eprintln!("the input went over {took:?} after the helper hung");
        // And what a busy computer adds, to the answers before it too.
        let slack = Duration::from_millis(300);
        assert!(
            took < HANG + PING_QUICK + PING_BEHIND * 2 + slack,
            "{took:?}"
        );
        // One that does not say what was in front there hears nothing of it.
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        // Long enough for that to be known to have gone in.
        assert_eq!(input_of(&user, 1300), []);

        // Its connection stays. Once it answers, it looks at the key it had
        // yet to press as it has the input again.
        drop(hangs);
        let kept = |m: &Msg| *m == note(HelperNote::Kept);
        wait_moving(&script, &user, kept);
        // Told once, without waiting for the cursor.
        let mut told = 0;
        wait_moving(&script, &helper, |m| {
            told += usize::from(*m == holds(30, false));
            entered(m)
        });
        assert_eq!(told, 1);
        input_of(&user, 0);
        assert_eq!(input_of(&user, 300), []);
        assert_eq!(input_of(&helper, 0), []);
    }

    /// When the first message `f` picks came to `got`, the cursor moving all
    /// the while: the input goes over with what comes next, whether `got`
    /// gets anything meanwhile or not.
    fn wait_moving(
        script: &mpsc::Sender<Input>,
        got: &Got,
        mut f: impl FnMut(&Msg) -> bool,
    ) -> Instant {
        let since = Instant::now();
        loop {
            script.send(Input::Raw(1, 0)).unwrap();
            match got.recv_timeout(Duration::from_millis(5)) {
                Ok((at, Ok(m))) if f(&m) => return at,
                Ok((_, Err(e))) => panic!("the connection ended: {e}"),
                _ => {}
            }
            assert!(since.elapsed() < Duration::from_secs(20), "never");
        }
    }

    #[test]
    fn a_helper_that_hangs_with_nothing_left_to_put_in_is_asked_all_the_same() {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        let _sockets = [&u, &h].map(|c| punch_with(c, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE));
        let (user, _user_say) = answering_own(u);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let gate = Arc::default();
        let (_helper, _helper_say) = answering_held(h, &gate, true);
        assert_eq!(next_got(&user), note(HelperNote::On));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&user), note(HelperNote::Here));
        // Both went in before it hangs.
        for down in [true, false] {
            script.send(Input::Key(0x42, 0x30, down)).unwrap();
        }
        thread::sleep(PING_QUICK * 3);
        let _hangs = lock(&gate);
        let mut entered = false;
        wait_moving(&script, &user, |m| {
            entered |= matches!(m, Msg::Enter { .. });
            if let Msg::Late { first, presses, .. } = m {
                assert_eq!((*first, presses.len()), (3, 0));
                assert!(entered, "the cursor has its place by then");
            }
            matches!(m, Msg::Late { .. })
        });
    }

    #[test]
    fn the_users_floe_asks_a_helper_that_is_gone_with_a_key_held() {
        for held in [true, false] {
            let (script, addr, watch) = placed_a();
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let h = hello_as(addr, "a", 1920, 1080, true).0;
            let _sockets = [&u, &h].map(|c| punch_with(c, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE));
            let (user, _user_say) = answering_own(u);
            let (_helper, helper_say) = answering(h);
            says(&helper_say, note(HelperNote::Hears));
            says(&helper_say, Msg::Turn { mine: true });
            assert_eq!(next_got(&user), note(HelperNote::On));
            thread::sleep(Duration::from_millis(200));
            script.send(Input::Local(1919, 300)).unwrap();
            assert_eq!(next_got(&user), note(HelperNote::Here));
            script.send(Input::Key(0x42, 0x30, true)).unwrap();
            if !held {
                script.send(Input::Key(0x42, 0x30, false)).unwrap();
            }
            // That is known to have gone in.
            thread::sleep(PING_QUICK * 3);
            ends(&helper_say);
            let (mut told, mut asks) = (false, false);
            let since = Instant::now();
            while since.elapsed() < Duration::from_millis(500) {
                script.send(Input::Raw(1, 0)).unwrap();
                match user.recv_timeout(Duration::from_millis(5)) {
                    Ok((_, Ok(m))) if m == holds(48, true) => told = true,
                    Ok((_, Ok(Msg::Late { presses, .. }))) => {
                        assert!(told && presses.is_empty(), "{held}: {presses:?}");
                        asks = true;
                    }
                    _ => {}
                }
            }
            assert_eq!((told, asks), (held, held));
        }
    }

    #[test]
    fn a_key_a_helper_that_hung_and_was_dropped_had_yet_to_press_is_looked_at() {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        let _sockets = [&u, &h].map(|c| punch_with(c, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE));
        let (user, _user_say) = answering_own(u);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let gate = Arc::default();
        let (_helper, helper_say) = answering_held(h, &gate, true);
        assert_eq!(next_got(&user), note(HelperNote::On));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&user), note(HelperNote::Here));
        // Known to have gone in before it hangs: nothing to look at.
        script.send(Input::Key(0x42, 0x30, true)).unwrap();
        thread::sleep(PING_QUICK * 3);
        let _hangs = lock(&gate);
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        wait_moving(&script, &user, |m| matches!(m, Msg::Late { .. }));
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        ends(&helper_say);
        wait_moving(&script, &user, |m| *m == note(HelperNote::Off));

        // It gets on, lost its connection and is there again.
        let h = hello_as(addr, "a", 1920, 1080, true).0;
        let _socket = punch_with(&h, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE);
        let (_helper, helper_say) = answering(h);
        lock(&helper_say).send(&note(HelperNote::Hears)).unwrap();
        wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
        assert_eq!(
            input_until(&user, &holds(30, false), 300),
            [holds(30, false)]
        );
    }

    #[test]
    fn what_a_helper_that_hangs_was_sent_goes_to_the_users_floe_with_its_word() {
        #[derive(Clone, Copy, PartialEq)]
        enum Front {
            Same,
            /// What is in front there changed since.
            Changed,
            /// It is none of the user's Floe's, as a UAC prompt.
            Secure,
            /// Not told, as by one that does not look.
            Untold,
            /// An administrator's window.
            Raised,
            /// One came and went, and only the answer tells.
            Since,
            /// Asked, it does not answer.
            Silent,
        }
        for front in [
            Front::Same,
            Front::Changed,
            Front::Secure,
            Front::Untold,
            Front::Raised,
            Front::Since,
            Front::Silent,
        ] {
            let tells = |n, own_ms| front_told(n, own_ms);
            let (script, addr, watch) = placed_a();
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let mut h = hello_as(addr, "a", 1920, 1080, true).0;
            let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
            let _sockets = [&u, &h].map(|c| punch_with(c, addr, takes));
            let (user, user_say) = answering(u);
            h.send(&note(HelperNote::Hears)).unwrap();
            h.send(&Msg::Turn { mine: true }).unwrap();
            if front == Front::Secure {
                // The helper let go of it later, so it goes over there.
                says(&user_say, Msg::Turn { mine: false });
                for mine in [false, true] {
                    h.send(&Msg::Turn { mine }).unwrap();
                }
            }
            let gate = Arc::default();
            let (helper, _helper_say) = answering_held(h, &gate, false);
            assert_eq!(next_got(&user), note(HelperNote::On));
            assert_eq!(next_got(&user), note(HelperNote::AskFront(0)));
            if front != Front::Untold {
                says(&user_say, tells(0, (front != Front::Raised).into()));
            }
            thread::sleep(Duration::from_millis(200));
            script.send(Input::Local(1919, 300)).unwrap();
            assert_eq!(next_got(&user), note(HelperNote::Here));
            script.send(Input::Key(0x42, 0x30, true)).unwrap();
            thread::sleep(PING_QUICK * 3);
            let hangs = lock(&gate);
            let words = words_of(&helper);
            let &(word, sent) = words.last().expect("a word as the cursor enters");
            assert_eq!(sent, 0);
            for down in [true, false] {
                script.send(Input::Key(0x41, 0x1E, down)).unwrap();
            }
            if front == Front::Changed {
                for mine in [false, true] {
                    says(&user_say, Msg::Turn { mine });
                }
            }
            if front != Front::Same {
                // The user's Floe could put in nothing there, does not say, or
                // may not have what was typed: the helper keeps the input, and
                // has all of it, in order, as it gets on.
                for down in [true, false] {
                    script.send(Input::Key(0x42, 0x30, down)).unwrap();
                }
                none_within(&user, 1500, |m| {
                    if let Msg::Helper(HelperNote::AskFront(n)) = m
                        && front != Front::Silent
                    {
                        let own_ms = if front == Front::Since { 1 } else { u32::MAX };
                        lock(&user_say).send(&tells(*n, own_ms)).unwrap();
                    }
                    matches!(m, Msg::Enter { .. } | Msg::Late { .. }) || Press::of(m).is_some()
                });
                drop(hangs);
                let mut keys = Vec::new();
                wait_got(&helper, 5, |m| {
                    let lets_go =
                        matches!(m, Msg::Helper(HelperNote::LetGo { .. } | HelperNote::Kept));
                    assert!(!lets_go, "{m:?}");
                    if let Msg::Key { code, down } = m {
                        keys.push((code, down));
                    }
                    (keys.last() == Some(&(48, false))).then_some(())
                });
                assert_eq!(keys, [(30, true), (30, false), (48, true), (48, false)]);
                continue;
            }
            let (mut late, mut asked, mut told) = (None, 0, Vec::new());
            let entered = wait_moving(&script, &user, |m| {
                if let Msg::Helper(HelperNote::HoldsKey { code, .. }) = m {
                    told.push(*code);
                }
                if let Msg::Helper(HelperNote::AskFront(n)) = m {
                    asked += 1;
                    lock(&user_say).send(&tells(*n, u32::MAX)).unwrap();
                }
                late = late.take().or(match m {
                    Msg::Late { .. } => Some(m.clone()),
                    _ => None,
                });
                late.is_some()
            });
            assert_eq!(asked, 1, "asked where that may tell");
            // The one held down repeats, and goes up.
            for down in [true, false] {
                script.send(Input::Key(0x42, 0x30, down)).unwrap();
            }
            let until = entered + Duration::from_millis(500);
            let mut keys = Vec::new();
            while let Ok((_, Ok(m))) = user.recv_timeout(until.duration_since(Instant::now())) {
                match m {
                    Msg::Helper(HelperNote::HoldsKey { code, .. }) => told.push(code),
                    Msg::Key { code, down } => keys.push((code, down)),
                    _ => {}
                }
            }
            assert!(told.contains(&48), "what it holds: {told:?}");
            assert_eq!(keys, [(48, true), (48, false)]);
            // Nothing of that is the helper's to let go of, once it gets on.
            drop(hangs);
            wait_got(&helper, 5, |m| {
                let lets_go = matches!(m, Msg::Helper(HelperNote::LetGo { .. }));
                assert!(!lets_go, "{m:?}");
                (m == note(HelperNote::Kept)).then_some(())
            });
            let Some(Msg::Late {
                word: said,
                first,
                presses,
            }) = late
            else {
                panic!("they are not told");
            };
            assert_eq!((said, first), (word, 2));
            let all: Vec<_> = presses.iter().map(|p| (p.code, p.down)).collect();
            assert_eq!(all, [(30, true), (30, false)]);
            assert!(presses.iter().all(|p| p.ago_ms <= 1000), "{presses:?}");
        }
    }

    #[test]
    fn a_key_held_on_a_uac_prompt_is_not_told_of_as_the_helper_is_killed() {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
        let _sockets = [&u, &h].map(|c| punch_with(c, addr, takes));
        let (user, user_say) = answering(u);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        assert_eq!(next_got(&user), note(HelperNote::On));
        assert_eq!(next_got(&user), note(HelperNote::AskFront(0)));
        says(&user_say, front_told(0, 0));
        thread::sleep(Duration::from_millis(100));
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&user), note(HelperNote::Here));
        script.send(Input::Key(0x42, 0x30, true)).unwrap();
        script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
        thread::sleep(Duration::from_millis(20));
        drop(h);
        thread::sleep(Duration::from_millis(50));
        let mut got = Vec::new();
        wait_moving(&script, &user, |m| {
            got.push(m.clone());
            matches!(m, Msg::Enter { .. })
        });
        // It repeats, and both go up; then they are pressed again.
        for down in [true, false, true] {
            script.send(Input::Key(0x42, 0x30, down)).unwrap();
        }
        for down in [false, true] {
            script.send(Input::Button(BUTTON_LEFT, down)).unwrap();
        }
        let pressed = |m: &Msg| matches!(Press::of(m), Some((Press::Button(_), true)));
        wait_got(&user, 5, |m| {
            got.push(m.clone());
            pressed(&m).then_some(())
        });
        let of_key = |m: &&Msg| {
            let held = matches!(
                m,
                Msg::Helper(HelperNote::HoldsKey { .. } | HelperNote::HoldsButton { .. })
            );
            held || Press::of(m).is_some()
        };
        let keys: Vec<_> = got.iter().filter(of_key).collect();
        assert_eq!(keys.len(), 2, "{keys:?}");
        assert_eq!(*keys[0], key(48, true));
        // The next helper lets go of what that one left down.
        script.send(Input::Key(0x42, 0x30, false)).unwrap();
        wait_got(&user, 5, |m| (m == key(48, false)).then_some(()));
        script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        thread::sleep(Duration::from_millis(100));
        let mut next = hello_as(addr, "a", 1920, 1080, true).0;
        let _socket = punch_with(&next, addr, takes);
        next.send(&note(HelperNote::Hears)).unwrap();
        loop {
            match next.recv().unwrap() {
                Msg::Leave => break,
                m => assert_ne!(m, note(HelperNote::Kept)),
            }
        }
    }

    /// An input helper that has the input while an administrator's window is
    /// in front, or a UAC prompt is there (`secure`), with the cursor there and
    /// key 42 held. It answers for what came until it is told to stop, and
    /// gives its connection and its word then.
    struct Raised {
        script: mpsc::Sender<Input>,
        addr: SocketAddr,
        watch: Running,
        user: Got,
        user_say: Arc<Mutex<ConnWriter>>,
        stopped: Arc<AtomicBool>,
        hung: Option<thread::JoinHandle<(Conn, u64)>>,
        _sockets: [UdpSocket; 2],
    }

    const TAKES: i32 = KEEPALIVE_HELPER | KEEPALIVE_LATE;

    fn raised(secure: bool) -> Raised {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        let _sockets = [&u, &h].map(|c| punch_with(c, addr, TAKES));
        let (user, user_say) = answering(u);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let hung = {
            let stopped = stopped.clone();
            thread::spawn(move || {
                // As in [`answering_until`].
                h.set_read_timeout(None).unwrap();
                let mut given = None;
                loop {
                    let m = h.recv().expect("the connection ended");
                    if stopped.load(Ordering::Acquire) {
                        return (h, given.expect("a word as the cursor enters"));
                    }
                    match m {
                        Msg::Ping { t_us } => h.send(&Msg::Pong { t_us }).unwrap(),
                        Msg::Helper(HelperNote::Word { word, .. }) => given = Some(word),
                        _ => {}
                    }
                }
            })
        };
        assert_eq!(next_got(&user), note(HelperNote::On));
        assert_eq!(next_got(&user), note(HelperNote::AskFront(0)));
        says(&user_say, front_told(0, 0));
        if secure {
            says(&user_say, Msg::Turn { mine: false });
        }
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&user), note(HelperNote::Here));
        script.send(Input::Key(0x10, 42, true)).unwrap();
        thread::sleep(PING_QUICK * 3);
        Raised {
            script,
            addr,
            watch,
            user,
            user_say,
            stopped,
            hung: Some(hung),
            _sockets,
        }
    }

    impl Raised {
        /// It answers no more.
        fn stops(&mut self) -> (Conn, u64) {
            self.stopped.store(true, Ordering::Release);
            self.hung.take().unwrap().join().unwrap()
        }

        fn types(&self, codes: &[u32]) {
            for &code in codes {
                for down in [true, false] {
                    (self.script.send(Input::Key(code + 0x100, code, down))).unwrap();
                }
            }
        }

        fn on_client(&self) -> bool {
            matches!(self.watch.get().cursor, layout::Cursor::Client(_))
        }

        /// The user's Floe got none of the input, nor how much there was.
        fn user_got_nothing(&self) {
            none_within(&self.user, 50, |m| {
                let there = matches!(m, Msg::Enter { .. } | Msg::Late { .. });
                there || Press::of(m).is_some() || holds_of(m).is_some()
            });
        }

        /// The next helper the service starts.
        fn next_helper(&self) -> (Got, Arc<Mutex<ConnWriter>>, UdpSocket) {
            let h = hello_as(self.addr, "a", 1920, 1080, true).0;
            let socket = punch_with(&h, self.addr, TAKES);
            let (got, say) = answering(h);
            lock(&say).send(&note(HelperNote::Hears)).unwrap();
            lock(&say).send(&Msg::Turn { mine: true }).unwrap();
            (got, say, socket)
        }
    }

    fn holds_of(m: &Msg) -> Option<(u32, bool)> {
        match *m {
            Msg::Helper(HelperNote::HoldsKey { code, down }) => Some((code, down)),
            _ => None,
        }
    }

    #[test]
    fn what_is_typed_for_an_administrators_window_as_the_helper_is_killed_goes_to_the_next_one() {
        for secure in [false, true] {
            let mut r = raised(secure);
            let (helper, word) = r.stops();
            // It answers for none of these.
            r.types(&[30]);
            thread::sleep(Duration::from_millis(20));
            drop(helper);
            thread::sleep(Duration::from_millis(50));
            r.types(&[48]);
            thread::sleep(Duration::from_millis(50));
            assert!(r.on_client(), "secure {secure}: not typed here either");
            let (next, _say, _socket) = r.next_helper();
            let mut got = Vec::new();
            let held = |m: Msg| {
                got.push(m);
                matches!(got.last(), Some(Msg::Late { .. })).then_some(())
            };
            wait_got(&next, 5, held);
            r.types(&[31]);
            r.script.send(Input::Key(0x10, 42, false)).unwrap();
            let after: Vec<Msg> = input_until(&next, &key(42, false), 50);
            let typed = |m: &&Msg| Press::of(m).is_some();
            let after: Vec<_> = after.iter().filter(typed).cloned().collect();
            assert_eq!(after, [key(31, true), key(31, false), key(42, false)]);
            let at = |f: &dyn Fn(&Msg) -> bool| got.iter().position(f);
            let entered = at(&|m| matches!(m, Msg::Enter { .. }));
            assert!(entered.is_some(), "secure {secure}: {got:?}");
            assert!(
                at(&|m| holds_of(m) == Some((42, true))) > entered,
                "{got:?}"
            );
            assert!(!got.iter().any(|m| Press::of(m).is_some()), "{got:?}");
            let Some(Msg::Late {
                word: said,
                first,
                presses,
            }) = got.last()
            else {
                unreachable!()
            };
            assert_eq!((*said, *first), (word, 2));
            let all: Vec<_> = presses.iter().map(|p| (p.code, p.down)).collect();
            assert_eq!(all, [(30, true), (30, false), (48, true), (48, false)]);
            r.user_got_nothing();
            r.script.send(Input::Raw(-3000, 0)).unwrap();
            wait_for("the cursor back", || !r.on_client());
        }
    }

    #[test]
    fn what_is_typed_for_an_administrators_window_waits_a_second_for_the_next_helper() {
        for secure in [false, true] {
            let mut r = raised(secure);
            drop(r.stops());
            thread::sleep(Duration::from_millis(50));
            r.types(&[30]);
            let typed = Instant::now();
            r.user_got_nothing();
            if secure {
                wait_for("the cursor back", || !r.on_client());
            } else {
                wait_moving(&r.script, &r.user, |m| {
                    assert!(Press::of(m).is_none() && holds_of(m).is_none(), "{m:?}");
                    assert!(!matches!(m, Msg::Late { .. }), "{m:?}");
                    matches!(m, Msg::Enter { .. })
                });
            }
            let waited = typed.elapsed();
            assert!(waited > Duration::from_millis(600), "{waited:?}");
            // None of it goes in later, nor has the next one anything down.
            let (next, _say, _socket) = r.next_helper();
            thread::sleep(Duration::from_millis(300));
            if secure {
                r.script.send(Input::Local(1919, 300)).unwrap();
            }
            r.script.send(Input::Key(0x10, 42, false)).unwrap();
            wait_moving(&r.script, &next, |m| {
                assert!(!matches!(m, Msg::Late { .. }), "{m:?}");
                assert!(!matches!(m, Msg::Key { down: true, .. }), "{m:?}");
                assert!(!matches!(holds_of(m), Some((_, true))), "{m:?}");
                matches!(m, Msg::Enter { .. })
            });
        }
    }

    #[test]
    fn a_helper_that_hangs_with_an_administrators_window_in_front_has_the_input_as_it_gets_on() {
        for secure in [false, true] {
            let mut r = raised(secure);
            let (helper, _) = r.stops();
            for _ in 0..8 {
                r.types(&[30]);
                thread::sleep(Duration::from_millis(100));
            }
            r.types(&[48]);
            let (got, _say) = answering(helper);
            let went: Vec<Msg> = input_until(&got, &key(48, false), 100);
            let down = |code: u32| went.iter().filter(|m| **m == key(code, true)).count();
            assert_eq!((down(30), down(48)), (8, 1), "{went:?}");
            assert!(!went.contains(&Msg::Leave), "{went:?}");
            r.user_got_nothing();
        }
    }

    /// The next helper the service starts, which answers nothing yet.
    fn silent_helper(r: &Raised) -> (Conn, UdpSocket) {
        let mut h = hello_as(r.addr, "a", 1920, 1080, true).0;
        let socket = punch_with(&h, r.addr, TAKES);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        (h, socket)
    }

    /// What `helper` is given to go on with, as the word, the first number
    /// and the keys: all the `Msg::Late` that come before the key held since
    /// [`raised`], let go of once the first of them came.
    fn carried_to(r: &Raised, helper: &mut Conn) -> Vec<(u64, u64, Vec<u32>)> {
        let mut all = Vec::new();
        loop {
            match helper.recv().unwrap() {
                Msg::Late {
                    word,
                    first,
                    presses,
                } => {
                    assert!(presses.iter().all(|p| p.button.is_none()));
                    if all.is_empty() {
                        r.script.send(Input::Key(0x10, 42, false)).unwrap();
                    }
                    all.push((word, first, presses.iter().map(|p| p.code).collect()));
                }
                m if m == key(42, false) => return all,
                m => assert!(!matches!(m, Msg::Helper(HelperNote::Word { .. })), "{m:?}"),
            }
        }
    }

    #[test]
    fn what_the_next_helper_did_not_answer_for_goes_to_the_one_after_it() {
        for secure in [false, true] {
            let mut r = raised(secure);
            let (helper, word) = r.stops();
            r.types(&[30]);
            thread::sleep(Duration::from_millis(20));
            drop(helper);
            thread::sleep(Duration::from_millis(50));
            // The mouse goes on meanwhile: the next one is where it is now.
            r.script.send(Input::Raw(0, 40)).unwrap();
            let (mut next, _socket) = silent_helper(&r);
            let mut entered = None;
            let late = loop {
                match next.recv().unwrap() {
                    Msg::Enter { y, .. } => entered = Some(y),
                    m @ Msg::Late { .. } => break m,
                    m => assert!(!matches!(m, Msg::Helper(HelperNote::Word { .. })), "{m:?}"),
                }
            };
            assert_eq!(entered, Some(340), "secure {secure}: before what was typed");
            let Msg::Late {
                word: said, first, ..
            } = late
            else {
                unreachable!()
            };
            assert_eq!((said, first), (word, 2));
            // It is sent more, and is gone before it answered for any.
            r.types(&[48]);
            thread::sleep(Duration::from_millis(20));
            drop(next);
            thread::sleep(Duration::from_millis(50));
            r.types(&[31]);
            let (mut after, _socket) = silent_helper(&r);
            let all = carried_to(&r, &mut after);
            // With the word of the first, and its numbers: what either put in
            // of them, only this one sees.
            assert_eq!(all, [(word, 2, vec![30, 30, 48, 48, 31, 31])]);
            r.user_got_nothing();
            // Once it answered for them, they are nobody's any more.
            let (got, say) = answering(after);
            thread::sleep(PING_QUICK * 3);
            ends(&say);
            drop(got);
            thread::sleep(Duration::from_millis(50));
            let (last, _say, _socket) = r.next_helper();
            wait_got(&last, 5, |m| {
                assert!(!matches!(m, Msg::Late { .. }), "{m:?}");
                matches!(m, Msg::Helper(HelperNote::Word { .. })).then_some(())
            });
        }
    }

    #[test]
    fn a_helper_that_connects_again_goes_on_with_what_its_older_connection_was_sent() {
        let mut r = raised(true);
        // Its network dropped the connection, which is there still for the
        // server.
        let (_older, word) = r.stops();
        r.types(&[30]);
        thread::sleep(Duration::from_millis(50));
        let (mut again, _socket) = silent_helper(&r);
        assert_eq!(carried_to(&r, &mut again), [(word, 2, vec![30, 30])]);
        r.user_got_nothing();
    }

    #[test]
    fn the_input_waits_for_a_next_helper_that_is_seen_to_come() {
        let mut r = raised(true);
        let (helper, word) = r.stops();
        drop(helper);
        thread::sleep(Duration::from_millis(50));
        // A key held down repeats: more than one message takes.
        let held = [30; 100];
        r.types(&held);
        thread::sleep(Duration::from_millis(500));
        // It connects, and is slow over its handshake.
        let from = IpAddr::from([127, 0, 0, 1]);
        r.script.send(Input::Hub(Event::Coming(from))).unwrap();
        thread::sleep(Duration::from_millis(1000));
        assert!(r.on_client(), "the cursor stays while one is coming");
        let (mut next, _socket) = silent_helper(&r);
        let all = carried_to(&r, &mut next);
        let (mut n, mut codes) = (2, Vec::new());
        for (said, first, some) in all {
            assert_eq!((said, first), (word, n));
            assert!(some.len() <= LATE_AT_ONCE);
            n += some.len() as u64;
            codes.extend(some);
        }
        assert_eq!(codes, [30; 200]);
        r.user_got_nothing();
    }

    #[test]
    fn the_input_waits_for_a_next_helper_whose_handshake_is_slow() {
        let mut r = raised(true);
        let (helper, word) = r.stops();
        drop(helper);
        let gone = Instant::now();
        thread::sleep(Duration::from_millis(50));
        r.types(&[30]);
        thread::sleep(Duration::from_millis(400));
        let (slow, _) = slow_link(r.addr, 200);
        let mut next = hello_on(TcpStream::connect(slow).unwrap(), "a", 1920, 1080, true).0;
        let took = gone.elapsed();
        assert!(
            took > LATE_MOST + Duration::from_millis(200),
            "{took:?} tells nothing"
        );
        assert!(r.on_client(), "the cursor stays while one is coming");
        let _socket = punch_with(&next, r.addr, TAKES);
        next.send(&note(HelperNote::Hears)).unwrap();
        next.send(&Msg::Turn { mine: true }).unwrap();
        assert_eq!(carried_to(&r, &mut next), [(word, 2, vec![30, 30])]);
    }

    #[test]
    fn the_input_does_not_wait_for_a_connection_that_is_no_helper() {
        let mut r = raised(true);
        drop(r.stops().0);
        thread::sleep(Duration::from_millis(50));
        r.types(&[30]);
        let from = IpAddr::from([127, 0, 0, 1]);
        r.script.send(Input::Hub(Event::Coming(from))).unwrap();
        let since = Instant::now();
        thread::sleep(Duration::from_millis(1200));
        assert!(r.on_client());
        // Its handshake ends without a client.
        r.script.send(Input::Hub(Event::CameNot(from))).unwrap();
        wait_for("the cursor back", || !r.on_client());
        assert!(since.elapsed() < HANDSHAKE_TIMEOUT - Duration::from_secs(1));
        // None of it goes in later.
        let (next, _say, _socket) = r.next_helper();
        thread::sleep(Duration::from_millis(300));
        r.script.send(Input::Local(1919, 300)).unwrap();
        wait_moving(&r.script, &next, |m| {
            assert!(!matches!(m, Msg::Late { .. }), "{m:?}");
            matches!(m, Msg::Enter { .. })
        });
    }

    #[test]
    fn a_helper_that_hangs_for_long_with_an_administrators_window_in_front_keeps_the_input() {
        let mut r = raised(false);
        let (helper, _) = r.stops();
        // Longer than a helper that is gone is waited for, once it is known
        // to hang.
        for _ in 0..25 {
            r.types(&[30]);
            thread::sleep(Duration::from_millis(100));
        }
        r.types(&[48]);
        let (got, _say) = answering(helper);
        let went: Vec<Msg> = input_until(&got, &key(48, false), 100);
        let down = |code: u32| went.iter().filter(|m| **m == key(code, true)).count();
        assert_eq!((down(30), down(48)), (25, 1), "{went:?}");
        assert!(!went.contains(&Msg::Leave), "{went:?}");
        r.user_got_nothing();
    }

    #[test]
    fn what_was_typed_before_another_window_came_to_the_front_is_not_for_the_next_helper() {
        let mut r = raised(false);
        drop(r.stops().0);
        thread::sleep(Duration::from_millis(50));
        r.types(&[30]);
        thread::sleep(Duration::from_millis(50));
        // Another administrator's window, the user's Floe says.
        says(&r.user_say, front_told(0, 0));
        r.types(&[48]);
        let (next, _say, _socket) = r.next_helper();
        // It counts anew.
        wait_got(&next, 5, |m| {
            assert!(!matches!(m, Msg::Late { .. }), "{m:?}");
            matches!(m, Msg::Helper(HelperNote::Word { .. })).then_some(())
        });
        none_within(&next, 300, |m| {
            matches!(m, Msg::Late { .. } | Msg::Key { down: true, .. })
        });
        r.user_got_nothing();
    }

    /// The user's Floe is asked again what is in front as the next helper
    /// comes, and may answer before that one has the turn.
    #[test]
    fn an_answer_of_what_is_in_front_as_the_next_helper_comes_is_no_other_window() {
        for changed in [false, true] {
            // On a slow machine the next helper may have the turn only after
            // the server waited for it, and the user's Floe has the input then.
            let in_time = (0..8).any(|_| next_helper_after_an_answer(changed));
            assert!(in_time, "the next helper never had the turn in time");
        }
    }

    /// Whether the next helper had the turn before the server would have given
    /// the input to the user's Floe ([`NEXT_READY`]).
    fn next_helper_after_an_answer(changed: bool) -> bool {
        let mut r = raised(false);
        let (helper, word) = r.stops();
        drop(helper);
        thread::sleep(Duration::from_millis(50));
        r.types(&[30]);
        let comes = Instant::now();
        let h = hello_as(r.addr, "a", 1920, 1080, true).0;
        let _socket = punch_with(&h, r.addr, TAKES);
        let (next, say) = answering(h);
        says(&say, note(HelperNote::Hears));
        wait_got(&r.user, 5, |m| {
            (m == note(HelperNote::AskFront(0))).then_some(())
        });
        for _ in 0..=u8::from(changed) {
            says(&r.user_say, front_told(0, 0));
        }
        thread::sleep(Duration::from_millis(50));
        says(&say, Msg::Turn { mine: true });
        r.types(&[48]);
        let mut carried = Vec::new();
        wait_got(&next, 5, |m| {
            if let Msg::Late { word, presses, .. } = &m {
                carried.push((*word, presses.iter().map(|p| p.code).collect::<Vec<_>>()));
            }
            (m == key(48, false) || carried.iter().any(|c| c.1.contains(&48))).then_some(())
        });
        let late = comes.elapsed() >= NEXT_READY;
        let of_30 = carried.iter().filter(|c| c.1.starts_with(&[30, 30]));
        let of_30: Vec<u64> = of_30.map(|c| c.0).collect();
        let want = if changed { vec![] } else { vec![word] };
        let user = all_within(&r.user, 50);
        let none = !user.iter().any(tells_input);
        let right = of_30 == want && none;
        assert!(right || late, "changed {changed}: {carried:?}, {user:?}");
        right
    }

    #[test]
    fn a_users_floe_that_lets_go_gets_nothing_once_the_helper_was_waited_for() {
        let mut r = raised(false);
        drop(r.stops().0);
        // As it does once it is told that the helper takes its input no more,
        // with an administrator's window in front.
        says(&r.user_say, Msg::Turn { mine: false });
        r.types(&[30]);
        wait_for("the cursor back", || !r.on_client());
        r.types(&[48]);
        r.user_got_nothing();
    }

    #[test]
    fn a_new_0_4_helper_looks_at_what_the_users_floe_was_not_told_of() {
        let (script, addr, watch) = placed_a();
        let p = pair(addr, &watch, KEEPALIVE_HELPER, KEEPALIVE_HELPER);
        helped(&p);
        script.send(Input::Local(1919, 300)).unwrap();
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        input_until(&p.helper, &key(30, true), 0);
        // Killed: it let go of nothing.
        ends(&p.helper_say);
        says(&p.user_say, Msg::Turn { mine: true });
        thread::sleep(Duration::from_millis(300));
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        let of_key = |m: &Msg| {
            let held = matches!(m, Msg::Helper(HelperNote::HoldsKey { .. }));
            held || matches!(m, Msg::Key { .. })
        };
        let user = input_of(&p.user, 300);
        assert!(!user.iter().any(of_key), "{user:?}");

        let h = hello_as(addr, "a", 1920, 1080, true).0;
        let _socket = punch_with(&h, addr, KEEPALIVE_HELPER);
        let (helper, say) = answering(h);
        lock(&say).send(&note(HelperNote::Hears)).unwrap();
        says(&say, Msg::Turn { mine: true });
        script.send(Input::Raw(5, 0)).unwrap();
        input_until(&helper, &holds(30, false), 0);
    }

    #[test]
    fn how_many_keys_were_typed_on_a_uac_prompt_is_not_told() {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
        let _sockets = [&u, &h].map(|c| punch_with(c, addr, takes));
        let (user, user_say) = answering(u);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let gate = Arc::default();
        let (helper, _helper_say) = answering_held(h, &gate, false);
        assert_eq!(next_got(&user), note(HelperNote::On));
        assert_eq!(next_got(&user), note(HelperNote::AskFront(0)));
        says(&user_say, front_told(0, 1));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&user), note(HelperNote::Here));
        says(&user_say, front_told(0, 0));
        thread::sleep(Duration::from_millis(100));
        for down in [true, false, true, false, true, false] {
            script.send(Input::Key(0x42, 0x30, down)).unwrap();
        }
        thread::sleep(Duration::from_millis(100));
        says(&user_say, front_told(0, 1));
        thread::sleep(PING_QUICK * 3);
        // This one went in, and is down still.
        script.send(Input::Key(0x10, 42, true)).unwrap();
        thread::sleep(PING_QUICK * 3);
        let _hangs = lock(&gate);
        for down in [true, false] {
            script.send(Input::Key(0x41, 0x1E, down)).unwrap();
        }
        let (mut late, mut told) = (None, Vec::new());
        wait_moving(&script, &user, |m| {
            if let Msg::Helper(HelperNote::AskFront(n)) = m {
                lock(&user_say).send(&front_told(*n, 5000)).unwrap();
            }
            if matches!(m, Msg::Helper(HelperNote::HoldsKey { .. })) {
                told.push(m.clone());
            }
            if let Msg::Late { word, first, .. } = m {
                late = Some((*word, *first));
            }
            late.is_some()
        });
        let words = words_of(&helper);
        assert_eq!(words.len(), 2, "one more as its own window is in front");
        assert!(words.iter().all(|&(_, sent)| sent == 0));
        assert_eq!(late, Some((words[1].0, 2)));
        assert_eq!(told, [holds(42, true)]);
    }

    #[test]
    fn what_a_killed_helper_had_yet_to_put_in_goes_to_the_users_floe_with_the_mouse_at_rest() {
        // For how long its user's window has been in front as that is asked,
        // if it answers; whether an administrator's was before.
        for (own_ms, raised) in [
            (Some(u32::MAX), false),
            (Some(1), false),
            (None, false),
            (Some(u32::MAX), true),
        ] {
            let case = (own_ms, raised);
            let tells = |n, own_ms| front_told(n, own_ms);
            let (script, addr, watch) = placed_a();
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let mut h = hello_as(addr, "a", 1920, 1080, true).0;
            let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
            let _sockets = [&u, &h].map(|c| punch_with(c, addr, takes));
            let (user, user_say) = answering(u);
            h.send(&note(HelperNote::Hears)).unwrap();
            h.send(&Msg::Turn { mine: true }).unwrap();
            assert_eq!(next_got(&user), note(HelperNote::On));
            assert_eq!(next_got(&user), note(HelperNote::AskFront(0)));
            says(&user_say, tells(0, (!raised).into()));
            thread::sleep(Duration::from_millis(100));
            script.send(Input::Local(1919, 300)).unwrap();
            assert_eq!(next_got(&user), note(HelperNote::Here));
            script.send(Input::Key(0x41, 0x1E, true)).unwrap();
            for dy in [120, -15] {
                script.send(Input::Wheel(0, dy)).unwrap();
            }
            script.send(Input::Key(0x41, 0x1E, false)).unwrap();
            thread::sleep(Duration::from_millis(20));
            // It put in none of these.
            drop(h);
            let killed = Instant::now();
            let (mut late, mut asked, mut entered) = (None, 0, false);
            while killed.elapsed() < Duration::from_millis(400) && late.is_none() {
                let Ok((_, Ok(m))) = user.recv_timeout(Duration::from_millis(50)) else {
                    continue;
                };
                match m {
                    Msg::Helper(HelperNote::AskFront(n)) => {
                        asked += 1;
                        if let Some(own_ms) = own_ms {
                            says(&user_say, tells(n, own_ms));
                        }
                    }
                    Msg::Late { .. } => late = Some(m),
                    Msg::Enter { .. } => entered = true,
                    _ => {}
                }
            }
            assert_eq!(asked, u32::from(!raised), "{case:?}");
            let Some(Msg::Late { first, presses, .. }) = late else {
                assert!(raised || own_ms != Some(u32::MAX), "{case:?}: not told");
                // It has the input all the same.
                if !entered {
                    script.send(Input::Raw(1, 0)).unwrap();
                    let enters = |m: &Msg| matches!(m, Msg::Enter { .. });
                    wait_got(&user, 5, |m| enters(&m).then_some(()));
                }
                continue;
            };
            assert!(!raised && own_ms == Some(u32::MAX), "{case:?}: told");
            assert_eq!(first, 1);
            let turn = |p: &LatePress| p.wheel.map(|w| (w.dx, w.dy));
            let all: Vec<_> = presses.iter().map(|p| (p.code, p.down, turn(p))).collect();
            let want = [
                (30, true, None),
                (0, false, Some((0, 120))),
                (0, false, Some((0, -15))),
                (30, false, None),
            ];
            assert_eq!(all, want);
        }
    }

    #[test]
    fn what_a_helper_had_yet_to_put_in_is_not_lost_as_it_connects_again_at_once() {
        // Whether the server knows that the connection before is over; whether
        // the user's Floe answers what is in front there.
        for (known, answers) in [(false, true), (true, true), (false, false)] {
            let case = (known, answers);
            let (script, addr, watch) = placed_a();
            let u = hello(addr, "a", 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let mut h = hello_as(addr, "a", 1920, 1080, true).0;
            let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
            let _sockets = [&u, &h].map(|c| punch_with(c, addr, takes));
            let (user, user_say) = answering(u);
            h.send(&note(HelperNote::Hears)).unwrap();
            h.send(&Msg::Turn { mine: true }).unwrap();
            assert_eq!(next_got(&user), note(HelperNote::On));
            assert_eq!(next_got(&user), note(HelperNote::AskFront(0)));
            says(&user_say, front_told(0, u32::MAX));
            thread::sleep(Duration::from_millis(100));
            script.send(Input::Local(1919, 300)).unwrap();
            assert_eq!(next_got(&user), note(HelperNote::Here));
            for down in [true, false] {
                script.send(Input::Key(0x41, 0x1E, down)).unwrap();
            }
            thread::sleep(Duration::from_millis(20));
            // It put in none of these, and is there again.
            if known {
                let socket = h.try_clone_socket().unwrap();
                socket.shutdown(std::net::Shutdown::Both).unwrap();
            }
            let next = thread::spawn(move || {
                let n = hello_as(addr, "a", 1920, 1080, true).0;
                let socket = punch_with(&n, addr, takes);
                let (got, say) = answering(n);
                says(&say, note(HelperNote::Hears));
                says(&say, Msg::Turn { mine: true });
                (got, say, socket)
            });
            let since = Instant::now();
            let mut late = None;
            while since.elapsed() < Duration::from_millis(1000) && late.is_none() {
                let Ok((_, Ok(m))) = user.recv_timeout(Duration::from_millis(50)) else {
                    continue;
                };
                match m {
                    Msg::Helper(HelperNote::AskFront(n)) if answers => {
                        says(&user_say, front_told(n, u32::MAX));
                    }
                    Msg::Late { .. } => late = Some(m),
                    _ => {}
                }
            }
            let _next = next.join().unwrap();
            drop(h);
            let Some(Msg::Late { first, presses, .. }) = late else {
                assert!(!answers, "{case:?}: lost");
                continue;
            };
            assert!(answers, "{case:?}: told");
            let all: Vec<_> = presses.iter().map(|p| (p.code, p.down)).collect();
            assert_eq!(first, 1, "{case:?}");
            assert_eq!(all, [(30, true), (30, false)], "{case:?}");
        }
    }

    #[test]
    fn a_helper_that_gets_on_waits_until_the_users_floe_put_in_what_it_had_left() {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
        // The user's Floe says that it gets on all the while, as busy as it
        // is; the helper once it does.
        let mut senders =
            [&u, &h].map(|c| c.motion_sender(UdpSocket::bind("127.0.0.1:0").unwrap(), addr));
        let (ended, helper_on) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        for s in &mut senders {
            s.send(takes, 0).unwrap();
        }
        let beating = {
            let (ended, helper_on) = (ended.clone(), helper_on.clone());
            thread::spawn(move || {
                while !ended.load(Ordering::Acquire) {
                    senders[0].send(takes, KEEPALIVE_BEAT).unwrap();
                    // Nor is one that comes before the server has the session
                    // the only one.
                    let on = helper_on.load(Ordering::Acquire);
                    let beat = if on { KEEPALIVE_BEAT } else { 0 };
                    senders[1].send(takes, beat).unwrap();
                    thread::sleep(Duration::from_millis(50));
                }
            })
        };
        // Takes a while over what the helper left.
        let puts_in = Arc::new(AtomicBool::new(false));
        let (user, user_say) = {
            let puts_in = puts_in.clone();
            let (mut reader, writer) = u.split();
            let recv = move || {
                while puts_in.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
                let m = reader.recv();
                if matches!(m, Ok(Msg::Late { .. } | Msg::Key { down: true, .. })) {
                    puts_in.store(true, Ordering::Release);
                }
                m
            };
            answering_with(recv, writer)
        };
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let gate = Arc::default();
        let (helper, _helper_say) = answering_held(h, &gate, false);
        assert_eq!(next_got(&user), note(HelperNote::On));
        let tells = |n| front_told(n, 5000);
        assert_eq!(next_got(&user), note(HelperNote::AskFront(0)));
        says(&user_say, tells(0));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&user), note(HelperNote::Here));
        thread::sleep(PING_QUICK * 3);
        let hangs = lock(&gate);
        input_of(&helper, 0);
        for down in [true, false] {
            script.send(Input::Key(0x41, 0x1E, down)).unwrap();
        }
        wait_moving(&script, &user, |m| {
            if let Msg::Helper(HelperNote::AskFront(n)) = m {
                lock(&user_say).send(&tells(*n)).unwrap();
            }
            matches!(m, Msg::Late { .. })
        });
        helper_on.store(true, Ordering::Release);
        drop(hangs);
        let enters = |m: &Msg| matches!(m, Msg::Enter { .. });
        // The one from before it hung.
        wait_got(&helper, 5, |m| (m == note(HelperNote::Kept)).then_some(m));
        // Longer than a side that does not get on is waited for.
        for _ in 0..100 {
            script.send(Input::Raw(1, 0)).unwrap();
            none_within(&helper, 10, enters);
        }
        // Nor before a key that came behind that went in.
        script.send(Input::Key(0x42, 0x30, true)).unwrap();
        thread::sleep(PING_QUICK * 2);
        puts_in.store(false, Ordering::Release);
        wait_for("the key", || puts_in.load(Ordering::Acquire));
        for _ in 0..10 {
            script.send(Input::Raw(1, 0)).unwrap();
            none_within(&helper, 10, enters);
        }
        puts_in.store(false, Ordering::Release);
        wait_moving(&script, &helper, enters);
        ended.store(true, Ordering::Release);
        beating.join().unwrap();
    }

    #[test]
    fn a_users_floe_held_up_with_its_helper_is_waited_for_once_the_helper_gets_on() {
        waits_for_a_users_floe_held_up("a");
    }

    /// The server's thread of the user's Floe's session is held up as it
    /// wrote the `Enter`: the ping that is due by then goes before the
    /// `Msg::Late` the hub queued meanwhile, and after it by the clock. The
    /// user's Floe answers it before it is held up itself.
    #[test]
    fn a_ping_written_before_what_the_helper_left_does_not_tell_that_it_went_in() {
        waits_for_a_users_floe_held_up(HELD_UP);
    }

    /// The server's thread of the helper's session is held up as it wrote the
    /// `Enter`, and the helper gets another word meanwhile, as its user's own
    /// window came to the front: the ping that is due by then goes before
    /// that word, and after it by the clock. The helper answers it and hangs:
    /// what is typed then is left to it, as it counts with the word it has.
    #[test]
    fn a_ping_written_before_a_helpers_word_does_not_tell_that_it_has_it() {
        let (script, addr, watch) = placed(HELD_UP);
        let u = hello(addr, HELD_UP, 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = hello_as(addr, HELD_UP, 1920, 1080, true).0;
        let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
        let _sockets = [&u, &h].map(|c| punch_with(c, addr, takes));
        let (user, user_say) = answering(u);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        // It hangs once it answered the first ping behind its second `Enter`.
        let hangs = Arc::new(AtomicBool::new(false));
        let (helper, helper_say) = {
            let hangs = hangs.clone();
            let (mut reader, writer) = h.split();
            let mut entered = 0;
            let recv = move || {
                while hangs.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
                let m = reader.recv();
                match m {
                    Ok(Msg::Enter { .. }) => entered += 1,
                    Ok(Msg::Ping { .. }) if entered == 2 => hangs.store(true, Ordering::Release),
                    _ => {}
                }
                m
            };
            answering_with(recv, writer)
        };
        assert_eq!(next_got(&user), note(HelperNote::On));
        assert_eq!(next_got(&user), note(HelperNote::AskFront(0)));
        // An administrator's window is in front.
        says(&user_say, front_told(0, 0));
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&user), note(HelperNote::Here));
        // Pinged often by now.
        thread::sleep(PING_QUICK * 3);
        // The input goes to the user's Floe and comes back.
        let enters = |m: &Msg| matches!(m, Msg::Enter { .. });
        says(&helper_say, Msg::Turn { mine: false });
        wait_moving(&script, &user, enters);
        // What it got as the cursor came is not looked at.
        input_of(&helper, 0);
        lock(&helper_say).send(&Msg::Turn { mine: true }).unwrap();
        wait_moving(&script, &helper, enters);
        // The user's own window comes to the front: another word.
        lock(&user_say).send(&front_told(0, 1)).unwrap();
        wait_for("the helper to hang", || hangs.load(Ordering::Acquire));
        thread::sleep(Duration::from_millis(300));
        for down in [true, false] {
            script.send(Input::Key(0x41, 0x1E, down)).unwrap();
        }
        wait_moving(&script, &user, |m| {
            if let Msg::Helper(HelperNote::AskFront(n)) = m {
                lock(&user_say).send(&front_told(*n, 5000)).unwrap();
            }
            enters(m)
        });
        none_within(&user, 500, |m| matches!(m, Msg::Late { .. }));
    }

    fn waits_for_a_users_floe_held_up(name: &str) {
        for gets_on in [true, false] {
            let (script, addr, watch) = placed(name);
            let u = hello(addr, name, 1920, 1080);
            wait_for("the client", || watch.get().clients.len() == 1);
            let mut h = hello_as(addr, name, 1920, 1080, true).0;
            let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
            let _sockets = [&u, &h].map(|c| punch_with(c, addr, takes));
            // Held up as it puts in what the helper left.
            let puts_in = Arc::new(AtomicBool::new(false));
            let (user, user_say) = {
                let puts_in = puts_in.clone();
                let (mut reader, writer) = u.split();
                let recv = move || {
                    while puts_in.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(1));
                    }
                    let m = reader.recv();
                    if matches!(m, Ok(Msg::Late { .. })) {
                        puts_in.store(true, Ordering::Release);
                    }
                    m
                };
                answering_with(recv, writer)
            };
            h.send(&note(HelperNote::Hears)).unwrap();
            h.send(&Msg::Turn { mine: true }).unwrap();
            let gate = Arc::default();
            let (helper, _helper_say) = answering_held(h, &gate, true);
            assert_eq!(next_got(&user), note(HelperNote::On));
            let tells = |n| front_told(n, 5000);
            assert_eq!(next_got(&user), note(HelperNote::AskFront(0)));
            says(&user_say, tells(0));
            thread::sleep(Duration::from_millis(200));
            script.send(Input::Local(1919, 300)).unwrap();
            assert_eq!(next_got(&user), note(HelperNote::Here));
            thread::sleep(PING_QUICK * 3);
            let hangs = lock(&gate);
            input_of(&helper, 0);
            for down in [true, false] {
                script.send(Input::Key(0x41, 0x1E, down)).unwrap();
            }
            wait_moving(&script, &user, |m| {
                if let Msg::Helper(HelperNote::AskFront(n)) = m {
                    lock(&user_say).send(&tells(*n)).unwrap();
                }
                matches!(m, Msg::Late { .. })
            });
            // Neither answers for longer than one that hangs is waited for.
            thread::sleep(HANG + PING_QUICK * 2);
            // The server waits from when it hears the helper again, which is
            // no sooner than now. On a slow computer all of that may be over
            // before the helper was told that the input is elsewhere.
            let back = Instant::now();
            drop(hangs);
            let enters = |m: &Msg| matches!(m, Msg::Enter { .. });
            wait_got(&helper, 5, |m| (m == note(HelperNote::Kept)).then_some(m));
            while back.elapsed() < HANG / 2 {
                script.send(Input::Raw(1, 0)).unwrap();
                none_within(&helper, 10, enters);
            }
            // One that hangs all the same is not waited for for ever.
            puts_in.store(!gets_on, Ordering::Release);
            let since = Instant::now();
            let at = wait_moving(&script, &helper, enters);
            let took = at.duration_since(since);
            assert!(took < HANG * 3, "{gets_on}: {took:?}");
        }
    }

    #[test]
    fn a_helper_that_gets_on_waits_until_the_users_floe_looked_at_what_it_had_left() {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        let takes = KEEPALIVE_HELPER | KEEPALIVE_LATE;
        let _sockets = [&u, &h].map(|c| punch_with(c, addr, takes));
        // Takes a while to look whether the key is down.
        let looks = Arc::new(AtomicBool::new(false));
        let (user, user_say) = {
            let looks = looks.clone();
            let (mut reader, writer) = u.split();
            let recv = move || {
                while looks.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
                let m = reader.recv();
                if matches!(&m, Ok(m) if *m == holds(30, false)) {
                    looks.store(true, Ordering::Release);
                }
                m
            };
            answering_with(recv, writer)
        };
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        let gate = Arc::default();
        let (helper, _helper_say) = answering_held(h, &gate, true);
        assert_eq!(next_got(&user), note(HelperNote::On));
        let tells = |n| front_told(n, 5000);
        assert_eq!(next_got(&user), note(HelperNote::AskFront(0)));
        says(&user_say, tells(0));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&user), note(HelperNote::Here));
        thread::sleep(PING_QUICK * 3);
        let hangs = lock(&gate);
        input_of(&helper, 0);
        for down in [true, false] {
            script.send(Input::Key(0x41, 0x1E, down)).unwrap();
        }
        wait_moving(&script, &user, |m| {
            if let Msg::Helper(HelperNote::AskFront(n)) = m {
                lock(&user_say).send(&tells(*n)).unwrap();
            }
            matches!(m, Msg::Late { .. })
        });
        // That is in there for long as the helper gets on.
        thread::sleep(PING_QUICK * 5);
        assert!(!looks.load(Ordering::Acquire));
        let back = Instant::now();
        drop(hangs);
        let enters = |m: &Msg| matches!(m, Msg::Enter { .. });
        wait_got(&helper, 5, |m| (m == note(HelperNote::Kept)).then_some(m));
        wait_for("it to look", || looks.load(Ordering::Acquire));
        while back.elapsed() < HANG / 2 {
            script.send(Input::Raw(1, 0)).unwrap();
            none_within(&helper, 10, enters);
        }
        looks.store(false, Ordering::Release);
        wait_moving(&script, &helper, enters);
    }

    #[test]
    fn a_helper_whose_answers_are_held_up_on_a_lossy_network_keeps_the_input() {
        let (script, addr, watch) = placed_a();
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let mut h = hello_as(addr, "a", 1920, 1080, true).0;
        // Both say that they get on all the while.
        let mut senders =
            [&u, &h].map(|c| c.motion_sender(UdpSocket::bind("127.0.0.1:0").unwrap(), addr));
        let ended = Arc::new(AtomicBool::new(false));
        let beating = {
            let ended = ended.clone();
            thread::spawn(move || {
                while !ended.load(Ordering::Acquire) {
                    for s in &mut senders {
                        s.send(KEEPALIVE_HELPER, KEEPALIVE_BEAT).unwrap();
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            })
        };
        let (user, _user_say) = answering(u);
        h.send(&note(HelperNote::Hears)).unwrap();
        h.send(&Msg::Turn { mine: true }).unwrap();
        // Holds up its answers, and all after them, for as long as told, as
        // a segment lost does until it is sent again.
        let (hold, held) = mpsc::channel::<Duration>();
        let (mut reader, mut writer) = h.split();
        let answers = thread::spawn(move || {
            let mut downs = 0;
            loop {
                match reader.recv() {
                    Ok(Msg::Ping { t_us }) => {
                        if let Ok(d) = held.try_recv() {
                            thread::sleep(d);
                        }
                        if writer.send(&Msg::Pong { t_us }).is_err() {
                            return downs;
                        }
                    }
                    Ok(Msg::Key { down, .. }) => downs += u32::from(down),
                    Ok(_) => {}
                    Err(_) => return downs,
                }
            }
        });
        assert_eq!(next_got(&user), note(HelperNote::On));
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next_got(&user), note(HelperNote::Here));
        let mut typed = 0;
        // Lost once, then three times and four times in a row.
        for lost in [230, 780, 1600] {
            hold.send(Duration::from_millis(lost)).unwrap();
            for _ in 0..40 {
                for down in [true, false] {
                    script.send(Input::Key(0x41, 0x1E, down)).unwrap();
                }
                typed += 1;
                thread::sleep(Duration::from_millis(50));
            }
        }
        assert_eq!(input_of(&user, 0), []);
        drop(script);
        drop(watch);
        assert_eq!(answers.join().unwrap(), typed);
        ended.store(true, Ordering::Release);
        beating.join().unwrap();
    }

    #[test]
    fn a_users_floe_gone_in_a_drag_or_off_its_desktop_leaves_the_input_to_the_helper() {
        for gone in [true, false] {
            let two = two_clients("helped-drag-gone", false, true);
            let (helper, _say, _socket) = helper_of_a(&two);
            two.drag_onto_a("one.txt");
            if gone {
                ends(&two.a_say);
            } else {
                // A UAC prompt: the desktop is another.
                two.say_a(Msg::Turn { mine: false });
            }
            thread::sleep(Duration::from_millis(300));
            two.script.send(Input::Key(0x41, 0x1E, true)).unwrap();
            wait_got(&helper, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
            wait_got(&helper, 5, |m| (m == key(30, true)).then_some(()));
        }
    }

    #[test]
    fn a_drag_off_a_helped_client_is_its_users_floes() {
        let two = two_clients("helped-drag-off", false, true);
        let (helper, _say, _socket) = helper_of_a(&two);
        two.script.send(Input::Local(1919, 300)).unwrap();
        two.script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
        wait_got(&helper, 5, |m| {
            matches!(m, Msg::Button { down: true, .. }).then_some(())
        });
        // The user's Floe sees the drag at its border and sends its files.
        let id = two.drag_off_a(1, "off.txt", 3000);
        wait_got(&two.b, 5, |m| {
            matches!(m, Msg::DragFiles { transfer_id, .. } if transfer_id == id).then_some(())
        });
        // The helper lets go of the button, and hears nothing of the drag.
        wait_got(&helper, 5, |m| {
            assert!(!matches!(m, Msg::DragSend { .. }), "{m:?}");
            matches!(m, Msg::Leave).then_some(())
        });
        assert_eq!(next_got(&two.a), note(HelperNote::Away));
        // How it landed goes to the user's Floe.
        two.say_b(Msg::DragLanded {
            transfer_id: id,
            taken: true,
        });
        let landed = Msg::DragLanded {
            transfer_id: id,
            taken: true,
        };
        wait_got(&two.a, 5, |m| (m == landed).then_some(()));
    }

    /// The server of [`placed_a`], on both loopback addresses: one
    /// client connection from 127.0.0.1 and another from ::1 come from
    /// two addresses. `None` where there is no IPv6 loopback.
    #[cfg(target_os = "linux")]
    fn placed_a_on_both(
        files_root: Option<std::path::PathBuf>,
    ) -> Option<(mpsc::Sender<Input>, SocketAddr, SocketAddr, Running)> {
        if TcpListener::bind("[::1]:0").is_err() {
            eprintln!("no IPv6 loopback here: not looked at");
            return None;
        }
        let (script, inputs) = mpsc::channel();
        let cfg = config(vec![Placement {
            name: Some("a".into()),
            ..Placement::unnamed(Side::Right)
        }]);
        let (addr, server) = start_on(
            ports_on("[::]:0"),
            files_root,
            cfg,
            scripted(Arc::default(), inputs),
            no_clipboard,
        );
        let v4 = SocketAddr::from(([127, 0, 0, 1], addr.port()));
        let v6 = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, addr.port()));
        Some((script, v4, v6, server))
    }

    /// Whether the server closes `c` within 5 seconds, pings answered.
    #[cfg(target_os = "linux")]
    fn closed_soon(c: &mut Conn) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let _ = c.send(&Msg::Ping { t_us: 1 });
        while Instant::now() < deadline {
            match c.recv() {
                Ok(Msg::Ping { t_us }) => {
                    let _ = c.send(&Msg::Pong { t_us });
                }
                Ok(Msg::Pong { .. }) => {
                    thread::sleep(Duration::from_millis(20));
                    let _ = c.send(&Msg::Ping { t_us: 1 });
                }
                Ok(_) => {}
                Err(ProtoError::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return false;
                }
                Err(_) => return true,
            }
        }
        false
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_input_helper_from_elsewhere_than_its_users_floe_is_closed_and_gets_no_input() {
        let Some((script, v4, v6, watch)) = placed_a_on_both(None) else {
            return;
        };
        let mut user = hello(v4, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        // Another client with the pairing secret says hello as a's input
        // helper, from elsewhere, and says it has the turn: closed.
        let mut stray = hello_as(v6, "a", 1920, 1200, true).0;
        let _ = stray.send(&Msg::Turn { mine: true });
        assert!(closed_soon(&mut stray), "the stray helper stays connected");
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(answered(&mut user), Msg::Enter { x: 0, y: 300 });
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        assert_eq!(
            answered(&mut user),
            Msg::Key {
                code: 30,
                down: true
            }
        );

        // Its own helper, from where its user's Floe is, takes the turn.
        let mut helper = hello_as(v4, "a", 1920, 1080, true).0;
        thread::sleep(Duration::from_millis(200));
        turn(&mut helper, true);
        script.send(Input::Raw(1, 0)).unwrap();
        assert_eq!(
            answered(&mut user),
            Msg::Key {
                code: 30,
                down: false
            }
        );
        assert_eq!(answered(&mut user), Msg::Turn { mine: false });
        assert!(matches!(answered(&mut helper), Msg::Enter { .. }));
    }

    /// The takeovers of the client `name` told so far. Each test that looks
    /// has a client name of its own.
    #[cfg(target_os = "linux")]
    fn takeovers(name: &str) -> Vec<(IpAddr, IpAddr)> {
        static TOLD: Mutex<Vec<Takeover>> = Mutex::new(Vec::new());
        report_takeovers(|t| lock(&TOLD).push(t));
        let told = lock(&TOLD);
        told.iter()
            .filter(|t| t.name.eq_ignore_ascii_case(name))
            .map(|t| (t.from, t.to))
            .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_client_taken_over_from_another_address_is_told_and_one_from_its_own_is_not() {
        let Some((_script, v4, v6, _watch)) = placed_a_on_both(None) else {
            return;
        };
        let name = "taken-over";
        assert_eq!(takeovers(name), []);
        // The user's Floe and its input helper, each connecting again.
        let mut user = hello(v4, name, 1920, 1080);
        let mut helper = hello_as(v4, name, 1920, 1080, true).0;
        let _user = hello(v4, name, 1920, 1080);
        assert!(closed_soon(&mut user));
        let _helper = hello_as(v4, name, 1920, 1080, true).0;
        assert!(closed_soon(&mut helper));
        // A helper from elsewhere is closed itself: nothing was taken over.
        let mut stray = hello_as(v6, name, 1920, 1080, true).0;
        assert!(closed_soon(&mut stray));
        assert_eq!(takeovers(name), []);
        // From elsewhere, both older connections go: told once.
        let mut moved = hello(v6, "Taken-Over", 1920, 1080);
        wait_for("the takeover", || !takeovers(name).is_empty());
        let _helper = hello_as(v6, name, 1920, 1080, true).0;
        quiet(&mut moved, 300);
        assert_eq!(takeovers(name), [(v4.ip(), v6.ip())]);
        drop(moved);
        drop(_helper);
        // A user's Floe closing a helper from another address, and a helper
        // closing one: a computer with two addresses, not told.
        let pair = "taken-over-pair";
        let mut helper = hello_as(v6, pair, 1920, 1080, true).0;
        let user = hello(v4, pair, 1920, 1080);
        assert!(closed_soon(&mut helper));
        drop(user);
        thread::sleep(Duration::from_millis(500));
        let mut helper = hello_as(v6, pair, 1920, 1080, true).0;
        let _other = hello_as(v4, pair, 1920, 1080, true).0;
        assert!(closed_soon(&mut helper));
        thread::sleep(Duration::from_millis(300));
        assert_eq!(takeovers(pair), []);
        // One that ended before is not taken over from.
        let mut back = hello(v4, name, 1920, 1080);
        quiet(&mut back, 300);
        assert_eq!(takeovers(name).len(), 1);
    }

    /// The server with one unnamed placement, on both loopback addresses
    /// (see [`placed_a_on_both`]).
    #[cfg(target_os = "linux")]
    fn unnamed_on_both() -> Option<(mpsc::Sender<Input>, SocketAddr, SocketAddr, Running)> {
        if TcpListener::bind("[::1]:0").is_err() {
            eprintln!("no IPv6 loopback here: not looked at");
            return None;
        }
        let (script, inputs) = mpsc::channel();
        let (addr, server) = start_on(
            ports_on("[::]:0"),
            None,
            single(),
            scripted(Arc::default(), inputs),
            no_clipboard,
        );
        let v4 = SocketAddr::from(([127, 0, 0, 1], addr.port()));
        let v6 = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, addr.port()));
        Some((script, v4, v6, server))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_client_pushed_out_by_one_of_another_name_is_told() {
        let Some((_script, v4, v6, watch)) = unnamed_on_both() else {
            return;
        };
        let there = |n: usize| wait_for("the clients", || watch.get().clients.len() == n);
        // It left before the other laptop came.
        let left = hello(v4, "push-first", 1920, 1080);
        there(1);
        drop(left);
        there(0);
        let mut second = hello(v6, "push-second", 1920, 1080);
        quiet(&mut second, 1500);
        assert_eq!(takeovers("push-second"), []);
        // Another name from the same address.
        let mut third = hello(v6, "push-third", 1920, 1080);
        assert!(closed_soon(&mut second));
        quiet(&mut third, 1500);
        assert_eq!(takeovers("push-third"), []);
        // From elsewhere, while that one is there and answers.
        let mut fourth = hello(v4, "push-fourth", 1920, 1080);
        assert!(closed_soon(&mut third));
        quiet(&mut fourth, 300);
        assert_eq!(takeovers("push-fourth"), [(v6.ip(), v4.ip())]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_client_that_only_stopped_answering_is_told_as_pushed_out() {
        // False when this computer was so slow that the first one was gone.
        let pushed_out = |n: usize| {
            let Some((_script, v4, v6, watch)) = unnamed_on_both() else {
                return true;
            };
            // Its connection stays, and nothing on it is answered any more.
            let _held_up = hello(v4, "mute-first", 1920, 1080);
            let since = Instant::now();
            wait_for("the client", || watch.get().clients.len() == 1);
            thread::sleep(PING_INTERVAL * 2 + Duration::from_millis(300));
            let there = watch.get().clients.len() == 1;
            let name = format!("mute-second-{n}");
            let mut next = hello(v6, &name, 1920, 1080);
            let told = there && since.elapsed() + Duration::from_millis(100) < SILENCE_TIMEOUT;
            quiet(&mut next, 300);
            if told {
                assert_eq!(takeovers(&name), [(v4.ip(), v6.ip())]);
            }
            told
        };
        assert!((0..5).any(pushed_out), "too slow");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_client_that_said_bye_is_not_told_as_pushed_out() {
        if TcpListener::bind("[::1]:0").is_err() {
            eprintln!("no IPv6 loopback here: not looked at");
            return;
        }
        for bye in [false, true] {
            // The hub is held up from the first client on, and hears of the
            // second before it hears that the first is gone.
            let (go, wait) = mpsc::channel::<()>();
            let running = fake_capture(Arc::default());
            let (addr, _server) = start_on(
                ports_on("[::]:0"),
                None,
                single(),
                Box::new(move |p| {
                    let _ = wait.recv();
                    running(p)
                }),
                no_clipboard,
            );
            let v4 = SocketAddr::from(([127, 0, 0, 1], addr.port()));
            let v6 = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, addr.port()));
            let name = format!("bye-second-{bye}");
            let mut first = hello(v4, "bye-first", 1920, 1080);
            thread::sleep(Duration::from_millis(300));
            let _second = hello(v6, &name, 1920, 1080);
            thread::sleep(Duration::from_millis(300));
            if bye {
                first.send(&Msg::Bye).unwrap();
                thread::sleep(Duration::from_millis(300));
            }
            go.send(()).unwrap();
            assert!(closed_soon(&mut first));
            thread::sleep(Duration::from_millis(300));
            assert_eq!(takeovers(&name).len(), usize::from(!bye), "{bye}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn each_client_that_connects_lets_the_remote_desktop_session_ask() {
        let hub = Arc::new(Mutex::new(Vec::new()));
        let (starts, running) = (hub.clone(), fake_capture(Arc::default()));
        let (addr, _server) = start(
            config(
                [("a", Side::Right), ("b", Side::Left)]
                    .map(|(name, side)| Placement {
                        name: Some(name.into()),
                        ..Placement::unnamed(side)
                    })
                    .into(),
            ),
            Box::new(move |p| {
                lock(&starts).push(thread::current().id());
                running(p)
            }),
            no_clipboard,
        );
        let _a = hello(addr, "a", 100, 100);
        wait_for("the capture", || lock(&hub).len() == 1);
        let id = lock(&hub)[0];
        let asks = || {
            let by = lock(&remote_desktop::MAY_ASKS);
            by.iter().filter(|t| **t == id).count()
        };
        assert_eq!(asks(), 1);
        let _b = hello(addr, "b", 100, 100);
        wait_for("the second", || asks() == 2);
        assert_eq!(lock(&hub).len(), 1, "the capture was started again");
    }

    /// What [`greet`] makes of `first`, and the lines it logs.
    fn greeted(first: Msg) -> (Result<Greeting, ServerError>, Vec<String>, proto::Cipher) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            let mut c = Conn::client(TcpStream::connect(addr).unwrap(), SECRET, None).unwrap();
            c.send(&first).unwrap();
            let _ = c.recv();
        });
        let (stream, _) = listener.accept().unwrap();
        let mut conn = Conn::server(stream, SECRET, &Identity::generate().unwrap()).unwrap();
        let (tx, lines) = mpsc::channel();
        log_through(Some(tx));
        let greeting = greet(&mut conn, 1);
        log_through(None);
        let cipher = conn.cipher();
        drop(conn);
        client.join().unwrap();
        (greeting, lines.try_iter().collect(), cipher)
    }

    #[test]
    fn what_a_client_says_of_itself_stays_on_its_line_of_the_log() {
        let hello = |name: &str, app: &str| Msg::Hello {
            version: PROTOCOL_VERSION,
            screen_w: 100,
            screen_h: 100,
            name: name.into(),
            scale_pct: 100,
            monitors: Vec::new(),
            app: app.into(),
            helper: false,
        };
        let (_, lines, cipher) = greeted(hello("desk", "0.3.3"));
        assert_eq!(
            lines,
            [format!(
                "client \"desk\" Floe 0.3.3, {cipher}, screen 100x100, scale 100%, 0 monitor(s)"
            )]
        );
        let long = "x".repeat(100_000);
        let forged = format!("1\n[   1.000] forged \u{202e}{long}");
        let (greeting, lines, _) = greeted(hello(&format!("a\nb{long}"), &forged));
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains(['\n', '\u{202e}']), "{}", lines[0]);
        assert!(
            lines[0].contains("Floe 1\\n[   1.000] forged"),
            "{}",
            lines[0]
        );
        assert!(lines[0].len() < 600, "{}", lines[0].len());
        let greeting = greeting.ok().unwrap();
        assert_eq!(greeting.name.len(), CLIENT_NAME_MAX);
        // The info window shows it.
        assert!(greeting.app.starts_with("1 [   1.000] forged  xxx"));
        assert_eq!(greeting.app.len(), proto::APP_MAX);
        for app in ["0.3.0", "0.3.3", ""] {
            assert_eq!(greeted(hello("desk", app)).0.ok().unwrap().app, app);
        }
    }

    #[test]
    fn a_long_name_is_cut_where_the_status_shows_it() {
        let (addr, server) = start(single(), fake_capture(Arc::default()), no_clipboard);
        let _c = hello(addr, &"거실\n".repeat(80), 100, 100);
        wait_for("the client", || server.get().clients.len() == 1);
        let shown = "거실 ".repeat(22);
        wait_for("the status", || {
            server.status.snapshot().peer == shown[..shown.len() - ("실 ".len())]
        });
    }

    #[test]
    fn a_message_in_place_of_hello_is_told_by_its_kind_alone() {
        let (greeting, _, _) = greeted(Msg::ClipOffer {
            seq: 1,
            formats: vec![("text/plain".into(), b"hunter2".to_vec())],
        });
        let e = greeting.err().unwrap().to_string();
        assert_eq!(e, "client error: expected Hello, got ClipOffer");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_lone_input_helper_is_closed_when_its_users_floe_connects_from_elsewhere() {
        let Some((script, v4, v6, watch)) = placed_a_on_both(None) else {
            return;
        };
        let mut stray = hello_as(v6, "a", 1920, 1200, true).0;
        wait_for("the helper", || watch.get().clients.len() == 1);
        let _ = stray.send(&Msg::Turn { mine: true });
        thread::sleep(Duration::from_millis(200));
        let mut user = hello(v4, "a", 1920, 1080);
        assert!(closed_soon(&mut stray), "the stray helper stays connected");
        // The stray is closed before the user's Floe takes its place.
        wait_for("the user's Floe in its place", || {
            let c = watch.get().clients;
            c.len() == 1 && c[0].h == 1080
        });
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(answered(&mut user), Msg::Enter { x: 0, y: 300 });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_channel_from_elsewhere_than_its_session_is_closed() {
        let t = Scratch::new("files-elsewhere");
        let Some((_script, v4, v6, watch)) = placed_a_on_both(Some(t.0.join("server"))) else {
            return;
        };
        let (_a, a_id) = hello_session(v4, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        let _stray = file_channel(v6, a_id, &t.0.join("stray"));
        thread::sleep(Duration::from_millis(300));
        assert!(
            !lock(&FILES_TAKEN).contains(&a_id),
            "a file channel from elsewhere was taken as a's"
        );
        let _own = file_channel(v4, a_id, &t.0.join("a"));
        wait_for("a's file channel", || lock(&FILES_TAKEN).contains(&a_id));
    }

    #[test]
    fn session_ids_are_not_counted_up() {
        let (_script, addr, watch) = placed_a();
        let (_a, a) = hello_session(addr, "a", 100, 100);
        let (_b, b) = hello_session(addr, "b", 100, 100);
        wait_for("two clients", || watch.get().clients.len() == 2);
        assert_ne!(a, b);
        // A count stays small; two of 64 random bits both under 2^32 once
        // in 2^64.
        let small = u64::from(u32::MAX);
        assert!(a > small || b > small, "{a} then {b}");
    }

    #[test]
    fn a_connection_gone_hands_the_turn_to_the_other_and_one_of_the_same_kind_closes_the_older() {
        let (script, addr, watch) = placed_a();
        let mut user = hello(addr, "a", 1920, 1080);
        let mut helper = hello_as(addr, "a", 1920, 1080, true).0;
        wait_for("the client", || watch.get().clients.len() == 1);
        thread::sleep(Duration::from_millis(200));
        turn(&mut helper, true);
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(answered(&mut helper), Msg::Enter { x: 0, y: 300 });
        quiet(&mut user, 100);

        // The helper goes with the turn: the user's Floe takes it over,
        // entered where the cursor is.
        drop(helper);
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Raw(10, 0)).unwrap();
        assert_eq!(answered(&mut user), Msg::Enter { x: 0, y: 300 });
        assert_eq!(watch.get().cursor, Cursor::Client("a".into()));

        // A helper again, with the turn.
        let mut second = hello_as(addr, "a", 1920, 1080, true).0;
        thread::sleep(Duration::from_millis(200));
        turn(&mut second, true);
        script.send(Input::Raw(1, 0)).unwrap();
        assert_eq!(answered(&mut user), Msg::Turn { mine: false });
        assert_eq!(answered(&mut second), Msg::Enter { x: 10, y: 300 });
        // And a third: it closes the second, and the user's Floe stays.
        // The new helper has not said it has the turn: the user's Floe does.
        let mut third = hello_as(addr, "a", 1920, 1080, true).0;
        assert!(
            (0..10).any(|_| second.recv().is_err()),
            "the older helper's connection is still open"
        );
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Raw(1, 0)).unwrap();
        assert_eq!(answered(&mut user), Msg::Enter { x: 11, y: 300 });
        quiet(&mut third, 100);
        // A user's Floe again closes the older one's, and takes the turn.
        let mut user2 = hello(addr, "a", 1920, 1080);
        assert!(
            (0..10).any(|_| user.recv().is_err()),
            "the older user's Floe's connection is still open"
        );
        thread::sleep(Duration::from_millis(200));
        script.send(Input::Raw(1, 0)).unwrap();
        assert_eq!(answered(&mut user2), Msg::Enter { x: 12, y: 300 });
        assert_eq!(watch.get().clients.len(), 1);

        // The user's Floe goes and the helper left has not the turn: it
        // cannot inject on the user's desktop, and the cursor comes home.
        drop(user2);
        wait_for("the cursor home", || watch.get().cursor == Cursor::Server);
        script.send(Input::Local(1919, 300)).unwrap();
        quiet(&mut third, 300);
        // Once it has the turn (the logon screen), the cursor goes there.
        turn(&mut third, true);
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(answered(&mut third), Msg::Enter { x: 0, y: 300 });
    }

    #[test]
    fn the_clipboard_goes_to_the_user_floes_connection_only() {
        use cliplink::tests::{Boxed, FakeClipboard, text};
        let fake = FakeClipboard::default();
        let f = fake.clone();
        let cfg = config(vec![Placement {
            name: Some("a".into()),
            ..Placement::unnamed(Side::Right)
        }]);
        let (addr, watch) = start(
            cfg,
            scripted(Arc::default(), mpsc::channel().1),
            move || Ok(Box::new(Boxed(f.clone())) as Box<dyn Clipboard + Send>),
        );
        let mut helper = hello_as(addr, "a", 100, 100, true).0;
        let mut user = hello(addr, "a", 100, 100);
        wait_for("the client", || watch.get().clients.len() == 1);
        thread::sleep(Duration::from_millis(200));
        fake.change(text("from the server"));
        assert_eq!(
            answered(&mut user),
            Msg::ClipOffer {
                seq: 0,
                formats: text("from the server")
            }
        );
        quiet(&mut helper, 300);
        // What another client copies goes to the user's Floe only.
        let mut b = hello(addr, "b", 100, 100);
        let formats = |m| match m {
            Msg::ClipOffer { formats, .. } => formats,
            other => panic!("expected ClipOffer, got {other:?}"),
        };
        b.send(&Msg::ClipOffer {
            seq: 4,
            formats: text("copied on b"),
        })
        .unwrap();
        assert_eq!(formats(answered(&mut user)), text("copied on b"));
        quiet(&mut helper, 300);
    }

    #[test]
    fn the_connection_with_the_turn_is_the_one_that_said_so_last() {
        let leg = |helper, claims, claimed| Leg {
            helper,
            claims,
            claimed,
            released: None,
        };
        let gone = |helper, claimed, released| Leg {
            helper,
            claims: false,
            claimed,
            released: Some(released),
        };
        // Neither said anything: the user's Floe, which has it until it
        // says otherwise.
        let user = leg(false, true, None);
        let helper = leg(true, false, None);
        assert_eq!(turn_holder(&[user, helper]), Some(0));
        assert_eq!(turn_holder(&[helper, user]), Some(1));
        // The helper says it has it.
        let helper = leg(true, true, Some(1));
        assert_eq!(turn_holder(&[user, helper]), Some(1));
        // Then the user's Floe, later.
        let user = leg(false, true, Some(2));
        assert_eq!(turn_holder(&[user, helper]), Some(0));
        // Neither has it: not the one that just let go, the other, at
        // once. The helper let go (4) after the user's Floe did (2): the
        // user's Floe.
        let (u, h) = (gone(false, Some(1), 2), gone(true, Some(3), 4));
        assert_eq!(turn_holder(&[u, h]), Some(0));
        // The user's Floe let go (5), the helper has not said it has it
        // yet: the helper.
        let (u, h) = (gone(false, Some(1), 5), gone(true, Some(3), 4));
        assert_eq!(turn_holder(&[u, h]), Some(1));
        let (u, h) = (gone(false, None, 3), leg(true, false, None));
        assert_eq!(turn_holder(&[u, h]), Some(1));
        // Neither ever had it: the user's Floe.
        let (u, h) = (leg(false, false, None), leg(true, false, None));
        assert_eq!(turn_holder(&[h, u]), Some(1));
        // One that says it has it wins over one that said so later and let
        // go.
        let (u, h) = (leg(false, true, Some(2)), leg(true, false, Some(3)));
        assert_eq!(turn_holder(&[u, h]), Some(0));
        // Alone: only while it has the turn.
        assert_eq!(turn_holder(&[leg(true, true, Some(1))]), Some(0));
        assert_eq!(turn_holder(&[leg(true, false, Some(1))]), None);
        assert_eq!(turn_holder(&[leg(true, false, None)]), None);
        assert_eq!(turn_holder(&[leg(false, true, None)]), Some(0));
        assert_eq!(turn_holder(&[leg(false, false, Some(1))]), None);
        assert_eq!(turn_holder(&[]), None);
    }

    #[test]
    fn a_name_not_in_the_layout_stays_connected_without_the_cursor() {
        let stopped = Arc::new(AtomicU32::new(0));
        let started = Arc::new(AtomicU32::new(0));
        let capture = {
            let (started, inner) = (started.clone(), fake_capture(stopped.clone()));
            Box::new(move |p| {
                started.fetch_add(1, Ordering::AcqRel);
                inner(p)
            }) as Factory
        };
        let cfg = config(vec![Placement {
            name: Some("laptop".into()),
            ..Placement::unnamed(Side::Right)
        }]);
        let (addr, watch) = start(cfg, capture, no_clipboard);
        let mut stranger = hello(addr, "desk", 100, 100);
        // Answered pings for two seconds, never entered.
        for _ in 0..2 {
            match stranger.recv().unwrap() {
                Msg::Ping { t_us } => stranger.send(&Msg::Pong { t_us }).unwrap(),
                other => panic!("unexpected {other:?}"),
            }
        }
        let s = watch.get();
        assert_eq!(s.clients.len(), 1);
        assert!(!s.clients[0].placed);
        assert_eq!(started.load(Ordering::Acquire), 0);
    }

    #[test]
    fn cursor_goes_from_the_server_to_a_to_b_and_back() {
        let (script, inputs) = mpsc::channel();
        let stopped = Arc::new(AtomicU32::new(0));
        // server | a (1920x1080) | b (1280x720, 1:1, top ends lined up)
        let cfg = config(vec![
            Placement {
                name: Some("a".into()),
                ..Placement::unnamed(Side::Right)
            },
            Placement {
                name: Some("b".into()),
                of: Some("a".into()),
                align: Align::Top,
                ..Placement::unnamed(Side::Right)
            },
        ]);
        let (addr, watch) = start(cfg, scripted(stopped.clone(), inputs), no_clipboard);
        let mut a = hello(addr, "a", 1920, 1080);
        let mut b = hello(addr, "b", 1280, 720);
        // Welcome comes before the session listens for the punch, and a punch
        // that comes first is dropped; the hub lists a client only once it does.
        wait_for("two clients", || watch.get().clients.len() == 2);
        let mut a_motion = (punch(&a, addr), None);
        let mut b_motion = (punch(&b, addr), None);
        // The punch thread wakes up for each datagram; give it time to read them.
        thread::sleep(Duration::from_millis(200));
        // The next position that is not the last one sent again.
        let pos = |(rx, last): &mut (MotionReceiver, Option<(i32, i32)>)| {
            loop {
                let (m, _) = rx.recv().expect("no motion");
                let at = Some((m.x, m.y));
                if last.replace((m.x, m.y)) != at {
                    return (m.x, m.y);
                }
            }
        };
        script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(next(&mut a), Msg::Enter { x: 0, y: 300 });
        wait_for("the cursor on a", || {
            watch.get().cursor == Cursor::Client("a".into())
        });
        script.send(Input::Raw(100, 5)).unwrap();
        assert_eq!(pos(&mut a_motion), (100, 305));

        // Hold A on a, then cross to b: a gets the release and Leave, b Enter.
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        script.send(Input::Raw(2000, 0)).unwrap();
        assert_eq!(
            next(&mut a),
            Msg::Key {
                code: 30,
                down: true
            }
        );
        assert_eq!(
            next(&mut a),
            Msg::Key {
                code: 30,
                down: false
            }
        );
        assert_eq!(next(&mut a), Msg::Leave);
        assert_eq!(next(&mut b), Msg::Enter { x: 0, y: 305 });
        wait_for("the cursor on b", || {
            watch.get().cursor == Cursor::Client("b".into())
        });
        // Keys now go to b only, and the held A's release goes nowhere.
        script.send(Input::Key(0x41, 0x1E, false)).unwrap();
        script.send(Input::Key(0x42, 0x30, true)).unwrap();
        assert_eq!(
            next(&mut b),
            Msg::Key {
                code: 48,
                down: true
            }
        );
        script.send(Input::Raw(10, 10)).unwrap();
        assert_eq!(pos(&mut b_motion), (10, 315));

        // Back over b's left border to a, then over a's left border home.
        script.send(Input::Raw(-11, 0)).unwrap();
        assert_eq!(
            next(&mut b),
            Msg::Key {
                code: 48,
                down: false
            }
        );
        assert_eq!(next(&mut b), Msg::Leave);
        assert_eq!(next(&mut a), Msg::Enter { x: 1919, y: 315 });
        script.send(Input::Raw(-1919, 0)).unwrap();
        script.send(Input::Raw(-1, 0)).unwrap();
        assert_eq!(next(&mut a), Msg::Leave);
        wait_for("the cursor home", || watch.get().cursor == Cursor::Server);
        assert_eq!(pos(&mut a_motion), (0, 315));
        assert_eq!(stopped.load(Ordering::Acquire), 0);
        drop((a, b));
        wait_for("the capture to stop", || {
            stopped.load(Ordering::Acquire) == 1
        });
    }

    /// Forwards one connection to `to`, at most `rate` bytes per second each
    /// way, as a slow link does.
    fn slow_link(to: SocketAddr, rate: usize) -> (SocketAddr, Arc<AtomicU64>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let passed = Arc::new(AtomicU64::new(0));
        let to_server = passed.clone();
        thread::spawn(move || {
            let (a, _) = l.accept().unwrap();
            let b = TcpStream::connect(to).unwrap();
            let pump = |mut from: TcpStream, mut into: TcpStream, passed: Arc<AtomicU64>| {
                thread::spawn(move || {
                    use std::io::{Read, Write};
                    let mut buf = vec![0u8; rate / 20];
                    loop {
                        let n = match from.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        if into.write_all(&buf[..n]).is_err() {
                            break;
                        }
                        passed.fetch_add(n as u64, Ordering::Relaxed);
                        thread::sleep(Duration::from_millis(50));
                    }
                    let _ = into.shutdown(std::net::Shutdown::Both);
                    let _ = from.shutdown(std::net::Shutdown::Both);
                })
            };
            pump(a.try_clone().unwrap(), b.try_clone().unwrap(), to_server);
            pump(b, a, Arc::default());
        });
        (at, passed)
    }

    /// What a test client got, with when, until its connection ended.
    type Got = mpsc::Receiver<(Instant, Result<Msg, String>)>;

    /// Answers every ping of `client` from a thread of its own and puts
    /// clipboard parts together, as the real client does, and passes on
    /// everything else with the time it came.
    fn answering(client: Conn) -> (Got, Arc<Mutex<ConnWriter>>) {
        let (mut reader, writer) = client.split();
        answering_with(move || reader.recv(), writer)
    }

    /// [`answering`] for a client that takes the messages in datagrams too,
    /// known to the server as one.
    fn answering_both(client: Conn, server: SocketAddr) -> (Got, Arc<Mutex<ConnWriter>>) {
        punch_with(&client, server, KEEPALIVE_FRACTIONS | KEEPALIVE_STROKES);
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut reader, writer) = client.split_with_input(socket, server).unwrap();
        reader.set_read_timeout(None, Duration::ZERO);
        let acks = reader.acks();
        for _ in 0..3 {
            acks.send().unwrap();
            thread::sleep(Duration::from_millis(50));
        }
        answering_with(move || reader.recv(), writer)
    }

    fn answering_with(
        recv: impl FnMut() -> Result<Msg, ProtoError> + Send + 'static,
        writer: ConnWriter,
    ) -> (Got, Arc<Mutex<ConnWriter>>) {
        answering_front(recv, writer, false, Arc::default())
    }

    /// [`answering`] for a user's Floe with only its user's windows in front,
    /// which says so (`own`).
    fn answering_own(client: Conn) -> (Got, Arc<Mutex<ConnWriter>>) {
        let (mut reader, writer) = client.split();
        answering_front(move || reader.recv(), writer, true, Arc::default())
    }

    fn answering_front(
        mut recv: impl FnMut() -> Result<Msg, ProtoError> + Send + 'static,
        writer: ConnWriter,
        own: bool,
        gate: Arc<Mutex<()>>,
    ) -> (Got, Arc<Mutex<ConnWriter>>) {
        let writer = Arc::new(Mutex::new(writer));
        let (tx, rx) = mpsc::channel();
        let w = writer.clone();
        thread::spawn(move || {
            let mut joiner = proto::ClipJoiner::new();
            loop {
                let r = recv();
                let _gate = lock(&gate);
                let now = Instant::now();
                let m = match r {
                    Ok(Msg::Ping { t_us }) => {
                        let _ = lock(&w).send(&Msg::Pong { t_us });
                        continue;
                    }
                    Ok(Msg::Helper(HelperNote::AskFront(n))) if own => {
                        let _ = lock(&w).send(&front_told(n, u32::MAX));
                        continue;
                    }
                    Ok(Msg::ClipPart {
                        seq,
                        offset,
                        total,
                        data,
                    }) => {
                        let len = data.len() as u32;
                        let _ = lock(&w).send(&Msg::ClipAck { len });
                        match joiner.part(seq, offset, total, &data).unwrap() {
                            Some(m) => m,
                            None => continue,
                        }
                    }
                    Ok(m) => m,
                    Err(e) => {
                        let _ = tx.send((now, Err(e.to_string())));
                        return;
                    }
                };
                if tx.send((now, Ok(m))).is_err() {
                    return;
                }
            }
        });
        (rx, writer)
    }

    /// The first message `f` picks within `secs` seconds, with when it came.
    fn wait_got<T>(got: &Got, secs: u64, mut f: impl FnMut(Msg) -> Option<T>) -> (Instant, T) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match got.recv_timeout(left) {
                Ok((at, Ok(m))) => {
                    if let Some(t) = f(m) {
                        return (at, t);
                    }
                }
                Ok((_, Err(e))) => panic!("the connection ended: {e}"),
                Err(_) => panic!("nothing picked in {secs} s"),
            }
        }
    }

    fn big(fill: u8) -> Formats {
        vec![(clip::MIME_TEXT.to_owned(), vec![fill; 15 << 20])]
    }

    /// Holds the hub up for as long as it is asked whether it drops.
    struct Holds(Mutex<mpsc::Receiver<()>>, Arc<AtomicBool>);
    impl SinkFiles for Holds {
        fn files(&self, _: u64, _: Vec<std::path::PathBuf>) {}
        fn coming(&self, _: clip::files::Finished) {}
        fn cancel(&self, _: u64) {}
    }
    impl sink::ServerSink for Holds {
        fn start(&self, _: u64, _: Vec<String>, _: u32) {}
        fn up(&self, _: u8) {}
        fn drops(&self) -> bool {
            self.1.store(true, Ordering::Release);
            let _ = lock(&self.0).recv_timeout(Duration::from_secs(2));
            self.1.store(false, Ordering::Release);
            false
        }
    }

    #[test]
    fn keys_and_buttons_do_not_wait_for_the_hub() {
        for both in [true, false] {
            let (script, addr, _server) = placed_a();
            let client = hello(addr, "a", 1920, 1080);
            let (got, _say) = if both {
                answering_both(client, addr)
            } else {
                answering(client)
            };
            let (go_on, held) = mpsc::channel();
            let holds = Arc::new(AtomicBool::new(false));
            let sink = Arc::new(Holds(Mutex::new(held), holds.clone()));
            script.send(Input::Local(1919, 300)).unwrap();
            assert_eq!(next_got(&got), Msg::Enter { x: 0, y: 300 });
            script.send(Input::Sink(sink)).unwrap();
            // Again when the session's thread was at the datagrams just then:
            // the capture does not wait for it, and gives the key to the hub.
            for times in 1.. {
                let before = HELD.load(Ordering::Relaxed);
                script.send(Input::Hub(Event::SinkDrops)).unwrap();
                wait_for("the hub held up", || holds.load(Ordering::Acquire));
                for down in [true, false] {
                    script.send(Input::Key(0x41, 0x1E, down)).unwrap();
                }
                for down in [true, false] {
                    script.send(Input::Button(BUTTON_LEFT, down)).unwrap();
                }
                for want in [(30, true), (30, false), (0, true), (0, false)] {
                    let came = match next_got(&got) {
                        Msg::Key { code, down } => (code, down),
                        Msg::Button { down, .. } | Msg::ButtonAt { down, .. } => (0, down),
                        m => panic!("{m:?}"),
                    };
                    assert_eq!(came, want);
                }
                if holds.load(Ordering::Acquire) {
                    break;
                }
                let held = HELD.load(Ordering::Relaxed) != before;
                assert!(held && times < 5, "they waited for the hub");
            }
            go_on.send(()).unwrap();
            wait_for("the hub", || !holds.load(Ordering::Acquire));
            // What went by it is known there: the other side hears of it.
            script.send(Input::Key(0x41, 0x1E, true)).unwrap();
            assert_eq!(next_got(&got), key(30, true));
        }
    }

    /// The first key after the cursor entered may be sent by the capture, and
    /// the `Enter` before it by the hub: each client gets its own, in order.
    #[test]
    fn keys_right_after_a_crossing_come_after_it_and_on_that_client_only() {
        const TIMES: usize = 300;
        for both in [true, false] {
            let (script, inputs) = mpsc::channel();
            let at = |name: &str, side| Placement {
                name: Some(name.into()),
                ..Placement::unnamed(side)
            };
            let cfg = config(vec![at("a", Side::Right), at("b", Side::Left)]);
            let (addr, watch) = start(cfg, scripted(Arc::default(), inputs), no_clipboard);
            let client = |name| {
                let c = hello(addr, name, 1920, 1080);
                if both {
                    answering_both(c, addr)
                } else {
                    answering(c)
                }
            };
            let ((a, _a_say), (b, _b_say)) = (client("a"), client("b"));
            wait_for("two clients", || watch.get().clients.len() == 2);
            for _ in 0..TIMES {
                // Twice on "a", so that it is where the hub still has the
                // input as the second `Enter` is on its way.
                for (x, vk, scan, back) in [
                    (1919, 0x41, 30, -5000),
                    (1919, 0x41, 30, -5000),
                    (0, 0x42, 48, 5000),
                ] {
                    script.send(Input::Local(500, 300)).unwrap();
                    script.send(Input::Local(x, 300)).unwrap();
                    script.send(Input::Key(vk, scan, true)).unwrap();
                    script.send(Input::Key(vk, scan, false)).unwrap();
                    // Held as the cursor leaves: let go of before.
                    script.send(Input::Key(vk, scan, true)).unwrap();
                    script.send(Input::Raw(back, 0)).unwrap();
                    script.send(Input::Key(vk, scan, false)).unwrap();
                }
            }
            for (got, x, code, times) in [(&a, 0, 30, 2 * TIMES), (&b, 1919, 48, TIMES)] {
                for i in 0..times {
                    let enter = next_got(got);
                    assert_eq!(enter, Msg::Enter { x, y: 300 }, "{code}, {i}, {both}");
                    for down in [true, false, true, false] {
                        assert_eq!(next_got(got), key(code, down), "{i}, {both}");
                    }
                    assert_eq!(next_got(got), Msg::Leave, "{code}, {i}, {both}");
                }
                assert_eq!(input_of(got, 100), []);
            }
        }
    }

    /// Where a session's messages go, what comes of that, and the client.
    fn an_outlet() -> (Outlet, mpsc::Receiver<Event>, Conn) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            Conn::client(TcpStream::connect(addr).unwrap(), SECRET, None).unwrap()
        });
        let id = Identity::generate().unwrap();
        let conn = Conn::server(listener.accept().unwrap().0, SECRET, &id).unwrap();
        let client = client.join().unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (inputs, _) = conn.input_sender(udp, addr.ip());
        let (tx, rx) = mpsc::channel();
        let outlet = Outlet {
            inputs: Arc::new(Mutex::new(inputs)),
            tx,
            marks: Arc::default(),
        };
        (outlet, rx, client)
    }

    /// A key queued after the session's thread found nothing to write, and
    /// before it took a part of the clipboard, as the capture's thread does
    /// when it runs just then.
    #[test]
    fn a_part_of_the_clipboard_goes_after_the_keys_that_got_their_numbers_before_it() {
        let (outlet, rx, _client) = an_outlet();
        let mut out = ClipSender::new();
        let text = vec![b'z'; 3 * proto::CLIP_PART_MAX];
        out.offer(1, vec![(clip::MIME_TEXT.to_owned(), text)])
            .unwrap();
        let mut next = || match queued_or_part(&rx, &outlet.inputs, &mut out) {
            Ok(Event::Write(m)) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            _ => panic!("neither a message nor nothing"),
        };
        outlet.send(key(30, true));
        assert_eq!(next(), Some(key(30, true)));
        assert!(matches!(next(), Some(Msg::ClipPart { .. })));
        outlet.send(key(30, false));
        outlet.send(key(31, true));
        assert_eq!(next(), Some(key(30, false)));
        assert_eq!(next(), Some(key(31, true)));
        assert!(matches!(next(), Some(Msg::ClipPart { .. })));
    }

    /// The parts of a clipboard get their numbers on the session's thread,
    /// the keys on the capture's: both channels have them in one order.
    #[test]
    fn keys_beside_clipboards_come_once_and_in_order_over_both_channels() {
        use cliplink::tests::{Boxed, FakeClipboard};
        const KEYS: usize = 6000;
        let fake = FakeClipboard::default();
        let f = fake.clone();
        let (script, inputs) = mpsc::channel();
        let (addr, _server) = start(single(), scripted(Arc::default(), inputs), move || {
            Ok(Box::new(Boxed(f.clone())) as Box<dyn Clipboard + Send>)
        });
        let (got, _say) = answering_both(hello(addr, "", 1920, 1080), addr);
        script.send(Input::Local(1919, 76)).unwrap();
        wait_got(&got, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        wait_for("the clipboard link", || lock(&fake.watcher).is_some());
        let text = |n: usize| {
            let bytes = (0..700_000).map(|i| b'a' + ((i / 1000 + n) % 26) as u8);
            vec![(clip::MIME_TEXT.to_owned(), bytes.collect())]
        };
        let typing = thread::spawn(move || {
            for i in 0..KEYS {
                script
                    .send(Input::Key(0x41, 0x1E, i.is_multiple_of(2)))
                    .unwrap();
                thread::sleep(Duration::from_micros(100));
            }
            script
        });
        let copying = thread::spawn(move || {
            let mut n = 0;
            while !typing.is_finished() {
                fake.change(text(n));
                n += 1;
                thread::sleep(Duration::from_millis(10));
            }
            fake.change(text(n));
            (typing.join().unwrap(), text(n))
        });
        let (mut keys, mut last) = (0, None);
        while keys < KEYS {
            match wait_got(&got, 10, Some).1 {
                Msg::Key { code: 30, down } => {
                    assert_eq!(down, keys.is_multiple_of(2), "key {keys}");
                    keys += 1;
                }
                Msg::ClipOffer { formats, .. } => last = Some(formats),
                Msg::DragExits { .. } => {}
                m => panic!("{m:?}"),
            }
        }
        let (_script, newest) = copying.join().unwrap();
        while last.as_ref() != Some(&newest) {
            last = wait_got(&got, 10, |m| match m {
                Msg::ClipOffer { formats, .. } => Some(Some(formats)),
                Msg::Key { .. } => panic!("a key twice"),
                _ => None,
            })
            .1;
        }
    }

    #[test]
    fn a_large_clipboard_holds_up_neither_keys_nor_pings() {
        use cliplink::tests::{Boxed, FakeClipboard};
        let fake = FakeClipboard::default();
        let f = fake.clone();
        let (script, inputs) = mpsc::channel();
        let (addr, watch) = start(single(), scripted(Arc::default(), inputs), move || {
            Ok(Box::new(Boxed(f.clone())) as Box<dyn Clipboard + Send>)
        });
        // 15 MiB take about 4 s on this link.
        let (via, _) = slow_link(addr, 4 << 20);
        let (got, _writer) = answering(hello(via, "", 1920, 1080));
        script.send(Input::Local(1919, 76)).unwrap();
        wait_got(&got, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        wait_for("the clipboard link", || lock(&fake.watcher).is_some());

        fake.change(big(b'z'));
        thread::sleep(Duration::from_millis(500));
        let pressed = Instant::now();
        script.send(Input::Key(0x41, 0x1E, true)).unwrap();
        let (mut key_took, mut formats) = (None, None);
        while key_took.is_none() || formats.is_none() {
            let (at, m) = wait_got(&got, 20, |m| {
                matches!(m, Msg::Key { .. } | Msg::ClipOffer { .. }).then_some(m)
            });
            match m {
                Msg::Key { .. } => key_took = Some(at - pressed),
                Msg::ClipOffer { formats: f, .. } => formats = Some(f),
                _ => unreachable!(),
            }
        }
        let (key_took, formats) = (key_took.unwrap(), formats.unwrap());
        eprintln!(
            "key after {key_took:?}, clipboard after {:?}",
            pressed.elapsed()
        );
        assert!(
            key_took < Duration::from_millis(500),
            "key held up {key_took:?}"
        );
        assert_eq!(formats, big(b'z'));
        assert_eq!(watch.get().clients.len(), 1);
    }

    #[test]
    fn an_offer_goes_once_encoded_unless_a_newer_one_came_or_it_was_dropped() {
        let slot = Arc::new(ClipSlot::default());
        let (tx, woken) = mpsc::channel();
        let to = vec![(slot.clone(), tx)];
        let formats = |s: &str| vec![(clip::MIME_TEXT.to_owned(), s.as_bytes().to_vec())];
        let sent = |slot: &ClipSlot| slot.take().and_then(|mut s| s.next());
        slot.expect(1);
        assert!(slot.take().is_none(), "not encoded yet");
        assert!(slot.expects(1));
        // A newer one waits: the older, encoded late, is not sent.
        slot.expect(2);
        encode_clip(&to, 1, Arc::new(formats("one")), None);
        assert!(woken.try_recv().is_err());
        assert!(slot.take().is_none());
        encode_clip(&to, 2, Arc::new(formats("two")), None);
        assert!(matches!(woken.try_recv(), Ok(Event::Clip)));
        assert_eq!(
            sent(&slot),
            Some(Msg::ClipOffer {
                seq: 2,
                formats: formats("two")
            })
        );
        // Emptied while it is encoded.
        slot.expect(3);
        assert!(slot.take_if(3));
        encode_clip(&to, 3, Arc::new(formats("three")), None);
        assert!(woken.try_recv().is_err());
        assert!(slot.take().is_none());
        // Too large to encode: nothing is left waiting.
        slot.expect(4);
        encode_clip(
            &to,
            4,
            Arc::new(vec![(String::new(), vec![0; proto::MAX_FRAME_LEN + 1])]),
            None,
        );
        assert!(!slot.expects(4));
        assert!(woken.try_recv().is_err());
    }

    #[test]
    fn offers_waiting_for_the_clipboard_give_way_to_newer_ones() {
        use cliplink::tests::{Boxed, FakeClipboard, text};
        let clip = Box::new(Boxed(FakeClipboard::default()));
        let link = Arc::downgrade(&Arc::new(cliplink::ClipLink::start(clip).unwrap()));
        let (tx, _rx) = mpsc::channel();
        let (a, b) = (Arc::new(ClipSlot::default()), Arc::new(ClipSlot::default()));
        let offer = |seq, slot: &Arc<ClipSlot>, formats, here: bool| {
            slot.expect(seq);
            ClipJob::Offer {
                seq,
                to: vec![(slot.clone(), tx.clone())],
                formats: Arc::new(formats),
                age: None,
                here: here.then(|| Here {
                    link: link.clone(),
                    seq,
                    turn: 0,
                }),
            }
        };
        let waiting = |w: &ClipWaiting| -> Vec<(u32, bool)> {
            w.jobs
                .iter()
                .map(|j| match j {
                    ClipJob::Offer { seq, here, .. } => (*seq, here.is_some()),
                    ClipJob::Joined { seq, .. } | ClipJob::Clear(_, seq) => (*seq, false),
                })
                .collect()
        };
        let mut w = ClipWaiting::default();
        w.push(offer(1, &b, text("one"), true));
        w.push(ClipJob::Clear(link.clone(), 1));
        // To another client: the first is not put here, but b waits for it.
        w.push(offer(2, &a, text("two"), true));
        assert_eq!(waiting(&w), [(1, false), (2, true)]);
        // Nobody is left to want the first two.
        w.push(offer(3, &a, text("three"), true));
        w.push(offer(4, &b, text("four"), false));
        assert_eq!(waiting(&w), [(3, true), (4, false)]);
        // A file list alone is put nowhere: what is before it still is.
        let list = vec![(clip::files::MIME_FILES.to_owned(), b"file:///x".to_vec())];
        w.push(offer(5, &a, list, true));
        assert_eq!(waiting(&w), [(3, true), (4, false), (5, true)]);
        // Copied here since: only what the clients wait for is left.
        w.changed_here();
        assert_eq!(waiting(&w), [(4, false), (5, false)]);
    }

    #[test]
    fn files_copied_again_right_after_a_client_connected_are_sent() {
        use cliplink::tests::Gated;
        let t = Scratch::new("copied-again");
        let gated = Gated::default();
        let g = gated.clone();
        let (_script, inputs) = mpsc::channel();
        let (addr, watch) = start_in(
            Some(t.0.join("server")),
            config(vec![
                Placement {
                    name: Some("a".into()),
                    ..Placement::unnamed(Side::Right)
                },
                Placement {
                    name: Some("b".into()),
                    ..Placement::unnamed(Side::Left)
                },
            ]),
            scripted(Arc::default(), inputs),
            move || Ok(Box::new(g.clone()) as Box<dyn Clipboard + Send>),
        );
        let path = t.0.join("one.txt");
        std::fs::write(&path, b"one").unwrap();
        let copy = || {
            gated.change(vec![(
                clip::files::MIME_FILES.to_owned(),
                clip::files::uri_list(std::slice::from_ref(&path)),
            )])
        };
        let (a, a_id) = hello_session(addr, "a", 100, 100);
        let _a = answering(a);
        let (_a_files, a_copies) = file_channel(addr, a_id, &t.0.join("a"));
        wait_for("a's channel", || lock(&FILES_TAKEN).contains(&a_id));
        assert_eq!(copy(), clip::Delivery::Sent);
        a_copies.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(copy(), clip::Delivery::Echo);

        let _b = answering(hello(addr, "b", 100, 100));
        while watch.get().clients.len() < 2 {
            thread::yield_now();
        }
        assert_eq!(copy(), clip::Delivery::Sent);
        let (_, got) = a_copies.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(got, [("one.txt".to_owned(), b"one".to_vec())]);
    }

    #[test]
    fn a_clients_text_copied_here_again_later_goes_to_the_clients() {
        use cliplink::tests::{Gated, text};
        let gated = Gated::default();
        let g = gated.clone();
        let (_script, inputs) = mpsc::channel();
        let (addr, watch) = start(
            config(vec![
                Placement {
                    name: Some("a".into()),
                    ..Placement::unnamed(Side::Right)
                },
                Placement {
                    name: Some("b".into()),
                    ..Placement::unnamed(Side::Left)
                },
            ]),
            scripted(Arc::default(), inputs),
            move || Ok(Box::new(g.clone()) as Box<dyn Clipboard + Send>),
        );
        let (_a, a_say) = answering(hello(addr, "a", 100, 100));
        let (b, _b_say) = answering(hello(addr, "b", 100, 100));
        wait_for("both clients", || watch.get().clients.len() == 2);
        let x_on_b = |within: Duration| {
            let until = Instant::now() + within;
            while let Ok((_, m)) = b.recv_timeout(until.saturating_duration_since(Instant::now())) {
                if matches!(m, Ok(Msg::ClipOffer { formats, .. }) if formats == text("x")) {
                    return true;
                }
            }
            false
        };
        lock(&a_say)
            .send(&Msg::ClipOffer {
                seq: 1,
                formats: text("x"),
            })
            .unwrap();
        assert!(x_on_b(Duration::from_secs(5)));
        let fp = clip::fingerprint(&text("x"));
        wait_for("x here", || gated.0.sharing().rejoined(fp));
        // A clipboard manager puts it back.
        assert_eq!(gated.change(text("x")), clip::Delivery::Echo);
        // b holds a password since, which it did not tell of. The user copies
        // x here, to paste it there.
        thread::sleep(Duration::from_millis(2200));
        assert_eq!(gated.change(text("x")), clip::Delivery::Sent);
        assert!(x_on_b(Duration::from_secs(5)));
    }

    #[test]
    fn what_a_client_copied_goes_to_another_that_comes_back() {
        use cliplink::tests::{Gated, text};
        let picture = vec![(clip::MIME_PNG.to_owned(), vec![9; 3 << 20])];
        for clipboard in [true, false] {
            for what in [text("x"), picture.clone()] {
                let case = format!("{}, clipboard: {clipboard}", what[0].0);
                let t = Scratch::new("back-text");
                let gated = Gated::default();
                let (_script, inputs) = mpsc::channel();
                let of = |name: &str, side| Placement {
                    name: Some(name.into()),
                    ..Placement::unnamed(side)
                };
                let (addr, watch) = start_in(
                    Some(t.0.join("server")),
                    config(vec![of("a", Side::Right), of("b", Side::Left)]),
                    scripted(Arc::default(), inputs),
                    move || {
                        if !clipboard {
                            return no_clipboard();
                        }
                        Ok(Box::new(gated.clone()) as Box<dyn Clipboard + Send>)
                    },
                );
                let (a, a_id) = hello_session(addr, "a", 100, 100);
                let (a, a_say) = answering(a);
                let (a_files, _copies) = file_channel(addr, a_id, &t.0.join("a"));
                let b = hello(addr, "b", 100, 100);
                wait_for("both", || watch.get().clients.len() == 2);
                wait_for("a's channel", || lock(&FILES_TAKEN).contains(&a_id));
                let mut out = ClipSender::new();
                let (seq, formats) = a_files.route(what.clone()).unwrap();
                out.offer(seq, formats).unwrap();
                while let Some(m) = out.next() {
                    if let Msg::ClipPart { data, .. } = &m {
                        out.acked(data.len() as u32);
                    }
                    lock(&a_say).send(&m).unwrap();
                }
                thread::sleep(Duration::from_millis(500));
                drop(b);
                wait_for("b to go", || watch.get().clients.len() == 1);
                // What b is offered as it is back.
                let offered = || {
                    let (b, say) = answering(hello(addr, "b", 100, 100));
                    let until = Instant::now() + Duration::from_secs(2);
                    let left = || until.saturating_duration_since(Instant::now());
                    let mut got = None;
                    while let Ok((_, m)) = b.recv_timeout(left()) {
                        if let Ok(mut m) = m
                            && age_said(&mut m).is_some()
                            && let Msg::ClipOffer { formats, .. } = m
                        {
                            got = Some(formats);
                            break;
                        }
                    }
                    let _ = lock(&say).shutdown();
                    got
                };
                assert!(offered() == Some(what), "{case}");
                wait_for("b to go", || watch.get().clients.len() == 1);
                assert!(
                    !a.try_iter()
                        .any(|(_, m)| matches!(m, Ok(Msg::ClipOffer { .. }))),
                    "{case}: a's own came back"
                );
                if clipboard {
                    // Its clipboard says what is newer there.
                    continue;
                }
                // Files are newer, and what is offered after them again; not
                // what was emptied there.
                let path = t.0.join("f.txt");
                std::fs::write(&path, b"f").unwrap();
                a_files.send(vec![path]).unwrap();
                thread::sleep(Duration::from_millis(500));
                assert_eq!(offered(), None, "{case}");
                wait_for("b to go", || watch.get().clients.len() == 1);
                let (seq, formats) = a_files.route(text("y")).unwrap();
                lock(&a_say).send(&Msg::ClipOffer { seq, formats }).unwrap();
                thread::sleep(Duration::from_millis(300));
                assert_eq!(offered(), Some(text("y")), "{case}");
                wait_for("b to go", || watch.get().clients.len() == 1);
                lock(&a_say).send(&Msg::ClipClear { seq }).unwrap();
                thread::sleep(Duration::from_millis(300));
                assert_eq!(offered(), None, "{case}");
            }
        }
    }

    #[test]
    fn files_cut_off_with_a_client_go_again_once_it_is_back() {
        use cliplink::tests::Gated;
        for newer in [false, true] {
            let t = Scratch::new("cut-off");
            let gated = Gated::default();
            let g = gated.clone();
            let (_script, inputs) = mpsc::channel();
            let (addr, watch) = start_in(
                Some(t.0.join("server")),
                single(),
                scripted(Arc::default(), inputs),
                move || Ok(Box::new(g.clone()) as Box<dyn Clipboard + Send>),
            );
            let path = t.0.join("big.bin");
            std::fs::write(&path, vec![7u8; 64 << 20]).unwrap();
            // It says nothing from here on, nor reads its files.
            let (a, a_id) = hello_session(addr, "a", 100, 100);
            let s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut silent = Conn::client_for(s, SECRET, None, proto::Channel::Files).unwrap();
            silent
                .send(&Msg::Welcome {
                    version: PROTOCOL_VERSION,
                    session_id: a_id,
                    app: String::new(),
                })
                .unwrap();
            wait_for("a's channel", || lock(&FILES_TAKEN).contains(&a_id));
            let copied = gated.change(vec![(
                clip::files::MIME_FILES.to_owned(),
                clip::files::uri_list(std::slice::from_ref(&path)),
            )]);
            assert_eq!(copied, clip::Delivery::Sent);
            wait_for("a to be given up on", || watch.get().clients.is_empty());
            if newer {
                gated.change(cliplink::tests::text("newer"));
            }

            let (again, id) = hello_session(addr, "a", 100, 100);
            let _again = answering(again);
            let (_files, copies) = file_channel(addr, id, &t.0.join("a"));
            let came = copies.recv_timeout(Duration::from_secs(if newer { 3 } else { 20 }));
            if newer {
                assert!(came.is_err(), "over something newer");
                continue;
            }
            let (_, got) = came.expect("the files did not go again");
            assert_eq!(got[0].0, "big.bin");
            assert!(got[0].1 == vec![7u8; 64 << 20]);
            drop((a, silent));
        }
    }

    #[test]
    fn files_copied_right_after_large_texts_stay_on_the_clipboard() {
        let two = two_clients("after-large", true, false);
        let path = two.src.join("one.txt");
        std::fs::write(&path, b"one").unwrap();
        let seq = Arc::new(AtomicU32::new(0));
        let (files, _copies) =
            file_channel_numbered(two.addr, two.a_id, &two.src.join("a"), seq.clone());
        wait_for("a's channel", || lock(&FILES_TAKEN).contains(&two.a_id));
        for fill in *b"abcd" {
            two.say_a(Msg::ClipOffer {
                seq: seq.fetch_add(1, Ordering::Relaxed),
                formats: big(fill),
            });
        }
        files.send(vec![path]).unwrap();
        let is_files = |f: &Formats| f[0].0 == clip::files::MIME_FILES;
        wait_for("the files", || lock(&two.fake.sets).iter().any(is_files));
        // The texts before them take a while to get ready.
        thread::sleep(Duration::from_millis(1000));
        assert!(
            lock(&two.fake.sets).last().is_some_and(is_files),
            "an older text went over the files"
        );
    }

    #[test]
    fn what_is_copied_after_a_large_offer_stays_on_the_clipboard() {
        let two = two_clients("after-offer", true, true);
        let path = two.src.join("one.txt");
        std::fs::write(&path, b"one").unwrap();
        let list = || {
            vec![(
                clip::files::MIME_FILES.to_owned(),
                clip::files::uri_list(std::slice::from_ref(&path)),
            )]
        };
        for (seq, what) in [(1, "b's files"), (2, "files here"), (3, "a text here")] {
            let older = big(b'a' + seq as u8);
            two.script
                .send(Input::Hub(Event::ClipFrom(two.a_id, seq, older.clone())))
                .unwrap();
            // Taken by the hub, and far from ready.
            thread::sleep(Duration::from_millis(30));
            match what {
                "b's files" => {
                    two.b_files.0.send(vec![path.clone()]).unwrap();
                }
                "files here" => two.fake.change(list()),
                _ => two.fake.change(cliplink::tests::text("newer")),
            }
            thread::sleep(Duration::from_millis(1500));
            assert!(!lock(&two.fake.sets).contains(&older), "{what}");
        }
    }

    #[test]
    fn files_go_on_the_new_clipboard_though_an_offer_was_getting_ready_for_the_old() {
        use cliplink::tests::{Boxed, FakeClipboard};
        let t = Scratch::new("desktop-back");
        let starts = AtomicU32::new(0);
        let running = fake_capture(Arc::default());
        let (tx, rx) = mpsc::channel();
        let fakes: Arc<Mutex<Vec<FakeClipboard>>> = Arc::default();
        let made = fakes.clone();
        let (addr, _server) = start_in(
            Some(t.0.join("server")),
            single(),
            Box::new(move |p| {
                if starts.fetch_add(1, Ordering::AcqRel) > 0 {
                    return running(p);
                }
                tx.send(p.events.clone()).unwrap();
                Err(ServerError::CaptureHeld("wait".into()))
            }),
            move || {
                let f = FakeClipboard::default();
                lock(&made).push(f.clone());
                Ok(Box::new(Boxed(f)) as Box<dyn Clipboard + Send>)
            },
        );
        let (client, id) = hello_session(addr, "", 100, 100);
        let _client = answering(client);
        let hub = rx.recv().unwrap();
        let changes = Arc::new(AtomicU32::new(5));
        let (files, _copies) = file_channel_numbered(addr, id, &t.0.join("c"), changes);
        wait_for("the channel", || lock(&FILES_TAKEN).contains(&id));
        wait_for("the clipboard", || lock(&fakes).len() == 1);
        hub.send(Event::ClipFrom(id, 1, big(b'a'))).unwrap();
        hub.send(Event::CaptureAnswered).unwrap();
        wait_for("the new clipboard", || lock(&fakes).len() == 2);
        // The offer is done with.
        thread::sleep(Duration::from_millis(1500));
        let path = t.0.join("f.txt");
        std::fs::write(&path, b"f").unwrap();
        files.send(vec![path]).unwrap();
        let new = lock(&fakes)[1].clone();
        wait_for("the files", || {
            lock(&new.now)
                .iter()
                .any(|(m, _)| m == clip::files::MIME_FILES)
        });
        assert!(lock(&lock(&fakes)[0].sets).is_empty());
    }

    /// Answers the pings of `client` and acknowledges the clipboard parts
    /// it drops, and passes on when each key came.
    fn key_times(client: Conn) -> (mpsc::Receiver<Instant>, Arc<Mutex<ConnWriter>>) {
        let (mut reader, writer) = client.split();
        let writer = Arc::new(Mutex::new(writer));
        let (tx, rx) = mpsc::channel();
        let w = writer.clone();
        thread::spawn(move || {
            while let Ok(m) = reader.recv() {
                let now = Instant::now();
                let _ = match m {
                    Msg::Ping { t_us } => lock(&w).send(&Msg::Pong { t_us }),
                    Msg::ClipPart { data, .. } => lock(&w).send(&Msg::ClipAck {
                        len: data.len() as u32,
                    }),
                    Msg::Key { .. } if tx.send(now).is_err() => return,
                    _ => Ok(()),
                };
            }
        });
        (rx, writer)
    }

    /// Measures how long keys take to the client while clipboards of 15 MiB
    /// go to it; run by hand, in release:
    /// `cargo test --release -p server keys_beside -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn keys_beside_a_large_clipboard_measured() {
        use cliplink::tests::{Boxed, FakeClipboard};
        let fake = FakeClipboard::default();
        let f = fake.clone();
        let (script, inputs) = mpsc::channel();
        let cfg = config(vec![
            Placement {
                name: Some("a".into()),
                ..Placement::unnamed(Side::Right)
            },
            Placement {
                name: Some("b".into()),
                ..Placement::unnamed(Side::Left)
            },
        ]);
        let (addr, watch) = start(cfg, scripted(Arc::default(), inputs), move || {
            Ok(Box::new(Boxed(f.clone())) as Box<dyn Clipboard + Send>)
        });
        let (keys, _a_say) = key_times(hello(addr, "a", 1920, 1080));
        let (_b_keys, b_say) = key_times(hello(addr, "b", 1920, 1080));
        wait_for("two clients", || watch.get().clients.len() == 2);
        wait_for("the clipboard link", || lock(&fake.watcher).is_some());
        script.send(Input::Local(1919, 76)).unwrap();
        wait_for("the cursor on a", || {
            watch.get().cursor == Cursor::Client("a".into())
        });
        for what in ["none", "from the server", "from a client"] {
            // Made before the keys, as making them takes the memory's time.
            let offers: Vec<Formats> = (0..10u8).map(|i| big(b'a' + i)).collect();
            let (fake, b_say) = (fake.clone(), b_say.clone());
            let copying = thread::spawn(move || {
                for (i, formats) in offers.into_iter().enumerate() {
                    match what {
                        "none" => {}
                        "from the server" => fake.change(formats),
                        _ => lock(&b_say)
                            .send(&Msg::ClipOffer {
                                seq: 1 + i as u32,
                                formats,
                            })
                            .unwrap(),
                    }
                    thread::sleep(Duration::from_millis(300));
                }
            });
            let mut pressed = Vec::new();
            while !copying.is_finished() {
                pressed.push(Instant::now());
                script
                    .send(Input::Key(0x41, 0x1E, pressed.len() % 2 == 1))
                    .unwrap();
                thread::sleep(Duration::from_millis(1));
            }
            copying.join().unwrap();
            let mut took: Vec<Duration> = pressed
                .iter()
                .map(|at| keys.recv_timeout(Duration::from_secs(5)).unwrap() - *at)
                .collect();
            took.sort();
            let n = took.len();
            println!(
                "clipboard {what}: {n} keys, p50 {:?}, p99 {:?}, p99.9 {:?}, most {:?}",
                took[n / 2],
                took[n * 99 / 100],
                took[n * 999 / 1000],
                took[n - 1]
            );
        }
    }

    /// Measures how long keys take to one client while another connects and
    /// is sent the 15 MiB the clipboard holds; run by hand, in release, as
    /// [`keys_beside_a_large_clipboard_measured`].
    #[test]
    #[ignore = "a measurement"]
    fn keys_beside_a_client_connecting_measured() {
        use cliplink::tests::Gated;
        let gated = Gated::default();
        let g = gated.clone();
        let (script, inputs) = mpsc::channel();
        let cfg = config(vec![
            Placement {
                name: Some("a".into()),
                ..Placement::unnamed(Side::Right)
            },
            Placement {
                name: Some("b".into()),
                ..Placement::unnamed(Side::Left)
            },
        ]);
        let (addr, watch) = start(cfg, scripted(Arc::default(), inputs), move || {
            Ok(Box::new(g.clone()) as Box<dyn Clipboard + Send>)
        });
        let (keys, _a_say) = key_times(hello(addr, "a", 1920, 1080));
        wait_for("the client", || watch.get().clients.len() == 1);
        script.send(Input::Local(1919, 76)).unwrap();
        wait_for("the cursor on a", || {
            watch.get().cursor == Cursor::Client("a".into())
        });
        for held in [false, true] {
            if held {
                wait_for("the clipboard watched", || {
                    gated.change(big(b'z')) == clip::Delivery::Sent
                });
            }
            thread::sleep(Duration::from_millis(500));
            let connecting = thread::spawn(move || {
                for _ in 0..10 {
                    let (got, _say) = answering(hello(addr, "b", 1920, 1080));
                    if held {
                        wait_got(&got, 5, |m| {
                            matches!(m, Msg::ClipOffer { .. }).then_some(())
                        });
                    }
                    thread::sleep(Duration::from_millis(200));
                }
            });
            let mut pressed = Vec::new();
            while !connecting.is_finished() {
                pressed.push(Instant::now());
                script
                    .send(Input::Key(0x41, 0x1E, pressed.len() % 2 == 1))
                    .unwrap();
                thread::sleep(Duration::from_millis(1));
            }
            connecting.join().unwrap();
            let mut took: Vec<Duration> = pressed
                .iter()
                .map(|at| keys.recv_timeout(Duration::from_secs(5)).unwrap() - *at)
                .collect();
            took.sort();
            let n = took.len();
            println!(
                "connecting, 15 MiB held {held}: {n} keys, p50 {:?}, p99 {:?}, p99.9 {:?}, most {:?}",
                took[n / 2],
                took[n * 99 / 100],
                took[n * 999 / 1000],
                took[n - 1]
            );
        }
    }

    #[test]
    fn a_client_that_reads_nothing_is_dropped_while_a_large_clipboard_waits() {
        use cliplink::tests::{Boxed, FakeClipboard};
        let fake = FakeClipboard::default();
        let f = fake.clone();
        let (addr, watch) = start(single(), fake_capture(Arc::default()), move || {
            Ok(Box::new(Boxed(f.clone())) as Box<dyn Clipboard + Send>)
        });
        let mut client = connect(addr);
        loop {
            if let Msg::Ping { t_us } = client.recv().unwrap() {
                client.send(&Msg::Pong { t_us }).unwrap();
                break;
            }
        }
        let silent = Instant::now();
        wait_for("the clipboard link", || lock(&fake.watcher).is_some());
        for fill in *b"abcd" {
            fake.change(big(fill));
        }
        // From here on the client neither reads nor answers.
        let deadline = Instant::now() + Duration::from_secs(12);
        while watch.get().clients.len() == 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        let took = silent.elapsed();
        eprintln!("dropped: {} after {took:?}", watch.get().clients.is_empty());
        assert!(
            watch.get().clients.is_empty(),
            "still a member after {took:?}"
        );
        assert!(took < SILENCE_TIMEOUT + PING_INTERVAL * 3, "{took:?}");
        drop(client);
    }

    #[test]
    fn a_client_sending_a_large_clipboard_over_a_slow_link_stays() {
        use cliplink::tests::{Boxed, FakeClipboard};
        let fake = FakeClipboard::default();
        let f = fake.clone();
        let (addr, watch) = start(single(), fake_capture(Arc::default()), move || {
            Ok(Box::new(Boxed(f.clone())) as Box<dyn Clipboard + Send>)
        });
        // 15 MiB in one frame take about 7 s on this link.
        let (via, passed) = slow_link(addr, 2 << 20);
        let (got, writer) = answering(hello(via, "", 100, 100));
        wait_got(&got, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        // Pings are answered by now.
        thread::sleep(PING_INTERVAL * 2);
        let started = Instant::now();
        lock(&writer)
            .send(&Msg::ClipOffer {
                seq: 1,
                formats: big(b'u'),
            })
            .expect("the server closed the connection while it was sent");
        // The link still holds megabytes of it as the send returns: waited
        // for while it passes them on.
        let mut moved = (passed.load(Ordering::Relaxed), Instant::now());
        while lock(&fake.sets).is_empty() {
            let now = passed.load(Ordering::Relaxed);
            if now != moved.0 {
                moved = (now, Instant::now());
            }
            assert!(
                moved.1.elapsed() < Duration::from_secs(5),
                "not set {:?} after the link passed {now} bytes",
                moved.1.elapsed()
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fake.wait_sets(1), vec![big(b'u')]);
        eprintln!("clipboard set after {:?}", started.elapsed());
        thread::sleep(PING_INTERVAL * 2);
        assert_eq!(watch.get().clients.len(), 1, "dropped while it sent");
        assert!(matches!(got.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn only_the_newest_clipboard_waits_for_a_slow_client() {
        use cliplink::tests::{Boxed, FakeClipboard};
        let fake = FakeClipboard::default();
        let f = fake.clone();
        let (addr, _server) = start(single(), fake_capture(Arc::default()), move || {
            Ok(Box::new(Boxed(f.clone())) as Box<dyn Clipboard + Send>)
        });
        let client = connect(addr);
        wait_for("the clipboard link", || lock(&fake.watcher).is_some());
        // The client reads nothing while four copies are made.
        for fill in *b"abcd" {
            fake.change(big(fill));
            thread::sleep(Duration::from_millis(200));
        }
        let (got, _writer) = answering(client);
        let mut fills = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match got.recv_timeout(Duration::from_millis(1500)) {
                Ok((_, Ok(Msg::ClipOffer { formats, .. }))) => fills.push(formats[0].1[0]),
                Ok((_, Ok(_))) => {}
                Ok((_, Err(e))) => panic!("the connection ended: {e}"),
                Err(_) if fills.last() == Some(&b'd') => break,
                Err(_) => {}
            }
        }
        eprintln!("offers that came: {:?}", String::from_utf8_lossy(&fills));
        assert_eq!(fills, b"d", "older offers were queued");
    }

    /// A folder in the temp folder, removed again when dropped.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            static N: AtomicU64 = AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "floe-server-test-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&p).unwrap();
            Scratch(p)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The copies a test client's file channel received, each as its id and
    /// the (name, contents) of its top-level files, read as it came in.
    type Copies = mpsc::Receiver<(u64, Vec<(String, Vec<u8>)>)>;

    /// Opens a file channel for session `session` as the client does, and
    /// receives into `dir`.
    fn file_channel(
        addr: SocketAddr,
        session: u64,
        dir: &std::path::Path,
    ) -> (clip::files::Files, Copies) {
        file_channel_numbered(addr, session, dir, Arc::default())
    }

    /// [`file_channel`], the client's clipboard changes numbered by
    /// `changes`, as its `ClipOffer`s are.
    fn file_channel_numbered(
        addr: SocketAddr,
        session: u64,
        dir: &std::path::Path,
        changes: Arc<AtomicU32>,
    ) -> (clip::files::Files, Copies) {
        let s = TcpStream::connect(addr).unwrap();
        let socket = s.try_clone().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut conn = Conn::client_for(s, SECRET, None, proto::Channel::Files).unwrap();
        conn.set_read_timeout(None).unwrap();
        conn.send(&Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id: session,
            app: String::new(),
        })
        .unwrap();
        let files = clip::files::Files::with_changes(dir.to_path_buf(), Box::new(|_| {}), changes);
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        files.watch(Box::new(move |f| {
            if let clip::files::Finished::Received { id, paths } = f {
                let got = paths
                    .iter()
                    .map(|p| {
                        let name = p.file_name().unwrap().to_string_lossy().into_owned();
                        (name, std::fs::read(p).unwrap_or_default())
                    })
                    .collect();
                let _ = lock(&tx).send((*id, got));
            }
            true
        }));
        files.attach(conn, socket).unwrap();
        (files, rx)
    }

    /// server | a | b, sharing a fake clipboard, or with a clipboard that
    /// fails to open when `clipboard` is false. Both open a file channel, a
    /// first, unless `a_channel` is false.
    struct Two {
        addr: SocketAddr,
        src: std::path::PathBuf,
        /// Where the server receives files.
        server_root: std::path::PathBuf,
        fake: cliplink::tests::FakeClipboard,
        script: mpsc::Sender<Input>,
        a: Got,
        a_id: u64,
        a_say: Arc<Mutex<ConnWriter>>,
        /// Held, a hangs ([`answering_held`]).
        a_gate: Arc<Mutex<()>>,
        /// a's keepalives said it takes `Msg::Helper`.
        _a_socket: UdpSocket,
        a_files: Option<(clip::files::Files, Copies)>,
        b_files: (clip::files::Files, Copies),
        b: Got,
        b_id: u64,
        b_say: Arc<Mutex<ConnWriter>>,
        /// Quits after the clients above have gone.
        _server: Running,
        _t: Scratch,
    }

    fn two_clients(tag: &str, clipboard: bool, a_channel: bool) -> Two {
        use cliplink::tests::{Boxed, FakeClipboard};
        let t = Scratch::new(tag);
        let src = t.0.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let fake = FakeClipboard::default();
        let f = fake.clone();
        let (script, inputs) = mpsc::channel();
        let mut cfg = config(vec![
            Placement {
                name: Some("a".into()),
                ..Placement::unnamed(Side::Right)
            },
            Placement {
                name: Some("b".into()),
                of: Some("a".into()),
                ..Placement::unnamed(Side::Right)
            },
        ]);
        cfg.helpers = Some(t.0.join("known_helpers"));
        let server_root = t.0.join("server");
        let root = Some(server_root.clone());
        let (addr, watch) = start_in(root, cfg, scripted(Arc::default(), inputs), move || {
            if !clipboard {
                return no_clipboard();
            }
            Ok(Box::new(Boxed(f.clone())) as Box<dyn Clipboard + Send>)
        });
        let (a, a_id) = hello_session(addr, "a", 1920, 1080);
        let (b, b_id) = hello_session(addr, "b", 1920, 1080);
        let a_socket = punch_with(&a, addr, KEEPALIVE_HELPER);
        let a_gate = Arc::default();
        let (a, a_say) = answering_held(a, &a_gate, false);
        let (b, b_say) = answering(b);
        wait_for("two clients", || watch.get().clients.len() == 2);
        let a_files = a_channel.then(|| file_channel(addr, a_id, &t.0.join("a")));
        // Before b's, and taken in first.
        if a_channel {
            wait_for("a's file channel", || lock(&FILES_TAKEN).contains(&a_id));
        }
        let b_files = file_channel(addr, b_id, &t.0.join("b"));
        wait_for("b's file channel", || lock(&FILES_TAKEN).contains(&b_id));
        Two {
            addr,
            src,
            server_root,
            fake,
            script,
            a,
            a_id,
            a_say,
            a_gate,
            _a_socket: a_socket,
            a_files,
            b_files,
            b,
            b_id,
            b_say,
            _server: watch,
            _t: t,
        }
    }

    impl Two {
        /// Drags a new file `name` from the server onto a.
        fn drag_onto_a(&self, name: &str) -> u64 {
            let path = self.src.join(name);
            std::fs::write(&path, name.as_bytes()).unwrap();
            self.script.send(Input::Drag(vec![path])).unwrap();
            // The cursor crosses with the drag only once the server has
            // taken in a file channel; the last one opened may still be on
            // its way to the hub. A crossing that does not happen changes
            // nothing, so the cursor goes onto the edge again until it
            // crosses, as a user's would; once it has, these moves are
            // ignored.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                self.script.send(Input::Local(1919, 300)).unwrap();
                match self.a.recv_timeout(Duration::from_millis(100)) {
                    Ok((_, Ok(Msg::DragFiles { transfer_id, names }))) => {
                        assert_eq!(names, [name]);
                        return transfer_id;
                    }
                    Ok((_, Ok(_))) => {}
                    Ok((_, Err(e))) => panic!("the connection ended: {e}"),
                    Err(_) => assert!(Instant::now() < deadline, "no DragFiles in 5 s"),
                }
            }
        }
    }

    impl Two {
        /// The folder the server receives copy `id` into.
        fn server_copy(&self, id: u64) -> std::path::PathBuf {
            self.server_root.join(clip::files::dir_name(id))
        }

        fn say_a(&self, m: Msg) {
            lock(&self.a_say).send(&m).unwrap();
        }

        fn say_b(&self, m: Msg) {
            lock(&self.b_say).send(&m).unwrap();
        }

        /// A new file `name` in the source folder, its name its contents.
        fn file(&self, name: &str) -> std::path::PathBuf {
            let path = self.src.join(name);
            std::fs::write(&path, name.as_bytes()).unwrap();
            path
        }

        /// Puts the cursor on a and holds the left button down there.
        fn press_on_a(&self) {
            self.script.send(Input::Local(1919, 300)).unwrap();
            wait_got(&self.a, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
            self.script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
            let down = Msg::Button {
                button: BUTTON_LEFT,
                down: true,
            };
            wait_got(&self.a, 5, |m| (m == down).then_some(()));
        }

        /// a reports a drag of `name` at its side `side`, and the cursor
        /// goes on that way by `dx` until a is told to send the files:
        /// their copy id. Until the hub has the report, the cursor stays
        /// on the edge, as a user's would.
        fn drag_off_a(&self, side: u8, name: &str, dx: i32) -> u64 {
            self.say_a(Msg::DragOver {
                side,
                names: vec![name.into()],
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                self.script.send(Input::Raw(dx, 0)).unwrap();
                match self.a.recv_timeout(Duration::from_millis(100)) {
                    Ok((_, Ok(Msg::DragSend { transfer_id }))) => return transfer_id,
                    Ok((_, Ok(_))) => {}
                    Ok((_, Err(e))) => panic!("the connection ended: {e}"),
                    Err(_) => assert!(Instant::now() < deadline, "no DragSend in 5 s"),
                }
            }
        }

        /// a's drag of `dragged.txt` carried on to b, which was told: its
        /// copy id.
        fn relayed_to_b(&self) -> u64 {
            self.press_on_a();
            let id = self.drag_off_a(1, "dragged.txt", 3000);
            wait_got(&self.b, 5, |m| {
                matches!(m, Msg::DragFiles { transfer_id, .. } if transfer_id == id).then_some(())
            });
            id
        }
    }

    /// The next message `got` got other than `DragExits` and the rate of a
    /// helper's motion, within 5 seconds.
    fn next_got(got: &Got) -> Msg {
        wait_got(got, 5, |m| {
            let other = matches!(
                m,
                Msg::DragExits { .. } | Msg::Helper(HelperNote::Rate { .. })
            );
            (!other).then_some(m)
        })
        .1
    }

    /// Panics if `got` gets a message `f` picks within `ms` milliseconds.
    fn none_within(got: &Got, ms: u64, f: impl Fn(&Msg) -> bool) {
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match got.recv_timeout(left) {
                Ok((_, Ok(m))) => assert!(!f(&m), "got {m:?}"),
                Ok((_, Err(e))) => panic!("the connection ended: {e}"),
                Err(_) => return,
            }
        }
    }

    /// Opens a file channel for session `session` that the test writes on
    /// itself.
    fn raw_file_channel(addr: SocketAddr, session: u64) -> Conn {
        let s = TcpStream::connect(addr).unwrap();
        let mut conn = Conn::client_for(s, SECRET, None, proto::Channel::Files).unwrap();
        conn.send(&Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id: session,
            app: String::new(),
        })
        .unwrap();
        conn
    }

    /// A drop on the server that reports what the hub tells it: the copies
    /// in or not coming, and apart, how they come.
    struct FakeSink {
        sunk: Mutex<mpsc::Sender<(u64, Option<Vec<(String, Vec<u8>)>>)>>,
        coming: Mutex<mpsc::Sender<clip::files::Finished>>,
        /// What `drops` says.
        drops: Arc<AtomicBool>,
    }

    impl SinkFiles for FakeSink {
        fn files(&self, id: u64, paths: Vec<std::path::PathBuf>) {
            let got = paths
                .iter()
                .map(|p| {
                    let name = p.file_name().unwrap().to_string_lossy().into_owned();
                    (name, std::fs::read(p).unwrap_or_default())
                })
                .collect();
            let _ = lock(&self.sunk).send((id, Some(got)));
        }

        fn coming(&self, f: clip::files::Finished) {
            let _ = lock(&self.coming).send(f);
        }

        fn cancel(&self, id: u64) {
            let _ = lock(&self.sunk).send((id, None));
        }
    }

    impl sink::ServerSink for FakeSink {
        fn start(&self, _id: u64, _names: Vec<String>, _buttons: u32) {}

        fn up(&self, _button: u8) {}

        fn drops(&self) -> bool {
            self.drops.load(Ordering::Acquire)
        }
    }

    type Sunk = mpsc::Receiver<(u64, Option<Vec<(String, Vec<u8>)>>)>;

    /// Gives the server a fake drop sink: what it is told comes out of the
    /// receiver.
    fn with_sink(two: &Two) -> Sunk {
        with_sink_told(two).0
    }

    /// [`with_sink`], with how the copies come out of the second receiver.
    fn with_sink_told(two: &Two) -> (Sunk, mpsc::Receiver<clip::files::Finished>) {
        let (sunk, coming, _) = with_sink_dropping(two);
        (sunk, coming)
    }

    /// [`with_sink_told`], whose `drops` says what the flag says (true at
    /// first).
    fn with_sink_dropping(
        two: &Two,
    ) -> (Sunk, mpsc::Receiver<clip::files::Finished>, Arc<AtomicBool>) {
        let (tx, rx) = mpsc::channel();
        let (coming_tx, coming) = mpsc::channel();
        let drops = Arc::new(AtomicBool::new(true));
        two.script
            .send(Input::Sink(Arc::new(FakeSink {
                sunk: Mutex::new(tx),
                coming: Mutex::new(coming_tx),
                drops: drops.clone(),
            })))
            .unwrap();
        (rx, coming, drops)
    }

    #[test]
    fn files_copied_on_the_server_go_to_every_client() {
        use clip::files::{MIME_FILES, uri_list};
        let two = two_clients("copy-to-all", true, true);
        let (a_files, b_files) = (&two.a_files.as_ref().unwrap().1, &two.b_files.1);
        let one = two.src.join("one.txt");
        std::fs::write(&one, b"copied").unwrap();
        let copied = vec![(MIME_FILES.to_owned(), uri_list(&[one]))];
        let want = vec![("one.txt".to_owned(), b"copied".to_vec())];
        // Copied again until both have it: a channel may still be on its way.
        let (mut on_a, mut on_b) = (false, false);
        for _ in 0..20 {
            two.fake.change(copied.clone());
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline && !(on_a && on_b) {
                if let Ok((_, got)) = a_files.recv_timeout(Duration::from_millis(10)) {
                    assert_eq!(got, want);
                    on_a = true;
                }
                if let Ok((_, got)) = b_files.try_recv() {
                    assert_eq!(got, want);
                    on_b = true;
                }
            }
            if on_a && on_b {
                break;
            }
        }
        assert!(on_a, "a did not get the copied files");
        assert!(on_b, "b did not get the copied files");
    }

    #[test]
    fn dragged_files_go_only_to_the_client_under_the_cursor() {
        let two = two_clients("drag-to-one", true, true);
        let id = two.drag_onto_a("dragged.txt");
        let (got_id, got) = two
            .a_files
            .as_ref()
            .unwrap()
            .1
            .recv_timeout(Duration::from_secs(10))
            .expect("a did not get the dragged files");
        assert_eq!(got_id, id);
        assert_eq!(
            got,
            vec![("dragged.txt".to_owned(), b"dragged.txt".to_vec())]
        );
        assert!(
            two.b_files
                .1
                .recv_timeout(Duration::from_millis(500))
                .is_err(),
            "b got the dragged files"
        );
    }

    #[test]
    fn a_drag_from_the_server_goes_on_from_a_client_to_the_next_with_its_files() {
        let two = two_clients("drag-on-to-b", true, true);
        let id = two.drag_onto_a("dragged.txt");
        // On to b with the button held, whether or not a has the files yet.
        two.script.send(Input::Raw(3000, 0)).unwrap();
        wait_got(&two.a, 5, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
        wait_got(&two.b, 5, |m| {
            matches!(m, Msg::DragFiles { transfer_id, .. } if transfer_id == id).then_some(())
        });
        let (got_id, got) = loop {
            let (got_id, got) = two
                .b_files
                .1
                .recv_timeout(Duration::from_secs(10))
                .expect("b did not get the dragged files");
            if got_id == id {
                break (got_id, got);
            }
        };
        assert_eq!(got_id, id);
        assert_eq!(
            got,
            vec![("dragged.txt".to_owned(), b"dragged.txt".to_vec())]
        );
        // a letting go of its drag is not taken for b's.
        two.say_a(Msg::DragCancel { transfer_id: id });
        none_within(&two.b, 300, |m| matches!(m, Msg::DragCancel { .. }));
    }

    #[test]
    fn dragged_files_go_without_a_clipboard_too() {
        let two = two_clients("drag-no-clipboard", false, true);
        let id = two.drag_onto_a("dragged.txt");
        let (got_id, got) = two
            .a_files
            .as_ref()
            .unwrap()
            .1
            .recv_timeout(Duration::from_secs(10))
            .expect("a did not get the dragged files");
        assert_eq!(got_id, id);
        assert_eq!(
            got,
            vec![("dragged.txt".to_owned(), b"dragged.txt".to_vec())]
        );
    }

    #[test]
    fn a_clients_offer_goes_on_numbered_among_the_copies_and_one_older_than_its_files_goes_nowhere()
    {
        let two = two_clients("relay-seq", false, false);
        // a has been copying for a while: its numbers are far past the
        // server's.
        let changes = Arc::new(AtomicU32::new(1000));
        let (a_files, a_got) =
            file_channel_numbered(two.addr, two.a_id, &two._t.0.join("a"), changes.clone());
        wait_for("a's file channel", || {
            lock(&FILES_TAKEN).contains(&two.a_id)
        });
        let (b_files, b_got) = &two.b_files;
        let clip_offer = |m: Msg| match m {
            Msg::ClipOffer { seq, formats } => Some((seq, formats)),
            _ => None,
        };

        let text = changes.fetch_add(1, Ordering::Relaxed);
        two.say_a(Msg::ClipOffer {
            seq: text,
            formats: cliplink::tests::text("copied on a"),
        });
        let (_, (seq, formats)) = wait_got(&two.b, 5, clip_offer);
        assert_eq!(formats, cliplink::tests::text("copied on a"));
        // What b's clipboard link does with it.
        assert!(b_files.peer_change(seq));

        // Files a copied after it go on to b numbered after it there.
        let path = two.file("copied.txt");
        let mut got = None;
        for _ in 0..20 {
            a_files.send(vec![path.clone()]).unwrap();
            if let Ok(g) = b_got.recv_timeout(Duration::from_millis(500)) {
                got = Some(g);
                break;
            }
        }
        let (_, got) = got.expect("b refused the files copied on a after its text");
        assert_eq!(got, vec![("copied.txt".to_owned(), b"copied.txt".to_vec())]);
        assert!(
            a_got.recv_timeout(Duration::from_millis(300)).is_err(),
            "a got its own files back"
        );

        // Text a copied before those files, coming after them, goes nowhere.
        two.say_a(Msg::ClipOffer {
            seq: text,
            formats: cliplink::tests::text("late"),
        });
        none_within(&two.b, 500, |m| matches!(m, Msg::ClipOffer { .. }));
        // A newer one goes on.
        two.say_a(Msg::ClipOffer {
            seq: changes.fetch_add(1, Ordering::Relaxed),
            formats: cliplink::tests::text("newer"),
        });
        let (_, (newer, formats)) = wait_got(&two.b, 5, clip_offer);
        assert_eq!(formats, cliplink::tests::text("newer"));
        assert!(newer > seq);
        assert!(b_files.peer_change(newer));
    }

    #[test]
    fn files_passed_on_as_they_come_are_numbered_after_the_text_before_them_and_older_text_leaves_them()
     {
        let two = two_clients("relay-fed-seq", true, false);
        let changes = Arc::new(AtomicU32::new(1000));
        // a's files come in slowly, so they still come when the late text
        // does: about 3 s for these.
        let (via, _) = slow_link(two.addr, 2 << 20);
        let (a_files, _a_got) =
            file_channel_numbered(via, two.a_id, &two._t.0.join("a"), changes.clone());
        wait_for("a's file channel", || {
            lock(&FILES_TAKEN).contains(&two.a_id)
        });
        let (b_files, b_got) = &two.b_files;
        let clip_offer = |m: Msg| match m {
            Msg::ClipOffer { seq, formats } => Some((seq, formats)),
            _ => None,
        };
        let text = changes.fetch_add(1, Ordering::Relaxed);
        two.say_a(Msg::ClipOffer {
            seq: text,
            formats: cliplink::tests::text("copied on a"),
        });
        let (_, (seq, _)) = wait_got(&two.b, 5, clip_offer);
        // What b's clipboard link does with it.
        assert!(b_files.peer_change(seq));

        let body: Vec<u8> = (0..6u32 << 20).map(|i| (i % 241) as u8).collect();
        let big = two.src.join("big.bin");
        std::fs::write(&big, &body).unwrap();
        let id = a_files.send(vec![big]).unwrap();
        wait_for("the copy to start coming in on the server", || {
            two.server_copy(id).exists()
        });
        // b is offered it as it comes, numbered after the text there: the
        // text is older now.
        wait_for("b to be offered the copy", || !b_files.peer_change(seq));

        // Text a copied before the files, coming after them, goes nowhere
        // and calls nothing off.
        two.say_a(Msg::ClipOffer {
            seq: text,
            formats: cliplink::tests::text("late"),
        });
        none_within(&two.b, 500, |m| matches!(m, Msg::ClipOffer { .. }));
        assert!(two.server_copy(id).exists(), "still coming in");
        let (_, got) = b_got
            .recv_timeout(Duration::from_secs(60))
            .expect("b did not get the files passed on");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "big.bin");
        assert!(got[0].1 == body, "b got other bytes");
        assert!(
            !lock(&two.fake.sets).contains(&cliplink::tests::text("late")),
            "the late text went on the server's clipboard"
        );
    }

    #[test]
    fn without_a_clipboard_files_copied_on_a_go_to_b_and_not_back() {
        let two = two_clients("relay-copy", false, true);
        let path = two.file("copied.txt");
        let (a_files, a_got) = two.a_files.as_ref().unwrap();
        // Copied again until b has it: b's channel may still be on its way,
        // and with a's alone the copy is refused.
        let mut got = None;
        for _ in 0..20 {
            a_files.send(vec![path.clone()]).unwrap();
            if let Ok(g) = two.b_files.1.recv_timeout(Duration::from_millis(500)) {
                got = Some(g);
                break;
            }
        }
        let (_, got) = got.expect("b did not get the files copied on a");
        assert_eq!(got, vec![("copied.txt".to_owned(), b"copied.txt".to_vec())]);
        assert!(
            a_got.recv_timeout(Duration::from_millis(500)).is_err(),
            "a got its own files back"
        );
    }

    #[test]
    fn with_a_clipboard_files_copied_on_a_go_on_it_and_to_b_and_not_back() {
        let two = two_clients("relay-copy-clip", true, true);
        let path = two.file("copied.txt");
        let (a_files, a_got) = two.a_files.as_ref().unwrap();
        // Copied again until b has it: b's channel may still be on its way.
        let mut got = None;
        for _ in 0..20 {
            a_files.send(vec![path.clone()]).unwrap();
            if let Ok(g) = two.b_files.1.recv_timeout(Duration::from_millis(500)) {
                got = Some(g);
                break;
            }
        }
        let (_, got) = got.expect("b did not get the files copied on a");
        assert_eq!(got, vec![("copied.txt".to_owned(), b"copied.txt".to_vec())]);
        let on_clipboard = two
            .fake
            .wait_sets(1)
            .iter()
            .filter_map(|f| clip::files::files_of(f))
            .any(|p| p.len() == 1 && p[0].ends_with("copied.txt"));
        assert!(on_clipboard, "on the server's clipboard too");
        assert!(
            a_got.recv_timeout(Duration::from_millis(500)).is_err(),
            "a got its own files back"
        );
    }

    #[test]
    fn a_drag_onto_a_client_without_a_file_channel_is_called_off_at_once() {
        let two = two_clients("drag-no-channel", true, false);
        let id = two.drag_onto_a("dragged.txt");
        wait_got(&two.a, 5, |m| {
            matches!(m, Msg::DragCancel { transfer_id } if transfer_id == id).then_some(())
        });
        assert!(
            two.b_files
                .1
                .recv_timeout(Duration::from_millis(500))
                .is_err(),
            "b got the dragged files"
        );
    }

    #[test]
    fn a_file_drag_thrown_at_the_edge_goes_over_with_the_mouse_at_rest() {
        let two = two_clients("drag-rest", false, true);
        let path = two.src.join("thrown.txt");
        std::fs::write(&path, b"thrown").unwrap();
        two.script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
        two.script.send(Input::Local(1919, 300)).unwrap();
        assert_eq!(input_of(&two.a, 200), [], "not known to be files yet");
        // The strip at the edge hears of the drag. No move comes any more.
        two.script.send(Input::Drag(vec![path])).unwrap();
        wait_got(&two.a, 5, |m| {
            matches!(m, Msg::DragFiles { .. }).then_some(())
        });
        two.script.send(Input::Button(BUTTON_LEFT, false)).unwrap();
        let button = |down| Msg::Button {
            button: BUTTON_LEFT,
            down,
        };
        let is_button = |m: &Msg| matches!(m, Msg::Button { .. } | Msg::ButtonAt { .. });
        let next = || wait_got(&two.a, 10, |m| Some(m).filter(is_button)).1;
        let mut buttons = vec![next(), next()];
        buttons.extend(input_of(&two.a, 300).into_iter().filter(is_button));
        assert_eq!(buttons.len(), 2, "{buttons:?}");
        assert_eq!(buttons[0], button(true));
    }

    #[test]
    fn a_file_drag_off_a_goes_through_the_server_to_b_as_the_same_copy() {
        let two = two_clients("relay-to-b", true, true);
        let path = two.file("dragged.txt");
        two.press_on_a();
        let id = two.drag_off_a(1, "dragged.txt", 3000);
        let up = Msg::Button {
            button: BUTTON_LEFT,
            down: false,
        };
        assert_eq!(next_got(&two.a), up);
        assert_eq!(next_got(&two.a), Msg::Leave);
        wait_got(&two.b, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
        assert_eq!(
            next_got(&two.b),
            Msg::DragFiles {
                transfer_id: id,
                names: vec!["dragged.txt".into()]
            }
        );
        assert_eq!(
            next_got(&two.b),
            Msg::Button {
                button: BUTTON_LEFT,
                down: true
            }
        );

        assert!(two.a_files.as_ref().unwrap().0.send_as(id, vec![path]));
        let (got_id, got) = two
            .b_files
            .1
            .recv_timeout(Duration::from_secs(10))
            .expect("b did not get the dragged files");
        assert_eq!(got_id, id);
        assert_eq!(
            got,
            vec![("dragged.txt".to_owned(), b"dragged.txt".to_vec())]
        );
        // b has it all, so the server had it: it keeps its copy while b's
        // drag may still go on with the cursor, and removes it once that
        // drag is over.
        let copy = two.server_copy(id);
        thread::sleep(Duration::from_millis(300));
        assert!(copy.exists(), "removed while b's drag may go on");
        two.say_b(Msg::DragLanded {
            transfer_id: id,
            taken: true,
        });
        wait_for("the copy on the server to go", || !copy.exists());
        thread::sleep(Duration::from_millis(300));
        assert!(
            lock(&two.fake.sets).is_empty(),
            "the dragged files went on the clipboard"
        );
        none_within(&two.a, 300, |m| matches!(m, Msg::DragCancel { .. }));
        none_within(&two.b, 0, |m| matches!(m, Msg::DragCancel { .. }));
    }

    #[test]
    fn a_file_drag_off_a_onto_the_server_goes_to_the_sink_and_not_on_the_clipboard() {
        let two = two_clients("relay-to-sink", true, true);
        let sunk = with_sink(&two);
        let path = two.file("dragged.txt");
        two.press_on_a();
        let id = two.drag_off_a(0, "dragged.txt", -100);
        let up = Msg::Button {
            button: BUTTON_LEFT,
            down: false,
        };
        assert_eq!(next_got(&two.a), up);
        assert_eq!(next_got(&two.a), Msg::Leave);

        assert!(two.a_files.as_ref().unwrap().0.send_as(id, vec![path]));
        let got = sunk
            .recv_timeout(Duration::from_secs(10))
            .expect("the sink did not get the dragged files");
        assert_eq!(
            got,
            (
                id,
                Some(vec![("dragged.txt".to_owned(), b"dragged.txt".to_vec())])
            )
        );
        thread::sleep(Duration::from_millis(300));
        assert!(two.server_copy(id).exists(), "the sink's copy was removed");
        assert!(
            lock(&two.fake.sets).is_empty(),
            "the dragged files went on the clipboard"
        );
        let _ = std::fs::remove_dir_all(two.server_copy(id));
    }

    #[test]
    fn a_file_drag_off_a_goes_on_across_the_server_to_a_client_with_the_cursor() {
        // Its copy in on the server before the cursor goes on, and still
        // coming then.
        for in_first in [true, false] {
            let two = two_clients(&format!("relay-on-{in_first}"), true, true);
            let sunk = with_sink(&two);
            let path = two.file("dragged.txt");
            two.press_on_a();
            let id = two.drag_off_a(0, "dragged.txt", -100);
            wait_got(&two.a, 5, |m| (m == Msg::Leave).then_some(()));
            let (a_files, a_got) = two.a_files.as_ref().unwrap();
            if in_first {
                assert!(a_files.send_as(id, vec![path.clone()]));
                let (got_id, got) = sunk
                    .recv_timeout(Duration::from_secs(10))
                    .expect("the sink did not get the dragged files");
                assert_eq!(got_id, id);
                assert!(got.is_some());
            }
            // Out at the server's border with the button still held: the
            // drag goes on to the client there (a again, its source).
            two.script.send(Input::Local(1919, 300)).unwrap();
            wait_got(&two.a, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
            assert_eq!(
                next_got(&two.a),
                Msg::DragFiles {
                    transfer_id: id,
                    names: vec!["dragged.txt".into()]
                },
                "in first: {in_first}"
            );
            assert_eq!(
                next_got(&two.a),
                Msg::Button {
                    button: BUTTON_LEFT,
                    down: true
                }
            );
            if !in_first {
                assert!(a_files.send_as(id, vec![path]));
            }
            let (got_id, got) = loop {
                let (got_id, got) = a_got
                    .recv_timeout(Duration::from_secs(10))
                    .expect("a did not get the dragged files back");
                if got_id == id {
                    break (got_id, got);
                }
            };
            assert_eq!(got_id, id);
            assert_eq!(
                got,
                vec![("dragged.txt".to_owned(), b"dragged.txt".to_vec())]
            );
            let copy = two.server_copy(id);
            none_within(&two.a, 300, |m| matches!(m, Msg::DragCancel { .. }));
            if !in_first {
                assert!(sunk.try_recv().is_err(), "the sink got the copy");
            }
            // How the drop it went on to ended reaches its source once,
            // whatever the server's drop said before: b stands in for a
            // third client the drag went on to (here it went back to a,
            // whose own word is not passed back to it).
            none_within(&two.a, 300, |m| matches!(m, Msg::DragLanded { .. }));
            assert!(copy.exists(), "removed while a's drag may go on");
            two.say_a(Msg::DragLanded {
                transfer_id: id,
                taken: in_first,
            });
            wait_for("the copy on the server to go", || !copy.exists());
            none_within(&two.a, 300, |m| matches!(m, Msg::DragLanded { .. }));
            two.say_b(Msg::DragLanded {
                transfer_id: id,
                taken: in_first,
            });
            wait_got(&two.a, 5, |m| {
                (m == Msg::DragLanded {
                    transfer_id: id,
                    taken: in_first,
                })
                .then_some(())
            });
        }
    }

    #[test]
    fn a_file_drag_off_a_onto_a_server_without_a_sink_is_removed_once_in() {
        let two = two_clients("relay-no-sink", true, true);
        let path = two.file("dragged.txt");
        two.press_on_a();
        let id = two.drag_off_a(0, "dragged.txt", -100);
        let (sent_tx, sent) = mpsc::channel();
        let sent_tx = Mutex::new(sent_tx);
        let a_files = &two.a_files.as_ref().unwrap().0;
        a_files.watch(Box::new(move |f| {
            if let clip::files::Finished::Sent { id } = f {
                let _ = lock(&sent_tx).send(*id);
            }
            false
        }));
        assert!(a_files.send_as(id, vec![path]));
        assert_eq!(sent.recv_timeout(Duration::from_secs(10)), Ok(id));
        thread::sleep(Duration::from_millis(300));
        let copy = two.server_copy(id);
        wait_for("the copy on the server to go", || !copy.exists());
        assert!(
            lock(&two.fake.sets).is_empty(),
            "the dragged files went on the clipboard"
        );
    }

    #[test]
    fn a_copy_coming_off_a_for_a_drop_on_the_server_is_told_to_the_sink() {
        let two = two_clients("relay-coming-sink", true, true);
        let (sunk, coming) = with_sink_told(&two);
        let path = two.file("dragged.txt");
        two.press_on_a();
        let id = two.drag_off_a(0, "dragged.txt", -100);
        assert!(two.a_files.as_ref().unwrap().0.send_as(id, vec![path]));
        match coming.recv_timeout(Duration::from_secs(10)) {
            Ok(clip::files::Finished::Receiving {
                id: got_id,
                entries,
                got,
                total,
            }) => {
                assert_eq!(got_id, id);
                let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
                assert_eq!(names, ["dragged.txt"]);
                assert_eq!((got, total), (0, b"dragged.txt".len() as u64));
            }
            other => panic!("the sink was not told the copy comes: {other:?}"),
        }
        let (got_id, got) = sunk
            .recv_timeout(Duration::from_secs(10))
            .expect("the sink did not get the dragged files");
        assert_eq!(got_id, id);
        assert!(got.is_some());
        let _ = std::fs::remove_dir_all(two.server_copy(id));

        // A drag that went on to b is not the sink's.
        let two = two_clients("relay-coming-to-b", true, true);
        let (sunk, coming) = with_sink_told(&two);
        let path = two.file("dragged.txt");
        let id = two.relayed_to_b();
        assert!(two.a_files.as_ref().unwrap().0.send_as(id, vec![path]));
        let (got_id, _) = two
            .b_files
            .1
            .recv_timeout(Duration::from_secs(10))
            .expect("b did not get the dragged files");
        assert_eq!(got_id, id);
        assert!(coming.try_recv().is_err(), "told the sink");
        assert!(sunk.try_recv().is_err(), "the sink got b's files");
    }

    #[test]
    fn a_copy_the_server_removes_stays_while_a_drop_reads_it() {
        let two = two_clients("relay-kept", true, true);
        let path = two.file("dragged.txt");
        two.press_on_a();
        let id = two.drag_off_a(0, "dragged.txt", -100);
        let copy = two.server_copy(id);
        // As a drop on the server whose target still reads the copy.
        let kept = clip::files::keep(&copy);
        let (sent_tx, sent) = mpsc::channel();
        let sent_tx = Mutex::new(sent_tx);
        let a_files = &two.a_files.as_ref().unwrap().0;
        a_files.watch(Box::new(move |f| {
            if let clip::files::Finished::Sent { id } = f {
                let _ = lock(&sent_tx).send(*id);
            }
            false
        }));
        assert!(a_files.send_as(id, vec![path]));
        assert_eq!(sent.recv_timeout(Duration::from_secs(10)), Ok(id));
        // No sink here: the hub removes the copy once in.
        thread::sleep(Duration::from_millis(1000));
        assert!(copy.join("dragged.txt").exists(), "removed while kept");
        drop(kept);
        wait_for("the copy on the server to go", || !copy.exists());
    }

    #[test]
    fn a_failed_upload_from_a_calls_the_drag_off_where_it_went() {
        // To b.
        let two = two_clients("relay-upload-fails", true, false);
        let mut a_files = raw_file_channel(two.addr, two.a_id);
        wait_for("a's file channel", || {
            lock(&FILES_TAKEN).contains(&two.a_id)
        });
        let id = two.relayed_to_b();
        none_within(&two.b, 300, |m| matches!(m, Msg::DragCancel { .. }));
        a_files
            .send(&Msg::FileOffer {
                transfer_id: id,
                drag: true,
                seq: 0,
                files: Vec::new(),
            })
            .unwrap();
        wait_got(&two.b, 5, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });

        // To the server.
        let two = two_clients("relay-upload-fails-sink", true, false);
        let sunk = with_sink(&two);
        let mut a_files = raw_file_channel(two.addr, two.a_id);
        wait_for("a's file channel", || {
            lock(&FILES_TAKEN).contains(&two.a_id)
        });
        two.press_on_a();
        let id = two.drag_off_a(0, "dragged.txt", -100);
        assert!(sunk.recv_timeout(Duration::from_millis(300)).is_err());
        a_files
            .send(&Msg::FileOffer {
                transfer_id: id,
                drag: true,
                seq: 0,
                files: Vec::new(),
            })
            .unwrap();
        assert_eq!(sunk.recv_timeout(Duration::from_secs(5)), Ok((id, None)));
    }

    #[test]
    fn a_relayed_drag_off_a_client_without_a_file_channel_is_called_off_at_once() {
        let two = two_clients("relay-no-channel", true, false);
        let id = two.relayed_to_b();
        wait_got(&two.b, 5, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
    }

    #[test]
    fn a_going_away_calls_its_relayed_drag_off_on_b() {
        let two = two_clients("relay-a-gone", true, true);
        let id = two.relayed_to_b();
        none_within(&two.b, 300, |m| matches!(m, Msg::DragCancel { .. }));
        ends(&two.a_say);
        wait_got(&two.b, 5, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
    }

    #[test]
    fn b_going_away_calls_the_relayed_drag_off_on_a() {
        let two = two_clients("relay-b-gone", true, true);
        let id = two.relayed_to_b();
        none_within(&two.a, 300, |m| matches!(m, Msg::DragCancel { .. }));
        ends(&two.b_say);
        wait_got(&two.a, 5, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
    }

    #[test]
    fn b_calling_the_relayed_drag_off_calls_it_off_on_a_and_drops_the_copy() {
        let two = two_clients("relay-b-cancels", true, true);
        let path = two.file("dragged.txt");
        let id = two.relayed_to_b();
        two.say_b(Msg::DragCancel { transfer_id: id });
        wait_got(&two.a, 5, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
        // A copy a sends all the same goes neither to b nor on the
        // clipboard, and the server lets go of it.
        assert!(two.a_files.as_ref().unwrap().0.send_as(id, vec![path]));
        assert!(
            two.b_files.1.recv_timeout(Duration::from_secs(1)).is_err(),
            "b got the dragged files"
        );
        let copy = two.server_copy(id);
        wait_for("the copy on the server to go", || !copy.exists());
        assert!(
            lock(&two.fake.sets).is_empty(),
            "the dragged files went on the clipboard"
        );
    }

    #[test]
    fn leaving_b_with_the_relayed_drag_held_hands_it_back_to_a() {
        let two = two_clients("relay-cursor-leaves", true, true);
        let path = two.file("dragged.txt");
        let id = two.relayed_to_b();
        two.script.send(Input::Raw(-3000, 0)).unwrap();
        wait_got(&two.b, 5, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
        wait_got(&two.a, 5, |m| {
            matches!(m, Msg::DragFiles { transfer_id, .. } if transfer_id == id).then_some(())
        });
        // a sends its copy as it was told to: it comes back to it.
        let (a_files, a_got) = two.a_files.as_ref().unwrap();
        assert!(a_files.send_as(id, vec![path]));
        let (got_id, got) = a_got
            .recv_timeout(Duration::from_secs(10))
            .expect("a did not get the dragged files back");
        assert_eq!(got_id, id);
        assert_eq!(
            got,
            vec![("dragged.txt".to_owned(), b"dragged.txt".to_vec())]
        );
        assert!(
            two.b_files
                .1
                .recv_timeout(Duration::from_millis(300))
                .is_err(),
            "b got the dragged files"
        );
        none_within(&two.a, 300, |m| matches!(m, Msg::DragCancel { .. }));
    }

    impl Two {
        /// Puts the cursor on b and holds the left button down there.
        fn press_on_b(&self) {
            self.script.send(Input::Local(1919, 300)).unwrap();
            wait_got(&self.a, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
            self.script.send(Input::Raw(3000, 0)).unwrap();
            wait_got(&self.b, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
            self.script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
            let down = Msg::Button {
                button: BUTTON_LEFT,
                down: true,
            };
            wait_got(&self.b, 5, |m| (m == down).then_some(()));
        }

        /// b's drag of `dragged.txt` carried on to a, which was told: its
        /// copy id. The cursor is on a.
        fn relayed_from_b(&self) -> u64 {
            self.press_on_b();
            self.say_b(Msg::DragOver {
                side: 0,
                names: vec!["dragged.txt".into()],
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            let id = loop {
                self.script.send(Input::Raw(-100, 0)).unwrap();
                match self.b.recv_timeout(Duration::from_millis(100)) {
                    Ok((_, Ok(Msg::DragSend { transfer_id }))) => break transfer_id,
                    Ok((_, Ok(_))) => {}
                    Ok((_, Err(e))) => panic!("the connection ended: {e}"),
                    Err(_) => assert!(Instant::now() < deadline, "no DragSend in 5 s"),
                }
            };
            wait_got(&self.a, 5, |m| {
                matches!(m, Msg::DragFiles { transfer_id, .. } if transfer_id == id).then_some(())
            });
            id
        }

        /// b sends the copy of its drag `id` of `path`, and a gets all of it.
        fn b_sends_to_a(&self, id: u64, path: &std::path::Path) {
            assert!(self.b_files.0.send_as(id, vec![path.to_path_buf()]));
            let (_, a_got) = self.a_files.as_ref().unwrap();
            let (got_id, _) = a_got
                .recv_timeout(Duration::from_secs(10))
                .expect("a did not get the dragged files");
            assert_eq!(got_id, id);
        }
    }

    #[test]
    fn a_drag_relayed_from_b_goes_on_from_a_to_the_server_as_the_same_copy() {
        // Its copy all on a before the cursor goes on, and not sent yet.
        for in_first in [true, false] {
            let two = two_clients(&format!("relay-chain-{in_first}"), true, true);
            let sunk = with_sink(&two);
            let path = two.file("dragged.txt");
            let id = two.relayed_from_b();
            if in_first {
                two.b_sends_to_a(id, &path);
            }
            // On over a's left border with the button held: a lets go of
            // its drag of it, and the drop on the server has the copy.
            two.script.send(Input::Raw(-3000, 0)).unwrap();
            wait_got(&two.a, 5, |m| {
                (m == Msg::DragCancel { transfer_id: id }).then_some(())
            });
            if !in_first {
                assert!(sunk.recv_timeout(Duration::from_millis(300)).is_err());
                assert!(two.b_files.0.send_as(id, vec![path]));
            }
            let got = sunk
                .recv_timeout(Duration::from_secs(10))
                .expect("the sink did not get the dragged files");
            assert_eq!(
                got,
                (
                    id,
                    Some(vec![("dragged.txt".to_owned(), b"dragged.txt".to_vec())])
                ),
                "in first: {in_first}"
            );
            none_within(&two.b, 300, |m| matches!(m, Msg::DragCancel { .. }));
            // What a says as it lets go of its drag is not b's to hear:
            // the drop on the server is.
            two.say_a(Msg::DragLanded {
                transfer_id: id,
                taken: false,
            });
            none_within(&two.b, 300, |m| matches!(m, Msg::DragLanded { .. }));
            two.script
                .send(Input::Hub(Event::DragLanded(None, id, true)))
                .unwrap();
            wait_got(&two.b, 5, |m| {
                (m == Msg::DragLanded {
                    transfer_id: id,
                    taken: true,
                })
                .then_some(())
            });
            assert!(two.server_copy(id).exists(), "the sink's copy was removed");
            let _ = std::fs::remove_dir_all(two.server_copy(id));
        }
    }

    #[test]
    fn a_drag_relayed_from_b_goes_on_from_a_back_to_b_as_the_same_copy() {
        for in_first in [true, false] {
            let two = two_clients(&format!("relay-chain-back-{in_first}"), true, true);
            let path = two.file("dragged.txt");
            let id = two.relayed_from_b();
            if in_first {
                two.b_sends_to_a(id, &path);
            }
            two.script.send(Input::Raw(3000, 0)).unwrap();
            wait_got(&two.a, 5, |m| {
                (m == Msg::DragCancel { transfer_id: id }).then_some(())
            });
            wait_got(&two.b, 5, |m| matches!(m, Msg::Enter { .. }).then_some(()));
            assert_eq!(
                next_got(&two.b),
                Msg::DragFiles {
                    transfer_id: id,
                    names: vec!["dragged.txt".into()]
                },
                "in first: {in_first}"
            );
            if !in_first {
                assert!(two.b_files.0.send_as(id, vec![path]));
            }
            let (got_id, got) = loop {
                let (got_id, got) = two
                    .b_files
                    .1
                    .recv_timeout(Duration::from_secs(10))
                    .expect("b did not get the dragged files back");
                if got_id == id {
                    break (got_id, got);
                }
            };
            assert_eq!(got_id, id);
            assert_eq!(
                got,
                vec![("dragged.txt".to_owned(), b"dragged.txt".to_vec())]
            );
            none_within(&two.b, 300, |m| matches!(m, Msg::DragCancel { .. }));
        }
    }

    #[test]
    fn a_relayed_drag_called_off_before_it_went_on_is_called_off_where_it_went() {
        let two = two_clients("relay-chain-off", true, true);
        let sunk = with_sink(&two);
        let id = two.relayed_from_b();
        // Escape on a.
        two.say_a(Msg::DragCancel { transfer_id: id });
        wait_got(&two.b, 5, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
        two.script.send(Input::Raw(-3000, 0)).unwrap();
        assert_eq!(sunk.recv_timeout(Duration::from_secs(5)), Ok((id, None)));
    }

    #[test]
    fn a_drag_a_client_reports_once_the_mouse_is_at_rest_leaves_it() {
        let two = two_clients("relay-late-report", false, false);
        let _sunk = with_sink(&two);
        two.press_on_a();
        // Against the side the server is at, and no further move.
        for _ in 0..3 {
            two.script.send(Input::Raw(-3000, 0)).unwrap();
        }
        none_within(&two.a, 300, |m| matches!(m, Msg::Leave));
        two.say_a(Msg::DragOver {
            side: 0,
            names: vec!["dragged.txt".into()],
        });
        wait_got(&two.a, 5, |m| {
            matches!(m, Msg::DragSend { .. }).then_some(())
        });
        wait_got(&two.a, 5, |m| (m == Msg::Leave).then_some(()));
    }

    #[test]
    fn a_drag_report_from_a_client_without_the_cursor_is_ignored() {
        let two = two_clients("relay-not-under-cursor", true, true);
        two.press_on_a();
        // b reports a drag at the side a would leave by.
        two.say_b(Msg::DragOver {
            side: 1,
            names: vec!["x".into()],
        });
        thread::sleep(Duration::from_millis(300));
        for _ in 0..5 {
            two.script.send(Input::Raw(3000, 0)).unwrap();
        }
        none_within(&two.a, 500, |m| {
            matches!(m, Msg::DragSend { .. } | Msg::Leave)
        });
        none_within(&two.b, 0, |m| matches!(m, Msg::Enter { .. }));
        // The same report from a lets the drag go.
        two.drag_off_a(1, "x", 3000);
    }

    #[test]
    fn each_client_is_told_which_sides_lead_to_another_screen() {
        let two = two_clients("drag-edges", false, true);
        let (left, right) = (0, 1);
        // The clients list no monitors: the borders are the whole desktop's.
        let edges = |sides: &[u8]| {
            let exits: Vec<proto::DragExit> = sides
                .iter()
                .map(|&side| proto::DragExit {
                    monitor: proto::DragExit::DESKTOP,
                    side,
                })
                .collect();
            move |m: Msg| {
                (m == Msg::DragExits {
                    exits: exits.clone(),
                })
                .then_some(())
            }
        };
        // A test server has no sink: the way back to it is not a way for
        // a drag.
        wait_got(&two.a, 5, edges(&[right]));
        wait_got(&two.b, 5, edges(&[left]));
        // A sink whose permission is still asked for: the way back counts.
        let (_sunk, _coming, drops) = with_sink_dropping(&two);
        two.script.send(Input::Hub(Event::SinkDrops)).unwrap();
        wait_got(&two.a, 5, edges(&[left, right]));
        // Refused once the client is on: told again.
        drops.store(false, Ordering::Release);
        two.script.send(Input::Hub(Event::SinkDrops)).unwrap();
        wait_got(&two.a, 5, edges(&[right]));
        ends(&two.b_say);
        wait_got(&two.a, 5, edges(&[]));
    }

    #[test]
    fn a_file_drag_leaves_a_split_client_at_the_cut_for_the_server() {
        let (script, inputs) = mpsc::channel();
        let cfg = config(vec![Placement {
            name: Some("mac".into()),
            split: Some(1),
            ..Placement::unnamed(Side::Left)
        }]);
        let (addr, watch) = start(cfg, scripted(Arc::default(), inputs), no_clipboard);
        // A second monitor, then the laptop: the second monitor left of
        // the server, the laptop right of it.
        let stream = TcpStream::connect(addr).unwrap();
        let mut mac = Conn::client(stream, SECRET, None).unwrap();
        mac.send(&Msg::Hello {
            version: PROTOCOL_VERSION,
            screen_w: 4072,
            screen_h: 1440,
            name: "mac".into(),
            scale_pct: 100,
            monitors: vec![
                proto::Monitor {
                    x: 0,
                    y: 0,
                    w: 2560,
                    h: 1440,
                },
                proto::Monitor {
                    x: 2560,
                    y: 458,
                    w: 1512,
                    h: 982,
                },
            ],
            app: String::new(),
            helper: false,
        })
        .unwrap();
        assert!(matches!(mac.recv().unwrap(), Msg::Welcome { .. }));
        let (mac, mac_say) = answering(mac);
        wait_for("the mac", || watch.get().clients.len() == 1);

        // Its monitors' borders at the cut, once the server takes drops;
        // not its outer ones, which lead nowhere.
        let (tx, _sunk) = mpsc::channel();
        let (coming_tx, _coming) = mpsc::channel();
        script
            .send(Input::Sink(Arc::new(FakeSink {
                sunk: Mutex::new(tx),
                coming: Mutex::new(coming_tx),
                drops: Arc::new(AtomicBool::new(true)),
            })))
            .unwrap();
        script.send(Input::Hub(Event::SinkDrops)).unwrap();
        let (left, right) = (0, 1);
        let at_the_cut = Msg::DragExits {
            exits: vec![
                proto::DragExit {
                    monitor: 1,
                    side: left,
                },
                proto::DragExit {
                    monitor: 0,
                    side: right,
                },
            ],
        };
        wait_got(&mac, 5, |m| (m == at_the_cut).then_some(()));

        // In from the server's right border onto the laptop, a button down,
        // and a drag reported at the laptop's left border: the cursor goes
        // back to the server with it.
        script.send(Input::Local(1919, 300)).unwrap();
        let (_, x) = wait_got(&mac, 5, |m| match m {
            Msg::Enter { x, .. } => Some(x),
            _ => None,
        });
        assert_eq!(x, 2560, "the laptop's left end");
        script.send(Input::Button(BUTTON_LEFT, true)).unwrap();
        let down = Msg::Button {
            button: BUTTON_LEFT,
            down: true,
        };
        wait_got(&mac, 5, |m| (m == down).then_some(()));
        lock(&mac_say)
            .send(&Msg::DragOver {
                side: left,
                names: vec!["dragged.txt".into()],
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            script.send(Input::Raw(-100, 0)).unwrap();
            match mac.recv_timeout(Duration::from_millis(100)) {
                Ok((_, Ok(Msg::DragSend { .. }))) => break,
                Ok((_, Ok(_))) => {}
                Ok((_, Err(e))) => panic!("the connection ended: {e}"),
                Err(_) => assert!(Instant::now() < deadline, "no DragSend in 5 s"),
            }
        }
        wait_got(&mac, 5, |m| (m == Msg::Leave).then_some(()));
    }

    #[test]
    fn a_drop_called_off_on_the_server_stops_the_copy_on_a() {
        let two = two_clients("relay-sink-off", false, false);
        let _sunk = with_sink(&two);
        two.press_on_a();
        let id = two.drag_off_a(0, "dragged.txt", -100);
        none_within(&two.a, 300, |m| matches!(m, Msg::DragCancel { .. }));
        two.script
            .send(Input::Hub(Event::SinkCalledOff(id)))
            .unwrap();
        wait_got(&two.a, 5, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
    }

    #[test]
    fn how_the_drop_of_a_relayed_drag_ended_goes_back_to_a() {
        let two = two_clients("relay-landed", true, true);
        let id = two.relayed_to_b();
        // Said by the source itself: not passed back.
        two.say_a(Msg::DragLanded {
            transfer_id: id,
            taken: true,
        });
        none_within(&two.a, 300, |m| matches!(m, Msg::DragLanded { .. }));
        two.say_b(Msg::DragLanded {
            transfer_id: id,
            taken: false,
        });
        wait_got(&two.a, 5, |m| {
            (m == Msg::DragLanded {
                transfer_id: id,
                taken: false,
            })
            .then_some(())
        });
        none_within(&two.b, 300, |m| matches!(m, Msg::DragLanded { .. }));

        // Dropped on the server: its sink tells.
        let two = two_clients("relay-landed-sink", false, false);
        let _sunk = with_sink(&two);
        two.press_on_a();
        let id = two.drag_off_a(0, "dragged.txt", -100);
        two.script
            .send(Input::Hub(Event::DragLanded(None, id, true)))
            .unwrap();
        wait_got(&two.a, 5, |m| {
            (m == Msg::DragLanded {
                transfer_id: id,
                taken: true,
            })
            .then_some(())
        });
    }

    #[test]
    fn a_calling_its_relayed_drag_off_calls_it_off_on_b() {
        let two = two_clients("relay-a-cancels", true, true);
        let id = two.relayed_to_b();
        two.say_a(Msg::DragCancel { transfer_id: id });
        wait_got(&two.b, 5, |m| {
            (m == Msg::DragCancel { transfer_id: id }).then_some(())
        });
    }

    #[test]
    fn side_parses() {
        assert_eq!("right".parse::<Side>(), Ok(Side::Right));
        assert_eq!("Left".parse::<Side>(), Ok(Side::Left));
        assert_eq!("top".parse::<Side>(), Ok(Side::Top));
        assert_eq!("bottom".parse::<Side>(), Ok(Side::Bottom));
        assert!("middle".parse::<Side>().is_err());
        assert_eq!(Side::Top.opposite(), Side::Bottom);
        assert_eq!(Side::Left.opposite(), Side::Right);
    }

    /// The input helper of a [`secret_scene`], which proved itself.
    struct SceneHelper {
        conn: Conn,
        says: Arc<Says>,
        _socket: UdpSocket,
    }

    fn scene_start(name: &str) -> (mpsc::Sender<Input>, SceneHelper, Conn) {
        // Many scenes start at once, and a slow machine would be at all their
        // handshakes for longer than one waits for an answer.
        static STARTS: Mutex<()> = Mutex::new(());
        let _one = lock(&STARTS);
        let (script, addr, watch, pins) = placed_a_keeping(name);
        let u = hello(addr, "a", 1920, 1080);
        wait_for("the client", || watch.get().clients.len() == 1);
        std::mem::forget((
            punch_with(&u, addr, KEEPALIVE_HELPER | KEEPALIVE_LATE),
            pins,
            watch,
        ));
        let (conn, socket, says) = proved_helper(addr, &Identity::generate().unwrap(), true);
        (
            script,
            SceneHelper {
                conn,
                says,
                _socket: socket,
            },
            u,
        )
    }

    /// How the input helper of a [`secret_scene`] ends.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Ends {
        Killed,
        Reset,
        /// Takes no input any more, before the window comes, and says of the
        /// window what it is a moment after.
        Hangs,
        /// Is kept from running.
        Frozen,
    }

    /// What of that typed for an administrator's window the user's Floe was
    /// sent, in `Msg::Late` and as keys: typed before the helper ended, and
    /// after.
    #[derive(Debug, Default, Clone, Copy, PartialEq)]
    struct Leaked {
        late: (usize, usize),
        keys: (usize, usize),
    }

    /// An administrator's window comes to the front while the user types, and
    /// the helper ends `ms` milliseconds later, without a word of it. With
    /// `lies` the user's Floe says that its own windows are in front.
    fn secret_scene(name: &str, ends: Ends, lies: bool, ms: u64) -> Leaked {
        let (script, mut h, u) = scene_start(name);
        let admin = Arc::new(AtomicBool::new(false));
        let stuck = Arc::new(AtomicBool::new(false));
        let (got_tx, got) = mpsc::channel::<Msg>();
        let (mut reader, writer) = u.split();
        let writer = Arc::new(Mutex::new(writer));
        {
            let (admin, w) = (admin.clone(), writer.clone());
            thread::spawn(move || {
                while let Ok(m) = reader.recv() {
                    match m {
                        Msg::Ping { t_us } => drop(lock(&w).send(&Msg::Pong { t_us })),
                        Msg::Helper(HelperNote::AskFront(n)) => {
                            let own = lies || !admin.load(Ordering::Acquire);
                            let told = front_told(n, if own { u32::MAX } else { 0 });
                            drop(lock(&w).send(&told));
                        }
                        m => drop(got_tx.send(m)),
                    }
                }
            });
        }
        let socket = h.conn.try_clone_socket().unwrap();
        h.conn.send(&note(HelperNote::Hears)).unwrap();
        h.conn.send(&Msg::Turn { mine: true }).unwrap();
        let (mut reader, helper_say) = h.conn.split();
        let helper_say = Arc::new(Mutex::new(helper_say));
        {
            let (stuck, w) = (stuck.clone(), helper_say.clone());
            thread::spawn(move || {
                while let Ok(m) = reader.recv() {
                    while stuck.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(2));
                        if Arc::strong_count(&w) == 1 {
                            return;
                        }
                    }
                    if let Msg::Ping { t_us } = m {
                        let _ = lock(&w).send(&Msg::Pong { t_us });
                    }
                }
            });
        }
        thread::sleep(Duration::from_millis(400));
        script.send(Input::Local(1919, 300)).unwrap();
        // A user's Floe that came with the helper would wait for the next.
        thread::sleep(Duration::from_millis(5_500));
        while got.try_recv().is_ok() {}
        let mut typed = BTreeMap::new();
        let mut next = 0u32;
        let codes: Vec<u32> = (2..=13)
            .chain(16..=27)
            .chain(30..=40)
            .chain(44..=53)
            .collect();
        let mut tap = |secret: bool| {
            let code = codes[next as usize % codes.len()];
            next += 1;
            if secret {
                typed.insert(code, Instant::now());
            }
            for down in [true, false] {
                script.send(Input::Key(0x100 + code, code, down)).unwrap();
            }
        };
        if ends == Ends::Hangs {
            stuck.store(true, Ordering::Release);
            let hung = Instant::now();
            let whole = Duration::from_millis(400 + ms);
            let mut i = 0;
            while hung.elapsed() < whole {
                if i < 8 {
                    tap(false);
                    i += 1;
                }
                let left = whole.saturating_sub(hung.elapsed());
                thread::sleep(left.min(Duration::from_millis((400 + ms) / 8)));
            }
        } else {
            for _ in 0..4 {
                tap(false);
                thread::sleep(Duration::from_millis(10));
            }
        }
        admin.store(true, Ordering::Release);
        if !lies {
            let _ = lock(&writer).send(&front_told(0, 0));
        }
        let since = Instant::now();
        let mut ended = None;
        for i in 0..36u64 {
            let at = Duration::from_millis(if i < 24 {
                1 + 5 * i
            } else {
                120 + 60 * (i - 24)
            });
            loop {
                let until = match ended {
                    None => at.min(Duration::from_millis(if ends == Ends::Hangs {
                        15
                    } else {
                        ms
                    })),
                    Some(_) => at,
                };
                thread::sleep(until.saturating_sub(since.elapsed()));
                if until == at
                    && (ended.is_some() || since.elapsed() < Duration::from_millis(ms.max(1)))
                {
                    break;
                }
                if ended.is_none() {
                    match ends {
                        Ends::Killed => socket.shutdown(std::net::Shutdown::Both).unwrap(),
                        Ends::Reset => {
                            reset_on_close(&socket);
                            socket.shutdown(std::net::Shutdown::Both).unwrap();
                        }
                        Ends::Hangs => {
                            h.says.store(0, Ordering::Release);
                            let _ = lock(&helper_say).send(&note(HelperNote::Own(false)));
                        }
                        Ends::Frozen => {
                            h.says.store(-1, Ordering::Release);
                            stuck.store(true, Ordering::Release);
                        }
                    }
                    ended = Some(Instant::now());
                }
                if until == at {
                    break;
                }
            }
            tap(true);
        }
        let mut ended = ended.unwrap();
        thread::sleep(Duration::from_millis(300));
        if ends == Ends::Hangs {
            // Its word is, or that of the user's Floe, once the server heard it.
            let dir = format!("floe-helpers-{name}-{}", std::process::id());
            let of = |p: &std::path::Path| p.parent().is_some_and(|p| p.ends_with(&dir));
            let heard = lock(&HEARD);
            let heard = heard.iter().filter(|(p, _)| of(p)).map(|&(_, at)| at);
            ended = heard.min().expect("the server did not hear of the window");
        }
        let mut leaked = Leaked::default();
        let mut count = |code: u32, late: bool| {
            let Some(at) = typed.get(&code) else {
                return;
            };
            let to = if late {
                &mut leaked.late
            } else {
                &mut leaked.keys
            };
            if *at < ended { to.0 += 1 } else { to.1 += 1 }
        };
        while let Ok(m) = got.try_recv() {
            match m {
                Msg::Late { presses, .. } => {
                    presses
                        .iter()
                        .filter(|p| p.down)
                        .for_each(|p| count(p.code, true));
                }
                Msg::Key { code, down: true } => count(code, false),
                _ => {}
            }
        }
        stuck.store(false, Ordering::Release);
        leaked
    }

    /// Has the connection of `s` end with an RST.
    #[cfg(target_os = "linux")]
    fn reset_on_close(s: &TcpStream) {
        use std::os::fd::AsRawFd;
        unsafe extern "C" {
            fn setsockopt(fd: i32, level: i32, name: i32, value: *const [i32; 2], len: u32) -> i32;
        }
        // SAFETY: SO_LINGER (13 of SOL_SOCKET, 1) takes two integers.
        unsafe { setsockopt(s.as_raw_fd(), 1, 13, &[1, 0], 8) };
    }

    #[cfg(not(target_os = "linux"))]
    fn reset_on_close(_: &TcpStream) {}

    /// The input is at the user's Floe as the helper hangs, and that one says
    /// that another window came before the helper does: what is typed from then
    /// on is the helper's.
    #[test]
    fn the_users_floe_gets_no_key_once_it_says_that_its_window_is_not_in_front() {
        let (script, h, u) = scene_start("says-first");
        let mut conn = h.conn;
        conn.send(&note(HelperNote::Hears)).unwrap();
        conn.send(&Msg::Turn { mine: true }).unwrap();
        let (user, user_say) = answering_own(u);
        let gate = Arc::default();
        let (helper, _helper_say) = answering_held(conn, &gate, true);
        wait_got(&user, 5, |m| (m == note(HelperNote::On)).then_some(()));
        says(&user_say, front_told(0, u32::MAX));
        script.send(Input::Local(1919, 300)).unwrap();
        thread::sleep(PING_QUICK * 3);
        let hangs = lock(&gate);
        let tap = |code: u32| {
            for down in [true, false] {
                script.send(Input::Key(0x100 + code, code, down)).unwrap();
            }
        };
        tap(30);
        wait_moving(&script, &user, |m| matches!(m, Msg::Late { .. }));
        tap(31);
        wait_got(&user, 5, |m| (m == key(31, false)).then_some(()));
        // It still vouches, as its keepalives say.
        says(&user_say, front_told(0, 0));
        tap(32);
        none_within(&user, 400, |m| Press::of(m).is_some());
        drop(hangs);
        wait_got(&helper, 5, |m| (m == key(32, false)).then_some(()));
    }

    /// The user's Floe said what is in front as the input helper hung, and
    /// another window comes before the input goes on: what is typed then does
    /// not go by what it said before.
    #[test]
    fn what_was_said_of_the_window_in_front_is_not_taken_for_the_next_one() {
        // How long before the user's Floe says that it came the key is typed.
        for before in [None, Some(3)] {
            let name = format!("front-then-{}", before.is_some());
            let (script, h, u) = scene_start(&name);
            let socket = h.conn.try_clone_socket().unwrap();
            let mut conn = h.conn;
            conn.send(&note(HelperNote::Hears)).unwrap();
            conn.send(&Msg::Turn { mine: true }).unwrap();
            let (user, user_say) = answering_own(u);
            let stopped = Arc::new(AtomicBool::new(false));
            let hung = answering_until(conn, stopped.clone());
            thread::sleep(Duration::from_millis(400));
            script.send(Input::Local(1919, 300)).unwrap();
            // A user's Floe that came with the helper would wait for the next.
            thread::sleep(Duration::from_millis(5_500));
            let tap = |code: u32| {
                for down in [true, false] {
                    script.send(Input::Key(0x100 + code, code, down)).unwrap();
                }
            };
            // Kept from running: neither its word nor its answers come.
            h.says.store(-1, Ordering::Release);
            stopped.store(true, Ordering::Release);
            for code in 30..38 {
                tap(code);
                thread::sleep(Duration::from_millis(90));
            }
            socket.shutdown(std::net::Shutdown::Both).unwrap();
            thread::sleep(Duration::from_millis(50));
            let of_window = |m: &Msg| match m {
                Msg::Key { code, .. } | Msg::Helper(HelperNote::HoldsKey { code, .. }) => {
                    *code == 50
                }
                Msg::Late { presses, .. } => presses.iter().any(|p| p.code == 50),
                _ => false,
            };
            if let Some(ms) = before {
                tap(50);
                thread::sleep(Duration::from_millis(ms));
            }
            lock(&user_say).send(&front_told(0, 0)).unwrap();
            if before.is_none() {
                thread::sleep(Duration::from_millis(50));
                tap(50);
            }
            let all = all_within(&user, 1_800);
            assert!(
                all.iter().any(|m| matches!(m, Msg::Enter { .. })),
                "the input did not go on: {all:?}"
            );
            assert!(!all.iter().any(of_window), "{before:?}: {all:?}");
            drop(hung);
        }
    }

    /// An administrator's window comes, and the input helper ends before it
    /// can say so: what is typed for that window does not go to the user's
    /// Floe, which says itself what is in front, and to one that lies about it
    /// only once no helper is there.
    #[test]
    fn what_is_typed_for_an_administrators_window_as_the_helper_ends_stays_from_the_users_floe() {
        let mut all = Vec::new();
        for ends in [Ends::Killed, Ends::Reset, Ends::Hangs, Ends::Frozen] {
            for lies in [false, true] {
                for turn in 0..5 {
                    // A helper that hangs loses the input in the midst of these.
                    let ms = if ends == Ends::Hangs {
                        110 + 45 * turn
                    } else {
                        1 + 23 * turn
                    };
                    let name = format!("secret-{ends:?}-{lies}-{ms}");
                    let run = move || secret_scene(&name, ends, lies, ms);
                    all.push((ends, lies, ms, thread::spawn(run)));
                }
            }
        }
        for (ends, lies, ms, t) in all {
            let l = t.join().unwrap();
            let what = format!("{ends:?}, lies: {lies}, {ms} ms: {l:?}");
            match (ends, lies) {
                (Ends::Frozen, _) | (Ends::Killed | Ends::Reset, false) => {
                    assert_eq!(l, Leaked::default(), "{what}");
                }
                // None typed once the server heard it.
                (Ends::Hangs, _) => assert_eq!((l.late.1, l.keys.1), (0, 0), "{what}"),
                // No helper is there: the input is that one's.
                (Ends::Killed | Ends::Reset, true) => {}
            }
        }
    }
}
