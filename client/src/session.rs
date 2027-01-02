//! The connection to the server: handshake, `Hello` / `Welcome`, the control
//! messages and the motion datagrams, the clipboard, and reconnecting.
//! Platform independent; the injector behind [`InjectorHandle`] does the
//! platform part.

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use clip::Formats;
use clip::files::{Finished, Reason};
use dnd::sink::{Beginner, Drag, DragCtl};
use proto::repeat::Repeats;
use proto::status::{Failure, Rate, Status};
use proto::{
    ClipJoiner, ClipSender, Conn, ConnWriter, HelperNote, InputAcks, InputReader, Motion,
    MotionReceiver, MotionSender, Msg, PROTOCOL_VERSION, ProtoError, Waiting,
};

use crate::cliplink::{ClipLink, Offered};
use crate::dial::{Dialer, Server};
use crate::drag::{self, DragCount, DragHost};
use crate::drag_out::{self, Busy, DragOut, Pointer};
use crate::inject::{
    Cmd, CmdSender, DirectMotion, Order, Pos, Screen, lock_order, queue_commands, queue_motions,
};
use crate::late::{self, Step};
use crate::{ClientConfig, ClientError};
use proto::sock::PrivateClone;

/// Longest wait for the handshake and the `Welcome` reply.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const RECONNECT_DELAY: Duration = Duration::from_secs(2);
/// How often the punch (a motion datagram at 0, 0) goes to the server, so it
/// learns, and NATs and firewalls keep open, the address motion is sent back to.
/// The first one goes right after `Welcome`.
const KEEPALIVE_EVERY: Duration = Duration::from_secs(2);
/// The waits after the first ones, in ms: until one gets there the server may
/// not know where motion goes, nor what this client takes.
const KEEPALIVE_FIRST: [u64; 5] = [20, 50, 100, 250, 500];
const MOTION_POLL: Duration = Duration::from_millis(500);
/// How long the motion thread waits while the pointer moves on this screen.
/// Waking every millisecond keeps the processor out of its deepest idle state
/// between motions: leaving that state took 0.66 ms on a measured client, and
/// at a 125 Hz mouse, where motions come 8 ms apart, every motion paid it.
const MOTION_POLL_MOVING: Duration = Duration::from_millis(1);
/// How long after the last motion the motion thread keeps waking that often.
const MOVING_FOR: Duration = Duration::from_secs(1);
const STATS_EVERY: Duration = Duration::from_secs(1);
/// How often the main loop looks for a quit request.
const QUIT_POLL: Duration = Duration::from_millis(100);
/// The server pings every second; when nothing at all comes from it for this
/// long (a stopped or vanished server, a dead link), the connection ends and
/// the client connects again.
const SERVER_SILENCE: Duration = Duration::from_secs(5);
/// The same while the server is still heard in datagrams: it is there, and
/// what was lost on the way holds its TCP up. As long as the server waits for
/// a client.
const SERVER_HELD_UP: Duration = Duration::from_secs(12);
/// Longest a write to the server may block: longer, and it stopped reading.
const WRITE_TIMEOUT: Duration = SERVER_SILENCE;
/// How often a connected client asks whether it is still its turn ([`Turn`]).
const TURN_POLL: Duration = Duration::from_millis(200);
/// [`QUIT_POLL`] and [`TURN_POLL`] where the turn changes
/// ([`Turn::changes`]) and no event tells of it: a Windows client's Floe
/// and its input helper hand the turn to each other within a few of these.
/// Elsewhere waking this often would only keep the processor from resting.
const TAKING_TURNS_POLL: Duration = Duration::from_millis(25);
/// How long a connection stays up after its turn ended, for the side whose
/// turn it is to connect in its place: the server then hands the cursor
/// over instead of bringing it home. A side that stays connected off its
/// turn ([`Turn::stays`]) does not let go: it says the turn is not its own
/// (`Msg::Turn`), and the server sends the input to the other side's
/// connection, which stays up too.
pub(crate) const TURN_GRACE: Duration = Duration::from_secs(3);
/// How long a new screen layout must hold before the client connects again
/// to send it. A monitor that sleeps drops off and comes back every half
/// minute or so, and a Windows client then reads its native resolution for a
/// second or two before the user's comes back; the input that wakes it does
/// so too. Connecting again for each put the client out of reach for a few
/// seconds and sent the cursor on it back to the server.
const SCREEN_SETTLE: Duration = Duration::from_secs(5);
/// How long it waits at most, from the change on, for the button held here and
/// the drag of files on its way: the end of the connection lets go of the one
/// and calls off the other. The server may never tell of its end.
const SCREEN_WAITS: Duration = Duration::from_secs(300);

/// Whether this side is to be connected now: on a Windows client whose
/// input helper runs, the user's client and the helper take turns
/// (see `turn`).
pub(crate) trait Turn: Send + Sync {
    fn mine(&self) -> bool;

    /// Whether this side stays connected while it is not its turn: the
    /// other side, which takes the turn, is connected too, and the turn
    /// goes from one connection to the other without either connecting
    /// again.
    fn stays(&self) -> bool {
        false
    }

    /// While the server has the input helper take all of the client's input
    /// (`proto::HelperNote`): whether this side can inject where the input
    /// goes, the user's Floe for a drag of files that comes to it.
    fn mine_helped(&self) -> bool {
        self.mine()
    }

    /// Since when only the user's own windows are in front: `None` with an
    /// administrator's, none, or one not known. [`Event::Look`] comes as it
    /// changes.
    fn own_front(&self) -> Option<Instant> {
        None
    }

    /// How often another window, or another desktop, came to the front,
    /// whosever: [`Event::Look`] comes as it does.
    fn front_changes(&self) -> u32 {
        0
    }

    /// The input helper: whether the input goes to what is the user's own
    /// now (the user's desktop, with no window above the user's integrity
    /// level in front or under the cursor), and whether that desktop had it
    /// all the while since this was asked last. `watched`: the cursor is on
    /// this client, and nothing is gone by that is long known. `None` for a
    /// side that does not say. The server sends the user's Floe what is typed only while a
    /// helper it knows says so (`proto::HelperNote::Own`).
    fn own(&self, _watched: bool) -> Option<(bool, bool)> {
        None
    }

    /// Whether a mouse button is down on the desktop of this side, whoever
    /// holds it. Asked while the input helper takes the input: the buttons go
    /// to that one then, and the server tells this side of none.
    fn button_held(&self) -> bool {
        false
    }

    /// Whether the turn may change: then the client asks for it, and looks
    /// for a quit request, every [`TAKING_TURNS_POLL`].
    fn changes(&self) -> bool {
        true
    }

    /// Whether [`Event::Look`] comes as [`Turn::mine_helped`] and
    /// [`Turn::stays`] change, and none did of late: while the turn hangs on
    /// these alone, asking every [`QUIT_POLL`] is then enough.
    fn quiet(&self) -> bool {
        false
    }
}

/// Always this side's turn: a client alone on its desktop.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) struct Always;

impl Turn for Always {
    fn mine(&self) -> bool {
        true
    }

    fn changes(&self) -> bool {
        false
    }
}

/// How often the main loop looks for a quit request, and how often a
/// connected client asks whether it is still its turn: see
/// [`TAKING_TURNS_POLL`]. Asked anew at each wait: the turn of a user's
/// client may change only while the input helper's service runs. `told`: an
/// event comes with all that this wait is for (see [`Turn::quiet`]).
fn polls(mode: &Mode, told: bool) -> (Duration, Duration) {
    if mode.turn.changes() && told && mode.turn.quiet() {
        (QUIT_POLL, Duration::ZERO)
    } else if mode.turn.changes() {
        (TAKING_TURNS_POLL, TAKING_TURNS_POLL)
    } else {
        (QUIT_POLL, TURN_POLL)
    }
}

/// How [`serve_with`] takes turns, and whether files are dragged.
pub(crate) struct Mode<'a> {
    pub turn: &'a dyn Turn,
    /// See [`TURN_GRACE`].
    pub grace: Duration,
    /// Files dragged to and from the server; off for the input helper.
    pub drags: bool,
    /// This is the input helper (`Msg::Hello`).
    pub helper: bool,
    /// The input helper's key, which it proves to the server that it is the
    /// helper with (`proto::HelperNote::Proof`).
    pub proof: Option<Arc<crate::HelperKey>>,
    /// Whether this session is used from another computer now (see
    /// `proto::remote`): then the client lets go of the server at once and
    /// stays off it until that ends, so the server's input does not reach
    /// a session someone else is looking at.
    pub remote: &'a dyn Fn() -> bool,
}

/// What the main loop waits for.
#[derive(Debug)]
pub(crate) enum Event {
    /// The injector has a (new) screen layout.
    Screen(Screen),
    /// The injector stopped and cannot inject any more.
    InjectorFailed(String),
    /// Connection number `id` ended.
    ConnEnded { id: u64, reason: String },
    /// Something the main loop otherwise looks for now and then may have
    /// changed: it looks at once.
    #[cfg_attr(not(windows), allow(dead_code))]
    Look,
    /// Ends `serve`; used by tests.
    #[cfg_attr(not(test), allow(dead_code))]
    Stop,
}

/// The running injector, seen from the connection side.
pub(crate) struct InjectorHandle {
    pub cmds: CmdSender,
    /// Injects motion on the motion thread, where the injector can.
    pub direct: Option<Arc<dyn DirectMotion>>,
    /// The desktop clipboard, when the session has access to it; each
    /// connection in turn shares it with the server.
    pub clip: Option<Arc<ClipLink>>,
}

fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

/// The log line of a new connection; the server said it runs `app`.
fn connected_line(
    server: &str,
    session: u64,
    app: &str,
    cipher: proto::Cipher,
    (w, h): (u32, u32),
) -> String {
    format!(
        "connected to {server} (session {session:016x}, Floe {}, {cipher}), sent screen {w}x{h}",
        clip::said(app)
    )
}

/// Waits for the injector's first screen layout, which takes as long as no
/// monitor is on; `None` after a quit request in `status`.
pub(crate) fn wait_screen(
    events: &Receiver<Event>,
    status: &Status,
) -> Result<Option<Screen>, ClientError> {
    loop {
        match events.recv_timeout(QUIT_POLL) {
            Ok(Event::Screen(s)) => return Ok(Some(s)),
            Ok(Event::InjectorFailed(r)) => return Err(ClientError::Injector(r)),
            Err(RecvTimeoutError::Timeout) if status.quit_requested() => {
                log("quit");
                return Ok(None);
            }
            Err(RecvTimeoutError::Timeout) | Ok(Event::ConnEnded { .. } | Event::Look) => {}
            Ok(Event::Stop) | Err(RecvTimeoutError::Disconnected) => {
                return Err(ClientError::Injector("stopped".into()));
            }
        }
    }
}

/// Connects, serves and reconnects until the injector fails, `Event::Stop` or
/// a quit request in `status`. Windows takes turns ([`serve_with`]).
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn serve(
    cfg: &ClientConfig,
    screen: Screen,
    inj: &InjectorHandle,
    status: &Status,
    events_tx: &Sender<Event>,
    events: &Receiver<Event>,
) -> Result<(), ClientError> {
    // Tests do not look at the session they run in.
    let remote: &dyn Fn() -> bool = if cfg!(test) {
        &|| false
    } else {
        &crate::remote_session
    };
    let mode = Mode {
        turn: &Always,
        grace: TURN_GRACE,
        drags: true,
        helper: false,
        proof: None,
        remote,
    };
    serve_with(cfg, screen, inj, status, events_tx, events, &mode)
}

/// Notes of a server's key taken on first use, each written on a thread of
/// its own, with the file of keys it goes to: a synced write can take
/// seconds on a busy disk, longer than the server waits for `Hello`.
/// [`noted`] waits for them before a connection looks up the key to expect,
/// and as the client ends, so no connection takes a key without the one
/// noted before it.
type Noting = Vec<(std::path::PathBuf, JoinHandle<()>)>;
static NOTING: Mutex<Noting> = Mutex::new(Vec::new());

fn lock_noting() -> std::sync::MutexGuard<'static, Noting> {
    NOTING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Waits for the notes of keys still being written to the file of `trust`.
fn noted(trust: &proto::Trust) {
    let proto::Trust::FirstUse(path) = trust else {
        return;
    };
    let writing: Vec<JoinHandle<()>> = {
        let mut noting = lock_noting();
        let (mine, others) = std::mem::take(&mut *noting)
            .into_iter()
            .partition(|(p, _)| p == path);
        *noting = others;
        mine.into_iter().map(|(_, t)| t).collect()
    };
    for t in writing {
        let _ = t.join();
    }
}

/// Notes `key` as the server of `secret` (see [`proto::Trust::remember`]).
fn note_key(trust: &proto::Trust, secret: &str, key: proto::Fingerprint) {
    #[cfg(test)]
    tests::held_note(trust);
    match trust.remember(secret, key) {
        Ok(()) => log(format!(
            "took the server's key {key} on first use; only it is taken from now on"
        )),
        Err(e) => log(format!("cannot note the server's key {key}: {e}")),
    }
}

/// Whether this session is used from another computer now
/// ([`Mode::remote`]); `status` shows it and the log says when it changes.
fn away(mode: &Mode, status: &Status) -> bool {
    let away = (mode.remote)();
    if away != status.remote_session() {
        status.set_remote_session(away);
        log(if away {
            "this session is a remote session (remote desktop, screen sharing, or a display \
             forwarded from another computer): staying off the server until it ends"
        } else {
            "the remote session ended: connecting to the server again"
        });
    }
    away
}

/// Whether this side is to be connected now: its turn, or one it stays
/// connected for off its turn ([`Turn::stays`]), and the session not used
/// from another computer.
fn on_turn(mode: &Mode, status: &Status) -> bool {
    !away(mode, status) && (mode.turn.mine() || mode.turn.stays())
}

/// [`serve`], connected only on this side's turn (`mode`).
pub(crate) fn serve_with(
    cfg: &ClientConfig,
    screen: Screen,
    inj: &InjectorHandle,
    status: &Status,
    events_tx: &Sender<Event>,
    events: &Receiver<Event>,
    mode: &Mode,
) -> Result<(), ClientError> {
    let r = serve_turns(cfg, screen, inj, status, events_tx, events, mode);
    noted(&cfg.trust);
    r
}

fn serve_turns(
    cfg: &ClientConfig,
    mut screen: Screen,
    inj: &InjectorHandle,
    status: &Status,
    events_tx: &Sender<Event>,
    events: &Receiver<Event>,
    mode: &Mode,
) -> Result<(), ClientError> {
    log(format!("screen {screen}"));
    let server = cfg.server.to_string();
    let sink = Beginner::start(Arc::new(Mutex::new(if mode.drags {
        drag::open_sink(&inj.cmds)
    } else {
        Box::new(drag::NoSink)
    })))?;
    let mut id = 0;
    let mut failures = Repeats::new();
    let mut dialer = Dialer::default();
    loop {
        if status.quit_requested() {
            log("quit");
            return Ok(());
        }
        // Set when it is not this side's turn: then it connects as soon as
        // the turn comes, not after the reconnect delay.
        let mut waited = false;
        // The input helper's connection was lost (see [`Cmd::Lost`]).
        let mut lost = false;
        // Not this side's turn: no connection until it is.
        let opened = on_turn(mode, status).then(|| {
            id += 1;
            let reached = dialer.connect(&cfg.server, &|| status.quit_requested())?;
            Connection::open(cfg, reached, &screen, inj, &sink, events_tx, id, mode)
        });
        match opened {
            None => waited = true,
            // Given up for it.
            Some(Err(_)) if status.quit_requested() => {}
            Some(Ok(conn)) => {
                failures.over();
                dialer.answered();
                status.set_connected(&server);
                status.clear_mismatch(&server);
                status.set_peer_apps(vec![(server.clone(), conn.server_app.clone())]);
                let since = Instant::now();
                let r = wait_conn(&conn, id, &mut screen, status, events, mode);
                let quit = status.quit_requested();
                lost = mode.helper
                    && !quit
                    && matches!(&r, Wait::Ended(Some(why)) if why != SAID_BYE
                        && (why != CLOSED || conn.helped.heard().lost(Instant::now())));
                let reason = conn.end(quit, lost);
                // One that is lost again and again waits like any other.
                lost &= since.elapsed() >= RECONNECT_DELAY;
                match r {
                    Wait::Ended(why) => log(format!("disconnected: {}", why.unwrap_or(reason))),
                    Wait::ScreenChanged => {
                        log("disconnected: screen changed");
                        waited = true;
                    }
                    Wait::Yielded => {
                        log("disconnected: its turn ended");
                        waited = true;
                    }
                    Wait::Remote => {
                        log("disconnected: the session is a remote session");
                        waited = true;
                    }
                    Wait::Exit(r) => return r,
                }
                status.set_connecting(&server);
            }
            Some(Err(e)) => {
                if mode.helper {
                    // Nobody says what of it the user's Floe has.
                    let _ = inj.cmds.send(Cmd::Disconnected);
                }
                let line = format!("connecting to {}: {e}", cfg.server);
                if let Some(line) = failures.say(&line, Instant::now()) {
                    log(line);
                }
                let shown = proto::status::cannot_connect(&server, &e);
                status.set_failed(failure_of(&e), &shown);
                match e {
                    ClientError::Proto(ProtoError::VersionMismatch { theirs, .. }) => {
                        status.set_mismatch(&server, theirs)
                    }
                    _ => status.clear_mismatch(&server),
                }
            }
        }
        let delay = if lost {
            Duration::ZERO
        } else {
            RECONNECT_DELAY
        };
        let until = Instant::now() + delay;
        loop {
            // Without a connection the windows have no say in the turn.
            let (quit_poll, _) = polls(mode, true);
            let left = until.saturating_duration_since(Instant::now());
            let wait = if waited {
                quit_poll
            } else {
                left.min(quit_poll)
            };
            let event = match events.recv_timeout(wait) {
                Ok(Event::Look) => Err(RecvTimeoutError::Timeout),
                e => e,
            };
            match event {
                Err(RecvTimeoutError::Timeout) if status.quit_requested() => {
                    log("quit");
                    return Ok(());
                }
                Err(RecvTimeoutError::Timeout) if !on_turn(mode, status) => waited = true,
                Err(RecvTimeoutError::Timeout) if waited || left.is_zero() => break,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
                Ok(Event::Screen(s)) => {
                    log(format!("screen changed to {s}"));
                    screen = s;
                }
                Ok(Event::InjectorFailed(r)) => return Err(ClientError::Injector(r)),
                Ok(Event::Stop) => return Ok(()),
                Ok(Event::ConnEnded { .. } | Event::Look) => {}
            }
        }
    }
}

/// What kind of failure `e`, met connecting, is: one the windows can say
/// in the user's language, or [`Failure::Other`].
fn failure_of(e: &ClientError) -> Failure {
    let io = match e {
        ClientError::Io(e) | ClientError::Proto(ProtoError::Io(e)) => e,
        ClientError::Proto(ProtoError::SecretMismatch) => return Failure::SecretMismatch,
        ClientError::Proto(ProtoError::BadMagic) => return Failure::NotFloe,
        ClientError::Proto(ProtoError::ServerChanged { .. }) => return Failure::ServerChanged,
        _ => return Failure::Other,
    };
    match io.kind() {
        io::ErrorKind::ConnectionRefused => Failure::Refused,
        // A read past its timeout is WouldBlock on Unix.
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Failure::TimedOut,
        io::ErrorKind::HostUnreachable
        | io::ErrorKind::NetworkUnreachable
        | io::ErrorKind::NetworkDown
        | io::ErrorKind::AddrNotAvailable => Failure::Unreachable,
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::UnexpectedEof => Failure::Closed,
        _ => Failure::Other,
    }
}

/// How long after it connected the user's Floe says that it has the turn, which
/// the server takes it to have anyway: the helper may have said so before, as
/// it does after a sign-in, and who said so last gets the input. Only where the
/// helper does not take all of the input, which the server says at once, as
/// without UDP to it: nothing changes hands then.
const TURN_SAID_AFTER: Duration = Duration::from_secs(1);

/// Why a connection ended whose server let go of the client.
const SAID_BYE: &str = "server said Bye";

/// Why one ended that the server's system closed in order, as it does for a
/// server that ended without a word. One that broke off instead may have
/// done so for this connection alone, however lately the server was heard:
/// the user's Floe may still have its own.
const CLOSED: &str = "server closed the connection";

enum Wait {
    /// The connection ended; `Some` overrides the reason the threads saw.
    Ended(Option<String>),
    /// It was let go of to send a new screen layout; the next one goes at once.
    ScreenChanged,
    /// It was let go of: its turn ended (see [`Turn`]).
    Yielded,
    /// It was let go of: the session is used from another computer (see
    /// [`Mode::remote`]).
    Remote,
    Exit(Result<(), ClientError>),
}

fn wait_conn(
    conn: &Connection,
    id: u64,
    screen: &mut Screen,
    status: &Status,
    events: &Receiver<Event>,
    mode: &Mode,
) -> Wait {
    let mut turn_at = Instant::now();
    // When the turn last ended, while it is still another's.
    let mut ended: Option<Instant> = None;
    // What the server takes the turn to be: until told otherwise, a user's
    // Floe has it and the helper does not.
    let mut said = !mode.helper;
    // The last drag from the server told to be over.
    let mut drags_told = 0;
    let mut front_told = (0, None, 0);
    let mut beat = Beat::default();
    conn.vouch(mode);
    tell_turn(conn, mode, &mut said);
    let mut say_at = (!mode.helper && mode.turn.stays()).then(|| Instant::now() + TURN_SAID_AFTER);
    let mut settle = Settle::new(screen.clone());
    loop {
        // While the helper takes the input, the windows have no say in the
        // turn, and only a drag here is waited for.
        let told = conn.helped.on() && conn.drags.came() == drags_told;
        let (quit_poll, turn_poll) = polls(mode, told);
        let quit_poll = quit_poll.min(conn.beat_in(&beat));
        if settle.due(Instant::now(), || {
            // The end of this connection also lets go of what the helper holds.
            !mode.helper && conn.helped.on() && mode.turn.button_held()
                || conn.busy.now(|id| conn.sends(id), |id| conn.takes(id))
        }) {
            log(format!(
                "screen {screen} held for {} s, reconnecting to send it",
                SCREEN_SETTLE.as_secs()
            ));
            conn.shutdown();
            return Wait::ScreenChanged;
        }
        let event = events.recv_timeout(quit_poll);
        let look = matches!(event, Ok(Event::Look));
        let event = match event {
            Ok(Event::Look) => Err(RecvTimeoutError::Timeout),
            e => e,
        };
        let event = match event {
            Ok(e) => Ok(e),
            Err(RecvTimeoutError::Timeout) if status.quit_requested() => {
                log("quit, releasing what is held down");
                conn.leaves();
                conn.shutdown();
                return Wait::Exit(Ok(()));
            }
            Err(RecvTimeoutError::Timeout) => {
                // What is in front is said before anything else is looked
                // at: the server goes by it the moment it changes. Looked at
                // as often as the turn is, and before each beat that says so.
                let due = look || turn_at.elapsed() >= turn_poll;
                if look && mode.helper {
                    let _ = conn.cmds.send(Cmd::Turn);
                }
                if due || conn.vouches_now() {
                    conn.vouch(mode);
                }
                conn.beat(&mut beat);
                if !due {
                    continue;
                }
                turn_at = Instant::now();
                tell_drags(conn, &mut drags_told);
                tell_front(conn, mode, &mut front_told);
                status.set_rate(conn.helped.rate());
                if let Some(again) = &conn.files_again {
                    again.look();
                }
                if away(mode, status) {
                    conn.shutdown();
                    return Wait::Remote;
                }
                let mine = tell_turn(conn, mode, &mut said);
                if say_at.take_if(|at| Instant::now() >= *at).is_some() && mine && !conn.helped.on()
                {
                    conn.send(Msg::Turn { mine });
                }
                if mine || mode.turn.stays() {
                    ended = None;
                    continue;
                }
                let since = *ended.get_or_insert_with(|| {
                    log(format!(
                        "the turn ended (another desktop gets the input, a window above the \
                         user's integrity level came to or left the front or the cursor, or \
                         the input helper's service started or stopped): waiting up to {} s \
                         for the side whose turn it is to connect in place of this one",
                        mode.grace.as_secs_f32()
                    ));
                    Instant::now()
                });
                if since.elapsed() < mode.grace {
                    continue;
                }
                conn.shutdown();
                return Wait::Yielded;
            }
            Err(RecvTimeoutError::Disconnected) => Err(()),
        };
        match event {
            Ok(Event::ConnEnded { id: ended, reason }) if ended == id => {
                return Wait::Ended(Some(reason));
            }
            Ok(Event::ConnEnded { .. } | Event::Look) => {}
            Ok(Event::Screen(s)) => {
                if s == *screen {
                    continue;
                }
                // Hello is the only place the size goes: a layout that holds
                // is sent by connecting again, see SCREEN_SETTLE.
                if s == settle.sent {
                    log(format!(
                        "screen changed back to {s}, the one the server has: staying connected"
                    ));
                } else {
                    log(format!(
                        "screen changed to {s}: reconnecting to send it if it holds for {} s",
                        SCREEN_SETTLE.as_secs()
                    ));
                }
                *screen = s;
                settle.changed(screen, Instant::now());
            }
            Ok(Event::InjectorFailed(r)) => {
                conn.shutdown();
                return Wait::Exit(Err(ClientError::Injector(r)));
            }
            Ok(Event::Stop) | Err(_) => {
                conn.leaves();
                conn.shutdown();
                return Wait::Exit(Ok(()));
            }
        }
    }
}

/// What the input helper that proved its key says of what is in front there
/// ([`Turn::own`]), for the server to send the user's Floe nothing that is
/// typed for a UAC prompt, the lock screen or an administrator's window.
///
/// The main loop looks, on a thread that puts nothing in; the keepalives say
/// so with `proto::KEEPALIVE_OWN`: the beats, which the main loop sends, and
/// those of the motion thread while the cursor is elsewhere.
#[derive(Default)]
struct Vouch {
    /// What the server was told last (`proto::HelperNote::Own`).
    told: Option<bool>,
    /// It was not the user's own at some look since the last keepalive that
    /// said it was (`proto::KEEPALIVE_OWN`).
    broke: bool,
    /// When it was looked last.
    at: Option<Instant>,
}

/// How long after the last look a keepalive still says what that look found:
/// the main loop looks every [`QUIT_POLL`] at the least. One that is kept
/// from looking for longer vouches for nothing.
const VOUCH_FRESH: Duration = Duration::from_millis(300);

impl Vouch {
    /// It is the user's own `now`, and was `all_along` since the last look,
    /// `at`; what the server is to be told, if that is new to it.
    fn looked(&mut self, now: bool, all_along: bool, at: Instant) -> Option<bool> {
        self.broke |= !(now && all_along);
        self.at = Some(at);
        (self.told != Some(now)).then(|| {
            self.told = Some(now);
            now
        })
    }

    /// Whether a keepalive that goes at `now` says that it was the user's own
    /// all the while since the last one that said so.
    fn holds(&mut self, now: Instant) -> bool {
        let looked = self
            .at
            .is_some_and(|at| now.saturating_duration_since(at) <= VOUCH_FRESH);
        let held = looked && self.told == Some(true) && !self.broke;
        self.broke = !looked || self.told != Some(true);
        held
    }
}

/// Why a connection ends when the server knows another input helper of this
/// client.
const OTHER_KEY: &str = "the server knows another input helper's key for this computer: it takes \
                         this helper once it was made to forget that one, in its settings";

/// The server said whether it takes the input helper's key.
fn proved(proof: Option<&crate::HelperKey>, known: bool) {
    log(if known {
        "the server knows this input helper by its key"
    } else {
        OTHER_KEY
    });
    if let Some(proof) = proof {
        proof.told(known);
    }
}

/// When the server was heard on a connection.
#[derive(Default)]
struct Heard {
    last: Option<Instant>,
    /// When it was heard again after a pause of [`LATE_ENTER_AFTER`].
    again: Option<Instant>,
}

/// How long after a pause of the server a connection that ends counts as
/// lost by it: what was held up in the network comes first.
const LOST_WITHIN: Duration = Duration::from_secs(5);

impl Heard {
    fn came(&mut self, now: Instant) {
        if self.pauses(now) {
            self.again = Some(now);
        }
        self.last = Some(now);
    }

    fn pauses(&self, now: Instant) -> bool {
        self.last
            .is_some_and(|at| now.saturating_duration_since(at) >= LATE_ENTER_AFTER)
    }

    /// Whether a connection that ends `now` was lost in the network: the
    /// server may have given it up long ago. One that ends with the server
    /// was heard until then.
    fn lost(&self, now: Instant) -> bool {
        self.pauses(now)
            || self
                .again
                .is_some_and(|at| now.saturating_duration_since(at) < LOST_WITHIN)
    }
}

/// What the server said of the input helper on a connection.
#[derive(Default)]
struct Helped {
    /// This is the input helper.
    helper: bool,
    /// The input helper's key, when it proved it to this server: then it
    /// says what is in front ([`Vouch`]).
    proof: Option<Arc<crate::HelperKey>>,
    vouch: Mutex<Vouch>,
    /// The helper takes all of this client's input.
    on: AtomicBool,
    /// The rate of the motion that goes to it, once told.
    rate: Mutex<Option<Rate>>,
    /// Which message the control thread is at, counted up as it starts and
    /// as it is done: odd while it is at one.
    control: AtomicU64,
    pings: Mutex<Pings>,
    heard: Mutex<Heard>,
    /// How often the server asked to be told of the window in front
    /// (`proto::HelperNote::AskFront`).
    fronts: AtomicU32,
    /// To the main loop, for [`Event::Look`].
    events: OnceLock<Sender<Event>>,
}

/// The pings of the server while the helper takes the input.
#[derive(Default)]
struct Pings {
    last: Option<Instant>,
    /// When the last came that followed the one before by less than
    /// [`QUICK_PINGS`].
    quick: Option<Instant>,
    /// When the last beat went (see [`Connection::beat`]).
    beat: Option<Instant>,
}

/// Pings closer together than this are those of a server that watches for a
/// side that hangs: the cursor is on this client.
const QUICK_PINGS: Duration = Duration::from_millis(500);
/// How long after the last such ping the beats go on: longer than a lost
/// segment holds pings up before the server gives the connection up.
const BEATS_FOR: Duration = Duration::from_secs(3);
/// How far apart the beats go.
const BEATS_EVERY: Duration = Duration::from_millis(100);

impl Pings {
    /// A ping came at `now`; whether the server watches this side from it on.
    fn came(&mut self, now: Instant) -> bool {
        let watched = self.watched(now);
        let last = self.last.replace(now);
        if last.is_some_and(|at| now.saturating_duration_since(at) < QUICK_PINGS) {
            self.quick = Some(now);
        }
        !watched && self.watched(now)
    }

    /// Whether the server watches this side at `now`.
    fn watched(&self, now: Instant) -> bool {
        self.quick
            .is_some_and(|at| now.saturating_duration_since(at) < BEATS_FOR)
    }

    /// In how long after `now` the next beat goes, or `beat` looks again
    /// whether this side gets on; not at once, however late it is.
    /// `vouches`: they go while this side hangs too ([`Vouch`]).
    fn beat_in(&self, beat: &Beat, now: Instant, vouches: bool) -> Duration {
        if !self.watched(now) {
            return Duration::MAX;
        }
        let left = |at: Option<Instant>, every: Duration| {
            at.map_or(Duration::ZERO, |at| {
                (at + every).saturating_duration_since(now)
            })
        };
        let look = left(beat.last.map(|(at, _)| at), BEAT);
        // None goes while it hangs, but one that vouches.
        let next = if beat.hung && !vouches {
            look
        } else {
            look.min(left(self.beat, BEATS_EVERY))
        };
        next.max(Duration::from_millis(1))
    }

    /// Whether a beat goes at `now`.
    fn beat_due(&mut self, now: Instant) -> bool {
        let due = self
            .beat
            .is_none_or(|at| now.saturating_duration_since(at) >= BEATS_EVERY);
        if due {
            self.beat = Some(now);
        }
        due
    }
}

impl Helped {
    fn vouch(&self) -> MutexGuard<'_, Vouch> {
        self.vouch.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The `y` bit of a keepalive that goes at `now`: the input helper that
    /// proved its key vouches that the input went to what is the user's own
    /// all the while ([`Vouch`]); 0 otherwise.
    fn keepalive_own(&self, now: Instant) -> i32 {
        if self.proof.is_some() && self.vouch().holds(now) {
            proto::KEEPALIVE_OWN
        } else {
            0
        }
    }

    fn on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }

    fn set(&self, on: bool) {
        self.on.store(on, Ordering::Release);
        self.set_rate(None);
        *self.pings() = Pings::default();
        self.look();
    }

    /// Has the main loop look at once.
    fn look(&self) {
        if let Some(events) = self.events.get() {
            let _ = events.send(Event::Look);
        }
    }

    fn heard(&self) -> MutexGuard<'_, Heard> {
        self.heard.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn pings(&self) -> MutexGuard<'_, Pings> {
        self.pings.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The message the control thread is at, if it is at one.
    fn control_at(&self) -> Option<u64> {
        let n = self.control.load(Ordering::Acquire);
        (n % 2 == 1).then_some(n)
    }

    fn rate(&self) -> Option<Rate> {
        *self.rate.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_rate(&self, rate: Option<Rate>) {
        *self.rate.lock().unwrap_or_else(|e| e.into_inner()) = rate;
    }
}

/// Tells the server which drags from it are over here, if more are than it
/// was `told` last, once their last button went in: it then sends the input
/// back to the input helper (`proto::HelperNote::DragDone`).
fn tell_drags(conn: &Connection, told: &mut u32) {
    let over = conn.drags.over();
    if over != *told && conn.helped.on() && conn.cmds.idle() {
        *told = over;
        conn.send(Msg::Helper(HelperNote::DragDone(over)));
    }
}

/// Tells the server that asked for it whether the window in front is the
/// user's own, if it was not `told` that since it asked last
/// (`proto::HelperNote::AskFront`); also of one that was not and is gone
/// again.
fn tell_front(conn: &Connection, mode: &Mode, told: &mut (u32, Option<Instant>, u32)) {
    let asked = conn.helped.fronts.load(Ordering::Acquire);
    if asked == 0 {
        return;
    }
    let now = (asked, mode.turn.own_front(), mode.turn.front_changes());
    // Also as another one that is not the user's own came to the front: what
    // waits at the server for the next input helper was typed for the one
    // before.
    let came = now.2 != told.2 && now.1.is_none();
    if (now.0, now.1) != (told.0, told.1) || came {
        let again = told.0 == asked;
        let between = again && told.1.is_some() && now.1.is_some();
        // One that comes as it is asked anew is told beside the answer, which
        // the server takes for no change.
        let changed = !again && told.0 != 0 && (now.1 != told.1 || came);
        *told = now;
        let own = now.1.is_some().into();
        let own = [between.then_some(0), changed.then_some(own), Some(own)];
        for own_ms in own.into_iter().flatten() {
            let only_ms = own_ms;
            conn.send(Msg::Helper(HelperNote::Front {
                n: 0,
                own_ms,
                only_ms,
            }));
        }
    }
}

/// Tells the server whether this connection has the turn now, if that is
/// not what it was told last (`said`); returns whether it has. The
/// injector hears of a change first ([`Cmd::Turn`]), ahead of the input
/// the server sends after it.
fn tell_turn(conn: &Connection, mode: &Mode, said: &mut bool) -> bool {
    let mine = if conn.helped.on() {
        mode.turn.mine_helped()
    } else {
        mode.turn.mine()
    };
    if mine != *said {
        *said = mine;
        let _ = conn.cmds.send(Cmd::Turn);
        log(if mine {
            "the turn is this side's: the server sends the input here"
        } else if mode.turn.stays() {
            "the turn ended (another desktop gets the input, or a window above the user's \
             integrity level came to or left the front or the cursor): the server sends the \
             input to the other side's connection; this one stays"
        } else {
            "the turn ended: the server sends the input to the other side's connection, if \
             it has one"
        });
        conn.send(Msg::Turn { mine });
    }
    mine
}

/// The screen layout the server has, and since when the one in use differs.
struct Settle {
    /// What `Hello` sent.
    sent: Screen,
    /// When the layout in use last changed, while it is not `sent`.
    since: Option<Instant>,
}

impl Settle {
    fn new(sent: Screen) -> Settle {
        Settle { sent, since: None }
    }

    /// The layout in use changed to `now`, at `at`.
    fn changed(&mut self, now: &Screen, at: Instant) {
        self.since = (*now != self.sent).then_some(at);
    }

    /// Whether at `at` the layout in use is another than the server's and
    /// held for [`SCREEN_SETTLE`], longer while it is `busy` here
    /// ([`SCREEN_WAITS`]).
    fn due(&self, at: Instant, busy: impl FnOnce() -> bool) -> bool {
        let held = (self.since).map(|since| at.saturating_duration_since(since));
        held.is_some_and(|held| held >= SCREEN_SETTLE && (held >= SCREEN_WAITS || !busy()))
    }
}

/// One connected session with its threads.
struct Connection {
    /// The control socket, to shut down without waiting for the writer.
    stream: TcpStream,
    /// The handle the control thread reads from (see
    /// [`InputReader::raw_socket`]).
    #[cfg(windows)]
    reading: std::os::windows::io::RawSocket,
    /// The server's Floe version, as its Welcome said.
    server_app: String,
    clip: Option<Arc<ClipLink>>,
    /// The drag of files from the server; ends with the connection.
    drag: Option<Arc<DragCtl>>,
    /// Whether its end would cut a button or a drag off.
    busy: Busy,
    /// To the writer.
    out: Sender<Out>,
    /// To the injector.
    cmds: CmdSender,
    /// The copy the last `DragFiles` named (0: none yet).
    last_drag: Arc<AtomicU64>,
    helped: Arc<Helped>,
    direct: Option<Arc<dyn DirectMotion>>,
    /// Sends the keepalives, on the motion thread but for the beats.
    keepalive: Arc<Mutex<MotionSender>>,
    /// Tells the server that this side takes the control messages in
    /// datagrams too, and what of them it has.
    acks: Arc<InputAcks>,
    /// The drags from the server.
    drags: Arc<DragCount>,
    stop: Arc<AtomicBool>,
    /// The control thread; it hands its reader back as it ends, so the socket
    /// handle a read is blocked in stays open until the join.
    control: Option<JoinHandle<(String, InputReader)>>,
    writer: Option<JoinHandle<()>>,
    motion: Option<JoinHandle<()>>,
    /// What opens the file channel, and again when it closes while this
    /// connection stays; `None` when file copy is off.
    files_again: Option<FilesAgain>,
}

/// The first wait before a file channel that closed is opened again.
const FILES_AGAIN_FIRST: Duration = Duration::from_secs(2);
/// The longest wait between two tries to open it again.
const FILES_AGAIN_MOST: Duration = Duration::from_secs(60);

/// Opens the file channel of a connection, and again when it closed while
/// the control channel stays: a server that dropped it (one end of a copy it
/// gave up on, say) would otherwise leave every later drag without its
/// files. The tries are 2 s apart, then twice as far each time, at most
/// a minute. Each runs on a thread of its own: it may take 15 s, and the
/// input goes on meanwhile.
struct FilesAgain {
    cfg: ClientConfig,
    /// Where the control channel reached the server.
    server: SocketAddr,
    key: proto::Fingerprint,
    session: u64,
    link: Arc<ClipLink>,
    busy: Arc<AtomicBool>,
    next: Arc<Mutex<Backoff>>,
    /// Whether the connection is closing. Held while a channel is attached,
    /// so that one opened too late never takes the place of the next
    /// connection's.
    closing: Arc<Mutex<bool>>,
}

/// When to try again: after `wait` from `since`, doubling at each try.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Backoff {
    since: Instant,
    wait: Duration,
}

impl Backoff {
    fn new(now: Instant) -> Backoff {
        Backoff {
            since: now,
            wait: FILES_AGAIN_FIRST,
        }
    }

    /// Whether a try is due at `now` for a channel `open` or not: an open
    /// one starts the waits over; a due try pushes the next one twice as
    /// far.
    fn due(&mut self, now: Instant, open: bool) -> bool {
        if open {
            *self = Backoff::new(now);
            return false;
        }
        if now.saturating_duration_since(self.since) < self.wait {
            return false;
        }
        self.since = now;
        self.wait = (self.wait * 2).min(FILES_AGAIN_MOST);
        true
    }
}

impl FilesAgain {
    fn look(&self) {
        let Some(files) = self.link.files() else {
            return;
        };
        let open = files.attached();
        let due = self
            .next
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .due(Instant::now(), open);
        if !due || self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        log("the file channel closed while the connection stays: opening it again");
        if self.spawn(None).is_err() {
            self.busy.store(false, Ordering::Release);
        }
    }

    /// Opens the first one, which the file copy expects
    /// (`clip::files::Files::expect`).
    fn first(&self, out: &Sender<Out>) {
        self.busy.store(true, Ordering::Release);
        if let Err(e) = self.spawn(Some(out.clone())) {
            log(format!("file channel: {e}; files not shared"));
            expected(&self.link, out);
            self.busy.store(false, Ordering::Release);
        }
    }

    /// `first`: to the writer, for the first channel.
    fn spawn(&self, first: Option<Sender<Out>>) -> io::Result<()> {
        let (cfg, key, session) = (self.cfg.clone(), self.key, self.session);
        let server = self.server;
        let (link, busy) = (self.link.clone(), self.busy.clone());
        let (closing, next) = (self.closing.clone(), self.next.clone());
        let name = if first.is_some() {
            "files-open"
        } else {
            "files-again"
        };
        thread::Builder::new().name(name.into()).spawn(move || {
            let opened = crate::filelink::connect(&cfg, server, key, session);
            let closing = closing.lock().unwrap_or_else(|e| e.into_inner());
            match opened {
                Ok(_) if *closing => {
                    log("file channel dropped: its connection closed meanwhile");
                }
                Ok((conn, socket)) => {
                    log("file channel open");
                    link.attach_files(conn, socket);
                }
                Err(e) => log(format!("file channel to {server}: {e}; files not shared")),
            }
            if let Some(out) = first {
                if !*closing {
                    expected(&link, &out);
                }
                *next.lock().unwrap_or_else(|e| e.into_inner()) = Backoff::new(Instant::now());
            }
            busy.store(false, Ordering::Release);
        })?;
        Ok(())
    }

    /// The connection closes: a channel still being opened is dropped.
    fn close(&self) {
        *self.closing.lock().unwrap_or_else(|e| e.into_inner()) = true;
    }
}

/// The first file channel was attached to `link`, or does not come: then
/// the server is told that the drags sent meanwhile are off.
fn expected(link: &ClipLink, out: &Sender<Out>) {
    let off = link.files().map(|f| f.expected()).unwrap_or_default();
    for transfer_id in off {
        let _ = out.send(Out::Send(Msg::DragCancel { transfer_id }));
    }
}

impl Connection {
    /// Sets the connection up over `stream`, which reached the server of
    /// `cfg` at `server`.
    #[allow(clippy::too_many_arguments)]
    fn open(
        cfg: &ClientConfig,
        (stream, server): (TcpStream, SocketAddr),
        screen: &Screen,
        inj: &InjectorHandle,
        sink: &Beginner,
        events_tx: &Sender<Event>,
        id: u64,
        mode: &Mode,
    ) -> Result<Connection, ClientError> {
        let drags = mode.drags;
        proto::sock::expedite(&stream);
        // The handshake reads from and writes to `stream`, which `conn` then
        // writes through, and Welcome comes through the reader `conn` keeps:
        // each gets the timeout on its own handle, as on Windows every handle
        // of a socket keeps a timeout of its own.
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
        noted(&cfg.trust);
        let expect = cfg.trust.expected(&cfg.secret)?;
        let mut conn = Conn::client(stream, &cfg.secret, expect.as_ref())?;
        let server_key = conn
            .server_key()
            .ok_or_else(|| ClientError::Protocol("the server proved no key".into()))?
            .fingerprint();
        if expect.is_none() {
            let (trust, secret) = (cfg.trust.clone(), cfg.secret.clone());
            let spawned = thread::Builder::new()
                .name("note key".into())
                .spawn(move || note_key(&trust, &secret, server_key));
            match (spawned, &cfg.trust) {
                (Ok(t), proto::Trust::FirstUse(path)) => lock_noting().push((path.clone(), t)),
                (Ok(t), _) => {
                    let _ = t.join();
                }
                (Err(_), _) => note_key(&cfg.trust, &cfg.secret, server_key),
            }
        }
        conn.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let b = screen.bounds();
        conn.send(&Msg::Hello {
            version: PROTOCOL_VERSION,
            screen_w: b.w,
            screen_h: b.h,
            name: cfg.name.clone(),
            scale_pct: screen.scale_pct(),
            monitors: screen.monitors(),
            app: proto::APP_VERSION.into(),
            helper: mode.helper,
        })?;
        // Right behind the Hello: a server that knows this client's helper
        // lets none in as it before that. One of 0.4 would not know the note.
        let proof = mode
            .proof
            .as_ref()
            .filter(|_| mode.helper && conn.takes_helper_proof());
        if let Some(proof) = proof {
            conn.send(&conn.helper_proof(proof.key(), &cfg.name))?;
        }
        let (session_id, server_app) = loop {
            match conn.recv()? {
                Msg::Welcome {
                    version,
                    session_id,
                    app,
                } if version == PROTOCOL_VERSION => break (session_id, app),
                Msg::Welcome { version, .. } => {
                    return Err(ClientError::Protocol(format!(
                        "server speaks version {version}, this client {PROTOCOL_VERSION}"
                    )));
                }
                // It may say so before it welcomes, and close.
                Msg::Helper(HelperNote::Proven(known)) if proof.is_some() => {
                    proved(proof.map(|p| &**p), known);
                    if !known {
                        return Err(ClientError::Protocol(OTHER_KEY.into()));
                    }
                }
                other => {
                    return Err(ClientError::Protocol(format!(
                        "expected Welcome, got {}",
                        kind(&other)
                    )));
                }
            }
        };
        conn.set_read_timeout(None)?;
        conn.set_write_timeout(None)?;
        let control_stream = conn.try_clone_socket()?;
        let reached = match &cfg.server {
            Server::At(at) => at.to_string(),
            named => format!("{named} at {server}"),
        };
        log(connected_line(
            &reached,
            session_id,
            &server_app,
            conn.cipher(),
            (b.w, b.h),
        ));
        let server_app = proto::plain(&server_app, proto::APP_MAX);

        let local: IpAddr = match server.ip() {
            IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        let udp = UdpSocket::bind(SocketAddr::new(local, 0))?;
        proto::sock::expedite(&udp);
        proto::sock::hold_motion(&udp);
        let motions = Arc::new(Reading::new(udp.try_clone_private()?));
        let receiver = conn.motion_receiver(udp.try_clone_private()?);
        let keepalive = Arc::new(Mutex::new(conn.motion_sender(udp, server)));
        // A socket of its own, which the control thread waits on beside the
        // control channel: the motion thread has no part in it.
        let input = UdpSocket::bind(SocketAddr::new(local, 0))?;
        proto::sock::expedite(&input);
        let (mut reader, writer) = conn.split_with_input(input, server)?;
        reader.set_read_timeout(Some(SERVER_SILENCE), SERVER_HELD_UP);
        let acks = reader.acks();
        #[cfg(windows)]
        let reading = reader.raw_socket();
        writer.set_write_timeout(Some(WRITE_TIMEOUT))?;
        let stop = Arc::new(AtomicBool::new(false));
        let (out_tx, out_rx) = mpsc::channel();
        let clip_slot: Arc<ClipSlot> = Arc::default();
        let mut drag_out = {
            let out = out_tx.clone();
            let system = if drags {
                drag_out::system()
            } else {
                drag_out::System {
                    source: Box::new(|| None),
                    monitors: Box::new(Vec::new),
                    sink_dirs: Box::new(|_| Vec::new()),
                    local: Box::new(|| None),
                }
            };
            DragOut::new(
                system,
                Box::new(move |m| {
                    let _ = out.send(Out::Send(m));
                }),
            )
        };
        drag_out.set_screen(b.w, b.h, screen.monitors());
        let busy = drag_out.busy();
        if !drags {
            drag_out.for_helper();
        }
        {
            let cmds = inj.cmds.clone();
            drag_out.look_again_by(Box::new(move || {
                let _ = cmds.send(Cmd::LookAgain);
            }));
        }
        let count: Arc<DragCount> = Arc::default();
        let helped = Arc::new(Helped {
            helper: mode.helper,
            proof: proof.cloned(),
            ..Helped::default()
        });
        let _ = helped.events.set(events_tx.clone());
        let order = Arc::new(Mutex::new(Order::default()));
        let drag = {
            let out = out_tx.clone();
            let host = DragHost {
                cmds: inj.cmds.clone(),
                own: drag_out.own_drags(),
                count: count.clone(),
                direct: inj.direct.clone(),
                order: order.clone(),
                moved: Default::default(),
            };
            Arc::new(DragCtl::start(
                Drag::new(
                    sink.sink().clone(),
                    host,
                    Box::new(move |m| {
                        let _ = out.send(Out::Send(m));
                    }),
                )
                .removing(crate::drag::remover())
                .apart(sink),
            )?)
        };
        if let Some(files) = inj.clip.as_ref().and_then(|l| l.files()) {
            let (out, helped, watch) = (out_tx.clone(), helped.clone(), drag.watcher());
            files.watch(Box::new(move |f| {
                // Before the drag hears of it, which may take a while.
                if let Finished::Received { id, .. } | Finished::ReceiveFailed { id, .. } = f
                    && helped.on()
                {
                    let _ = out.send(Out::Send(Msg::Helper(HelperNote::FilesIn(*id))));
                }
                watch(f)
            }));
        }

        let pointer = drag_out.pointer();
        let motion = {
            let (stop, cmds, direct) = (stop.clone(), inj.cmds.clone(), inj.direct.clone());
            let (order, pointer) = (order.clone(), pointer.clone());
            let (out, sender, acks) = (out_tx.clone(), keepalive.clone(), acks.clone());
            let (motions, helped) = (motions.clone(), helped.clone());
            thread::Builder::new()
                .name("motion".into())
                .spawn(move || {
                    motion_loop(
                        receiver, &motions, &sender, &acks, server, cmds, direct, &order, &pointer,
                        &out, &helped, &stop,
                    )
                })?
        };
        let broke = Arc::new(OnceLock::new());
        let writer = {
            let (stop, slot, broke) = (stop.clone(), clip_slot.clone(), broke.clone());
            thread::Builder::new()
                .name("writer".into())
                .spawn(move || writer_loop(writer, &out_rx, &slot, &stop, &broke))?
        };
        let mut files_again = None;
        if let Some(link) = &inj.clip {
            // Before anything is copied for this connection, here or there.
            link.peer_is(server_key);
            if let Some(files) = link.files() {
                files.expect();
            }
            let out = out_tx.clone();
            // Only hands the offer over: the clipboard backend calls this
            // with its lock held, and the writer may take seconds to send it.
            link.connect(move |m| match m {
                Msg::ClipOffer { seq, formats } => {
                    *clip_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((seq, formats));
                    out.send(Out::Clip).is_ok()
                }
                Msg::ClipClear { seq } => {
                    // Not taken by the writer yet: never sent, nothing to
                    // empty there.
                    let mut slot = clip_slot.lock().unwrap_or_else(|e| e.into_inner());
                    if slot.as_ref().is_some_and(|(s, _)| *s == seq) {
                        *slot = None;
                        return true;
                    }
                    drop(slot);
                    out.send(Out::Send(Msg::ClipClear { seq })).is_ok()
                }
                m => out.send(Out::Send(m)).is_ok(),
            });
            if link.files_enabled() {
                files_again = Some(FilesAgain {
                    cfg: cfg.clone(),
                    server,
                    key: server_key,
                    session: session_id,
                    link: link.clone(),
                    busy: Arc::new(AtomicBool::new(false)),
                    next: Arc::new(Mutex::new(Backoff::new(Instant::now()))),
                    closing: Arc::default(),
                });
            }
        }
        let out = out_tx.clone();
        let last_drag = Arc::new(AtomicU64::new(0));
        let control = {
            let last_drag = last_drag.clone();
            let (cmds, events) = (inj.cmds.clone(), events_tx.clone());
            let direct = inj.direct.clone();
            let (stop, clip, drag) = (stop.clone(), inj.clip.clone(), drag.clone());
            let helped = helped.clone();
            thread::Builder::new()
                .name("control".into())
                .spawn(move || {
                    proto::prio::raise_current_thread_aside("control in");
                    let reason = control_loop(
                        &mut reader,
                        &out_tx,
                        &cmds,
                        clip.as_deref(),
                        &drag,
                        &last_drag,
                        &mut drag_out,
                        &order,
                        &motions,
                        &pointer,
                        direct.as_deref(),
                        &helped,
                    );
                    // Closed by the writer then, not by the server.
                    let reason = match broke.get() {
                        Some(why) if reason == CLOSED => why.clone(),
                        _ => reason,
                    };
                    if helped.on() {
                        helped.set(false);
                        let _ = cmds.send(Cmd::Helped(false));
                    }
                    stop.store(true, Ordering::Relaxed);
                    let _ = events.send(Event::ConnEnded {
                        id,
                        reason: reason.clone(),
                    });
                    (reason, reader)
                })?
        };
        // Once the input is read: the server may take its time to answer.
        if let Some(files) = &files_again {
            files.first(&out);
        }
        Ok(Connection {
            stream: control_stream,
            #[cfg(windows)]
            reading,
            server_app,
            clip: inj.clip.clone(),
            drag: Some(drag),
            busy,
            out,
            cmds: inj.cmds.clone(),
            last_drag,
            helped,
            direct: inj.direct.clone(),
            keepalive,
            acks,
            drags: count,
            stop,
            control: Some(control),
            writer: Some(writer),
            motion: Some(motion),
            files_again,
        })
    }

    /// Whether copy `id` goes out to the server still.
    fn sends(&self, id: u64) -> bool {
        let files = self.clip.as_ref().and_then(|c| c.files());
        files.is_some_and(|f| f.sending(id).is_some())
    }

    /// Whether copy `id`, of a drag, comes in from the server still.
    fn takes(&self, id: u64) -> bool {
        let files = self.clip.as_ref().and_then(|c| c.files());
        files.is_some_and(|f| f.coming_drag(id))
    }

    fn shutdown(&self) {
        if let Err(e) = self.stream.shutdown(Shutdown::Both) {
            // A connection the server closed, or one shut down before, is
            // not connected any more; that is said only in the debug log.
            if e.kind() != io::ErrorKind::NotConnected || proto::status::verbose() {
                log(format!("shutting the connection to the server down: {e}"));
            }
        }
    }

    /// Tells the server that this side gets on, while it looks for one that
    /// hangs, and unless this one does: past the control channel, which a
    /// lost segment holds up.
    ///
    /// The input helper that proved its key says with it, and while it
    /// hangs too, that the input went to what is the user's own all the
    /// while ([`Vouch`]): this thread puts nothing in, and is held up by
    /// nothing that does.
    fn beat(&self, beat: &mut Beat) {
        let now = Instant::now();
        let vouches = self.helped.proof.is_some();
        if !(self.helped.on() || vouches) || !self.helped.pings().watched(now) {
            return;
        }
        let at = [
            self.cmds.waiting(),
            self.direct.as_ref().and_then(|d| d.working()),
            self.helped.control_at(),
        ];
        let gets_on = self.helped.on() && !beat.hangs(at, now);
        if (gets_on || vouches) && self.helped.pings().beat_due(now) {
            let y = beat_y(gets_on, self.helped.keepalive_own(now));
            if y == 0 {
                return;
            }
            let x = keepalive_x(self.direct.as_deref());
            let mut sender = lock_keepalive(&self.keepalive);
            // One lost is as good as one that failed.
            let _ = sender.send(x, y);
        }
    }

    /// In how long [`Connection::beat`] has something to do, while the server
    /// looks for a side that hangs.
    fn beat_in(&self, beat: &Beat) -> Duration {
        let vouches = self.helped.proof.is_some();
        if !(self.helped.on() || vouches) {
            return Duration::MAX;
        }
        self.helped.pings().beat_in(beat, Instant::now(), vouches)
    }

    /// Whether the beats of an input helper that proved its key go now: the
    /// server watches this side.
    fn vouches_now(&self) -> bool {
        self.helped.proof.is_some() && self.helped.pings().watched(Instant::now())
    }

    /// The input helper that proved its key: looks what is in front, and
    /// tells the server when that changed ([`Vouch`]).
    fn vouch(&self, mode: &Mode) {
        if self.helped.proof.is_none() {
            return;
        }
        let watched = self.helped.pings().watched(Instant::now());
        let Some((now, all_along)) = mode.turn.own(watched) else {
            return;
        };
        let told = self.helped.vouch().looked(now, all_along, Instant::now());
        if let Some(own) = told {
            self.send(Msg::Helper(HelperNote::Own(own)));
        }
    }

    /// The input helper that proved its key ends because it was asked to:
    /// says so, and whether the server is to forget the key, and waits a
    /// moment for that to be written.
    fn leaves(&self) {
        let Some(proof) = &self.helped.proof else {
            return;
        };
        let forget = proof.forgets();
        self.send(Msg::Helper(HelperNote::Leaves { forget }));
        let (told, written) = mpsc::sync_channel(1);
        if self.out.send(Out::Written(told)).is_ok() {
            let _ = written.recv_timeout(LEAVES_WAIT);
        }
    }

    /// Sends `m` to the server after what is queued.
    fn send(&self, m: Msg) {
        let _ = self.out.send(Out::Send(m));
    }

    /// Ends the connection, as the client quits when `quit`; returns why the
    /// control channel ended. What is held down is let go of first: the
    /// rest waits for the threads of the file copy, which a slow disk may
    /// hold up, and of the connection. Input these still bring in meanwhile
    /// is let go of after them. `lost`: see [`Cmd::Lost`].
    fn end(self, quit: bool, lost: bool) -> String {
        let cmds = self.cmds.clone();
        let ended = if lost { Cmd::Lost } else { Cmd::Disconnected };
        if let Some(drag) = &self.drag {
            if quit {
                // The files of its drag do not come any more: heard here, as
                // the file copy says it below, it is not told as called off
                // for a lost connection.
                (drag.watcher())(&Finished::ReceiveFailed {
                    id: self.last_drag.load(Ordering::Acquire),
                    why: Reason::Quit.to_string(),
                });
            }
            let_go(drag, &cmds, ended);
        }
        if quit && let Some(files) = self.clip.as_ref().and_then(|l| l.files()) {
            // Copies on their way are told as dropped for the quit.
            files.quit();
        }
        let reason = self.close();
        let _ = cmds.send(ended);
        reason
    }

    /// Stops both threads and the clipboard sharing; returns why the control
    /// channel ended.
    fn close(mut self) -> String {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.out.send(Out::Stop);
        self.shutdown();
        if let Some(link) = self.clip.take() {
            link.disconnect();
            if let Some(files) = link.files() {
                files.unwatch();
            }
            if let Some(again) = &self.files_again {
                again.close();
            }
            link.detach_files();
        }
        // On Windows a shutdown from another handle does not end a read
        // blocked in the socket, nor need it end the wait for one: the join
        // would wait for the server's silence to run out. The read is called
        // off on its own handle, open until the join.
        self.acks.close();
        #[cfg(windows)]
        proto::sock::cancel_reads(self.reading);
        let reason = self
            .control
            .take()
            .map(|h| {
                h.join()
                    .map(|(reason, _reader)| reason)
                    .unwrap_or_else(|_| "control thread panicked".into())
            })
            .unwrap_or_default();
        if let Some(h) = self.writer.take() {
            let _ = h.join();
        }
        if let Some(h) = self.motion.take() {
            let _ = h.join();
        }
        // Calls a drag still going on off, letting its button go.
        drop(self.drag.take());
        reason
    }
}

/// Lets go of what is held down, at the end of a connection: through `drag`,
/// which calls a drag going on off first, so that its button going up drops
/// nothing. `ended` is the command that says it.
fn let_go(drag: &DragCtl, cmds: &CmdSender, ended: Cmd) {
    if let Some(c) = drag.cmd(ended) {
        let _ = cmds.send(c);
    }
}

fn kind(m: &Msg) -> &'static str {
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

/// The command a control message turns into, if any.
pub(crate) fn command_of(m: &Msg) -> Option<Cmd> {
    Some(match *m {
        Msg::Enter { x, y } => Cmd::Enter { x, y },
        Msg::Leave => Cmd::Leave,
        Msg::Key { code, down } => Cmd::Key { code, down },
        Msg::Button { button, down } => Cmd::Button { button, down },
        Msg::Wheel { dx, dy } => Cmd::Wheel { dx, dy },
        // The input goes to the client's other connection: what is held
        // here is let go of, as at the end of a connection, and the cursor,
        // still on this screen, is not covered as after a `Leave`.
        Msg::Turn { mine: false } => Cmd::Disconnected,
        Msg::Helper(HelperNote::On) => Cmd::Helped(true),
        Msg::Helper(HelperNote::Off) => Cmd::Helped(false),
        Msg::Helper(HelperNote::Here) => Cmd::Beside { here: true },
        Msg::Helper(HelperNote::Away) => Cmd::Beside { here: false },
        Msg::Helper(HelperNote::Kept) => Cmd::Kept,
        Msg::Helper(HelperNote::HoldsKey { code, down }) => Cmd::HoldsKey { code, down },
        Msg::Helper(HelperNote::HoldsButton { button, down }) => Cmd::HoldsButton { button, down },
        Msg::Helper(HelperNote::LetGo { code }) => Cmd::LetGo { code },
        Msg::Helper(HelperNote::Word { word, sent }) => Cmd::Word {
            word,
            sent,
            on: false,
        },
        _ => return None,
    })
}

/// The way of the control thread to the injector.
struct Injecting<'a> {
    cmds: &'a CmdSender,
    direct: Option<&'a dyn DirectMotion>,
    order: &'a Mutex<Order>,
    pointer: &'a Pointer,
    /// Kept from press to press.
    now: Vec<Cmd>,
    path: Vec<Pos>,
    /// Where the cursor entered last.
    entered: Option<Pos>,
}

impl Injecting<'_> {
    /// Puts in the motions `decide` puts into the path, then `press`, then
    /// those of a second call (see [`DirectMotion::commands`]). False when
    /// the injector is gone.
    fn put(
        &mut self,
        press: Option<Cmd>,
        mut decide: impl FnMut(&mut Order, &mut Vec<Pos>),
    ) -> bool {
        let (path, pointer) = (&mut self.path, self.pointer);
        let decide = &mut |o: &mut Order, now: &mut Vec<Cmd>| {
            now.clear();
            for press in [press, None] {
                path.clear();
                decide(o, path);
                now.extend(path.iter().map(|&p| Cmd::Motion(p)));
                if let Some(p) = path.last() {
                    pointer.moved(p.x, p.y);
                }
                let Some(press) = press else { break };
                now.push(press);
            }
        };
        match self.direct {
            Some(d) => d.commands(self.order, self.cmds, &mut self.now, decide),
            None => queue_commands(self.order, self.cmds, &mut self.now, decide),
        }
    }

    /// Puts in what [`late::steps`] has of what the input helper had yet to
    /// answer for, all at once: no motion comes between a button or the wheel
    /// and where it was made. The cursor is where it was after that. False
    /// when the injector is gone.
    fn late(&mut self, steps: &[Step], counts: Option<(u64, u64)>) -> bool {
        let pointer = self.pointer;
        let decide = &mut |o: &mut Order, now: &mut Vec<Cmd>| {
            now.clear();
            // The input helper counts on from there.
            let on = true;
            now.extend(counts.map(|(word, sent)| Cmd::Word { word, sent, on }));
            // With none of them, a move of the helper may have come since.
            let mut moved = steps.is_empty();
            for step in steps {
                if let Step::Goes(p) = step {
                    now.push(Cmd::Ago(p.ago_ms.max(1)));
                    let at = p.button.map(|b| b.1);
                    if let Some((x, y)) = at.or(p.wheel.and_then(|w| w.at)) {
                        now.push(Cmd::Motion(Pos::new(x, y)));
                        moved = true;
                    }
                }
                now.extend(command_of(&step.msg()));
            }
            now.push(Cmd::Ago(0));
            if moved && let Some(at) = o.at().or(self.entered) {
                now.push(Cmd::Motion(at));
                pointer.moved(at.x, at.y);
            }
        };
        match self.direct {
            Some(d) => d.commands(self.order, self.cmds, &mut self.now, decide),
            None => queue_commands(self.order, self.cmds, &mut self.now, decide),
        }
    }

    fn command(&mut self, c: Cmd) -> bool {
        if let Cmd::Enter { x, y } = c {
            self.entered = Some(Pos::new(x, y));
        }
        match c {
            Cmd::Button { .. } | Cmd::Key { .. } | Cmd::Wheel { .. } => {
                self.put(Some(c), |_, _| {})
            }
            Cmd::Enter { .. } | Cmd::Leave | Cmd::Disconnected | Cmd::Lost | Cmd::Kept => {
                // Queued with `order` locked: a motion comes before or after
                // both.
                let mut o = lock_order(self.order);
                o.crossed();
                self.cmds.send(c).is_ok()
            }
            c => self.cmds.send(c).is_ok(),
        }
    }
}

/// How long the injector may be at one thing for a ping to be answered, and
/// how long apart two looks have to be to tell (see [`Beat`]).
const BEAT: Duration = Duration::from_millis(150);

/// Whether this side gets on: the injector, looked at with each ping of the
/// server, and the control thread too, looked at from another
/// ([`Connection::beat`]).
#[derive(Default)]
struct Beat {
    /// When it was looked at, and what each was at then, if at anything: how
    /// many commands were applied while others waited
    /// ([`CmdSender::waiting`]), what the injector was at
    /// ([`DirectMotion::working`]), and the control thread
    /// ([`Helped::control_at`]).
    last: Option<(Instant, [Option<u64>; 3])>,
    hung: bool,
}

impl Beat {
    /// Whether it hangs at `now`, at `doing`: one of them is at what it was
    /// at the last look.
    fn hangs(&mut self, doing: [Option<u64>; 3], now: Instant) -> bool {
        if let Some((at, was)) = self.last {
            if now.saturating_duration_since(at) < BEAT {
                return self.hung;
            }
            self.hung = doing.iter().zip(was).any(|(d, w)| d.is_some() && *d == w);
        }
        self.last = Some((now, doing));
        self.hung
    }
}

/// How long the answer to a ping waits for what came before it to go in, on a
/// client whose input helper takes its input: a button takes Windows 20 ms.
/// The next ping's answer tells of what takes longer.
const ANSWER_WAIT: Duration = Duration::from_millis(300);

/// Whether the injector hangs, as a ping came; the commands it leaves
/// waiting are then dropped if the input goes elsewhere meanwhile.
fn hangs(beat: &mut Beat, cmds: &CmdSender, direct: Option<&dyn DirectMotion>) -> bool {
    let was = beat.hung;
    let doing = [cmds.waiting(), direct.and_then(|d| d.working()), None];
    let hung = beat.hangs(doing, Instant::now());
    if hung != was {
        cmds.set_hung(hung);
        log(if hung {
            "the injector does not get on: not answering the server's pings"
        } else {
            "the injector gets on again"
        });
    }
    hung
}

/// How long nothing at all has to have come, on a connection the server
/// pings five times a second while it has the input, for what comes then to
/// be looked at first (see [`Late`]).
const LATE_AFTER: Duration = Duration::from_millis(400);

/// [`LATE_AFTER`] while the cursor is elsewhere, with a ping a second: the
/// `Enter` that ends the pause may be as old as what comes after it.
const LATE_ENTER_AFTER: Duration = Duration::from_millis(1500);

/// Finds when the server told of all that is held, on a new connection of the
/// input helper: it does so right behind the first `Enter`, and its pings come
/// on the same channel. Its thread may be at one that is due just then, before
/// what the `Enter` is followed by: the second one is behind all of that.
#[derive(Default)]
struct Told {
    /// How many pings came since the first `Enter`; `None` before that.
    pings: Option<u8>,
}

impl Told {
    /// Whether `msg` says so: once on each connection.
    fn by(&mut self, msg: &Msg) -> bool {
        match (msg, &mut self.pings) {
            (Msg::Enter { .. }, pings) => {
                pings.get_or_insert(0);
                false
            }
            (Msg::Ping { .. }, Some(n)) if *n < 2 => {
                *n += 1;
                *n == 2
            }
            _ => false,
        }
    }
}

/// Finds what is out of date after this side, or its connection, hung: the
/// input went over to the client's other connection meanwhile, and the keys
/// before that would go in beside what the user types there now. What comes
/// after the pause waits until the server answers a ping, a round trip.
#[derive(Default)]
struct Late {
    /// The cursor is on this connection.
    here: bool,
    last: Option<Instant>,
    /// How many such pings went, and whether the last waits for its answer.
    asked: u16,
    waits: bool,
    /// What came since.
    came: Vec<Msg>,
}

impl Late {
    /// `msg` came, on a connection of a client whose helper takes its input
    /// (`helped`) or not: what goes on now into `ready`, and the ping to
    /// send, if any.
    fn came(
        &mut self,
        msg: Msg,
        helped: bool,
        now: Instant,
        ready: &mut VecDeque<Msg>,
    ) -> Option<Msg> {
        let after = if self.here {
            LATE_AFTER
        } else {
            LATE_ENTER_AFTER
        };
        let paused = self
            .last
            .replace(now)
            .is_some_and(|at| now.saturating_duration_since(at) >= after);
        if self.waits
            && msg
                == (Msg::Pong {
                    t_us: self.asked.into(),
                })
        {
            self.waits = false;
            let mut came = std::mem::take(&mut self.came);
            drop_late(&mut came);
            came.iter().for_each(|m| self.follow(m));
            ready.extend(came);
            return None;
        }
        let mut ask = None;
        if !self.waits && helped && paused {
            self.waits = true;
            self.asked = self.asked.checked_add(1).unwrap_or(1);
            ask = Some(Msg::Ping {
                t_us: self.asked.into(),
            });
        }
        // Answered as they come: the server is to know this side is back. But
        // not ahead of what waits: the answer says that this went in, and
        // nobody would put it in were this side gone before that.
        if self.waits && (!matches!(msg, Msg::Ping { .. }) || !self.came.is_empty()) {
            self.came.push(msg);
            return ask;
        }
        self.follow(&msg);
        ready.push_back(msg);
        ask
    }

    /// The ping that waits for its answer, or 0.
    fn asks(&self) -> u16 {
        if self.waits { self.asked } else { 0 }
    }

    fn follow(&mut self, msg: &Msg) {
        match msg {
            Msg::Enter { .. } => self.here = true,
            Msg::Leave | Msg::Turn { mine: false } | Msg::Helper(HelperNote::Kept) => {
                self.here = false;
            }
            _ => {}
        }
    }
}

/// Drops the keys, buttons and wheel of `came` that came before the input
/// went over to the client's other connection.
fn drop_late(came: &mut Vec<Msg>) {
    let Some(over) = came
        .iter()
        .rposition(|m| matches!(m, Msg::Helper(HelperNote::Kept) | Msg::Turn { mine: false }))
    else {
        return;
    };
    let mut i = 0;
    came.retain(|m| {
        i += 1;
        i > over
            || !matches!(
                m,
                Msg::Key { .. } | Msg::Button { .. } | Msg::ButtonAt { .. } | Msg::Wheel { .. }
            )
    });
}

/// Says that offer `seq` of the server has no clipboard to go on.
fn not_put(seq: u32, offered: &Offered) {
    log(format!(
        "clipboard {seq} from the server: {}; not put here, the clipboard is not shared on this desktop",
        offered.describe()
    ));
}

/// Reads control messages until the channel ends; returns why.
#[allow(clippy::too_many_arguments)]
fn control_loop(
    reader: &mut InputReader,
    out: &Sender<Out>,
    cmds: &CmdSender,
    clip: Option<&ClipLink>,
    drag: &DragCtl,
    last_drag: &AtomicU64,
    drag_out: &mut DragOut,
    order: &Mutex<Order>,
    reading: &Reading,
    pointer: &Pointer,
    direct: Option<&dyn DirectMotion>,
    helped: &Helped,
) -> String {
    let mut ignored_kinds: Vec<&'static str> = Vec::new();
    let mut joiner = ClipJoiner::new();
    let mut inject = Injecting {
        cmds,
        direct,
        order,
        pointer,
        now: Vec::new(),
        path: Vec::new(),
        entered: None,
    };
    let (mut beat, mut late) = (Beat::default(), Late::default());
    let mut told = Told::default();
    helped.heard().came(Instant::now());
    let mut ready = VecDeque::new();
    let acks = reader.acks();
    // At work until it waits for a message.
    let count = || helped.control.fetch_add(1, Ordering::AcqRel);
    count();
    let mut next = || {
        count();
        let msg = reader.recv();
        count();
        msg
    };
    loop {
        let again = ready.pop_front();
        let fresh = again.is_none();
        let msg = match again.map_or_else(&mut next, Ok) {
            Ok(m) => m,
            Err(proto::ProtoError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return CLOSED.into();
            }
            Err(proto::ProtoError::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return "nothing comes from the server any more".into();
            }
            Err(e) => return e.to_string(),
        };
        if fresh {
            let now = Instant::now();
            helped.heard().came(now);
            let ask = late.came(msg, helped.on(), now, &mut ready);
            // In datagrams too: a control channel held up is what may have
            // had nothing come.
            acks.ask(late.asks());
            if let Some(ping) = ask {
                let _ = acks.send();
                log("nothing came for a while: asking whether the input is still this side's");
                if out.send(Out::Send(ping)).is_err() {
                    return "writer stopped".into();
                }
            }
            continue;
        }
        // Its place was behind another message ([`proto::Tail`]): it asks
        // and answers nothing.
        if let Msg::Ping { t_us } | Msg::Pong { t_us } = msg
            && t_us == proto::TAIL_PING
        {
            continue;
        }
        let msg = match msg {
            Msg::ClipPart {
                seq,
                offset,
                total,
                data,
            } => {
                let len = data.len() as u32;
                let whole = match joiner.part_whole(seq, offset, total, &data) {
                    Ok(w) => w,
                    Err(e) => return format!("bad clipboard part: {e}"),
                };
                if out.send(Out::Send(Msg::ClipAck { len })).is_err() {
                    return "writer stopped".into();
                }
                match (whole, clip) {
                    (Some(w), Some(link)) => link.offer(w.seq(), w),
                    (Some(w), None) => not_put(w.seq(), &w.into()),
                    (None, _) => {}
                }
                continue;
            }
            Msg::ClipAck { len } => {
                if out.send(Out::Acked(len)).is_err() {
                    return "writer stopped".into();
                }
                continue;
            }
            m => m,
        };
        let msg = match (msg, clip) {
            (Msg::ClipOffer { seq, .. }, Some(_)) if joiner.cleared(seq) => {
                log(format!(
                    "clipboard {seq} from the server: emptied there before it came, dropped"
                ));
                continue;
            }
            (Msg::ClipOffer { seq, formats }, Some(link)) => {
                link.offer(seq, formats);
                continue;
            }
            (Msg::ClipOffer { seq, formats }, None) => {
                not_put(seq, &formats.into());
                continue;
            }
            (Msg::ClipClear { seq }, Some(link)) => {
                if joiner.clear(seq) {
                    log(format!(
                        "clipboard {seq} from the server: emptied there while coming, dropped"
                    ));
                } else {
                    link.clear(seq);
                }
                continue;
            }
            (m, _) => m,
        };
        let button = match &msg {
            Msg::Button { button, down } => Some((*button, *down, None)),
            Msg::ButtonAt {
                button, down, at, ..
            } => Some((*button, *down, Some((at.x, at.y)))),
            _ => None,
        };
        match button {
            Some((_, true, at)) => drag_out.press(at),
            Some((button, false, at)) => drag_out.let_go(button, at),
            None => {}
        }
        // A button that says where it was made goes in there.
        let mut placed = false;
        let msg = match msg {
            Msg::ButtonAt {
                button,
                down,
                count,
                at,
                before,
                trail,
            } => {
                // A server that sends this sends `DragFiles` before the
                // press of a drag, so the drag core need not keep a press
                // back for one: it does not past another command.
                let _ = drag.cmd(Cmd::Motion(at.into()));
                let c = Cmd::Button { button, down };
                let mut first = true;
                let place = |o: &mut Order, path: &mut Vec<Pos>| {
                    if std::mem::take(&mut first) {
                        o.before_button((button, down, count), at, before, &trail, path);
                    } else {
                        o.after_button(path);
                    }
                };
                // A drag going on has the button go through it below, which
                // may take a while; the motions wait for it.
                placed = !drag.idle();
                let msg = Msg::Button { button, down };
                if !placed {
                    drag_out.msg(&msg, &clip);
                }
                reading.catch_up(order, before, trail.len());
                if !inject.put((!placed).then_some(c), place) {
                    return "injector stopped".into();
                }
                if !placed {
                    continue;
                }
                msg
            }
            m => m,
        };
        if let Msg::Late {
            word,
            first,
            presses,
        } = &msg
        {
            // As for a `ButtonAt`: no press is kept back for a drag. One going
            // on here has the buttons, and none go in past it.
            if let Some(at) = inject.entered {
                let _ = drag.cmd(Cmd::Motion(at));
            }
            // The helper: what came on a connection before this one is in
            // first, and the count tells of it.
            let ready = drag.idle() && (!helped.helper || cmds.settled(ANSWER_WAIT));
            let went = ready
                .then(|| {
                    direct.and_then(|d| d.helper_put_in(helped.helper, *word, *first, presses))
                })
                .flatten();
            // The helper goes on with the word: it counts from the last that
            // went in, and all of them when that is not known.
            let last = first.saturating_add(presses.len() as u64).saturating_sub(1);
            let counted = went.map_or(last, |w| w.clamp(first.saturating_sub(1), last));
            let counts = (helped.helper && !presses.is_empty()).then_some((*word, counted));
            let went = if helped.helper { Some(counted) } else { went };
            let steps = late::steps(*first, presses, went);
            if presses.is_empty() {
                // Only its moves may still come.
                if went.is_some() && !inject.late(&steps, counts) {
                    return "injector stopped".into();
                }
                continue;
            }
            let goes = presses.len() - late::there(*first, presses.len(), went);
            if helped.helper {
                // Not how many: they may have been typed on a UAC prompt.
                log(format!(
                    "input was yet to be answered for as the helper's connection ended: {}",
                    match goes {
                        0 => "none goes in here, as it went in or it is not known which did",
                        _ => "what did not go in does here, where the same window is there",
                    }
                ));
            } else {
                log(format!(
                    "the input helper had yet to answer for {} key(s), button(s) and wheel turn(s): \
                     {}",
                    presses.len(),
                    match went {
                        Some(_) => format!("{goes} of them go in here"),
                        None => "none go in here, as it does not say which went in, or another \
                                 window is in front"
                            .into(),
                    }
                ));
            }
            for step in &steps {
                drag_out.msg(&step.msg(), &clip);
            }
            if !inject.late(&steps, counts) {
                return "injector stopped".into();
            }
            continue;
        }
        if drag_out.msg(&msg, &clip) {
            continue;
        }
        match &msg {
            Msg::DragFiles { transfer_id, names } => {
                let dir = clip
                    .and_then(ClipLink::files)
                    .map(|f| f.dir_of(*transfer_id));
                last_drag.store(*transfer_id, Ordering::Release);
                drag.files(*transfer_id, names, dir.as_deref());
                helped.look();
                continue;
            }
            Msg::DragCancel { transfer_id } => {
                drag.server_cancel(*transfer_id);
                continue;
            }
            _ => {}
        }
        match &msg {
            Msg::Enter { x, y } => {
                if let Some(d) = direct {
                    d.helper_settles();
                }
                log(format!("enter at ({x}, {y})"));
            }
            Msg::Leave => log("leave"),
            Msg::Turn { mine: false } => {
                log("the input goes to this client's other connection: letting go of what is held")
            }
            Msg::Helper(HelperNote::Kept) => {
                log("the input goes to this client's other connection, with what is held")
            }
            // One that says what is in front does so while the two take
            // turns too.
            Msg::Ping { .. } if helped.on() || helped.proof.is_some() => {
                let watched = helped.pings().came(Instant::now());
                if watched {
                    helped.look();
                }
            }
            _ => {}
        }
        if helped.helper && told.by(&msg) && !cmds.all_told() {
            return "injector stopped".into();
        }
        match &msg {
            // Unanswered, the server sends the input to the other side.
            Msg::Ping { .. } if helped.on() && hangs(&mut beat, cmds, direct) => {}
            // The answer says that what came before went in, also what went
            // through the queue as the injector was busy.
            Msg::Ping { .. } if helped.on() && !cmds.settled(ANSWER_WAIT) => {}
            Msg::Ping { t_us } => {
                if out.send(Out::Send(Msg::Pong { t_us: *t_us })).is_err() {
                    return "writer stopped".into();
                }
            }
            Msg::Bye => return SAID_BYE.into(),
            _ => {}
        }
        if let Msg::Helper(note) = msg
            && note != HelperNote::Kept
        {
            // The drag has no say in it. The injector hears of it before
            // the turn is asked for as it goes now, and looks where the
            // input goes.
            if let Some(c) = command_of(&msg)
                && cmds.send(c).is_err()
            {
                return "injector stopped".into();
            }
            if let HelperNote::On | HelperNote::Off = note {
                let on = note == HelperNote::On;
                log(if on {
                    "the input helper takes this client's input, whatever window is in front"
                } else {
                    "the input helper takes turns with this client's input again"
                });
                if cmds.send(Cmd::Turn).is_err() {
                    return "injector stopped".into();
                }
                helped.set(on);
            }
            if note == HelperNote::AskFront(0) {
                helped.fronts.fetch_add(1, Ordering::AcqRel);
                helped.look();
            } else if let HelperNote::AskFront(n) = note {
                let own = direct.and_then(|d| d.own_front());
                let ms = |d: Duration| u32::try_from(d.as_millis()).unwrap_or(u32::MAX).max(1);
                let front = Msg::Helper(HelperNote::Front {
                    n,
                    own_ms: own.map_or(0, |own| ms(own.one)),
                    only_ms: own.map_or(0, |own| ms(own.only)),
                });
                if out.send(Out::Send(front)).is_err() {
                    return "writer stopped".into();
                }
            }
            if let HelperNote::Rate { hz, live } = note {
                helped.set_rate(Some(if live { Rate::Live(hz) } else { Rate::Last(hz) }));
            }
            if let HelperNote::Proven(known) = note {
                proved(helped.proof.as_deref(), known);
                if !known {
                    return OTHER_KEY.into();
                }
            }
            continue;
        }
        match command_of(&msg) {
            Some(c) => {
                if let Some(c) = drag.cmd(c)
                    && !inject.command(c)
                {
                    return "injector stopped".into();
                }
            }
            None => {
                let k = kind(&msg);
                if !matches!(msg, Msg::Ping { .. } | Msg::Pong { .. } | Msg::Turn { .. })
                    && !ignored_kinds.contains(&k)
                {
                    log(format!("ignoring {k} messages"));
                    ignored_kinds.push(k);
                }
            }
        }
        if placed && !inject.put(None, |o, path| o.after_button(path)) {
            return "injector stopped".into();
        }
    }
}

/// What the writer thread sends.
enum Out {
    Send(Msg),
    /// A clipboard offer waits in the [`ClipSlot`].
    Clip,
    /// The server read this many more bytes of clipboard parts.
    Acked(u32),
    /// All before this was written: said to the one who waits for it.
    Written(mpsc::SyncSender<()>),
    /// The connection closes: the writer ends.
    Stop,
}

/// The newest clipboard offer (seq, formats) not yet taken by the writer.
type ClipSlot = Mutex<Option<(u32, Formats)>>;

/// Writes what `out` brings, and the clipboard in parts between it, until the
/// connection ends ([`Out::Stop`]). A failed write shuts the connection
/// down, which ends the control loop too: that reads the end of a connection
/// closed in order, so why it broke off is left in `broke` before. Of a reset
/// only one of the two hears. A message with nothing after it
/// gets a ping behind it (see [`proto::Tail`]). Waits for `out` without a
/// timeout, unless that is due or clipboard parts are ready to go.
fn writer_loop(
    mut writer: ConnWriter,
    out: &Receiver<Out>,
    slot: &ClipSlot,
    stop: &AtomicBool,
    broke: &OnceLock<String>,
) {
    let mut clip = ClipSender::new();
    let mut tail = proto::Tail::default();
    #[cfg(windows)]
    let mut fine = FineTimer::new(timer_period);
    while !stop.load(Ordering::Relaxed) {
        // A millisecond is one only with the fine timer.
        #[cfg(windows)]
        fine.hold(tail.due().is_some());
        let got = if clip.ready() {
            out.recv_timeout(Duration::ZERO)
        } else if let Some(at) = tail.due() {
            out.recv_timeout(at.saturating_duration_since(Instant::now()))
        } else {
            out.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        let msg = match got {
            Ok(Out::Stop) => return,
            Ok(Out::Send(m)) => Some(m),
            Ok(Out::Clip) => {
                let offer = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some((seq, formats)) = offer
                    && let Err(e) = clip.offer(seq, formats)
                {
                    log(format!("clipboard {seq} not sent: {e}"));
                }
                None
            }
            Ok(Out::Acked(len)) => {
                clip.acked(len);
                None
            }
            Ok(Out::Written(told)) => {
                let _ = told.send(());
                None
            }
            Err(RecvTimeoutError::Timeout) => clip.next().or_else(|| tail.take(Instant::now())),
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if let Some(m) = msg {
            if let Err(e) = writer.send(&m) {
                let why = format!("sending {}: {e}", kind(&m));
                log(why.clone());
                let _ = broke.set(why);
                let _ = writer.shutdown();
                return;
            }
            tail.wrote(&m, Instant::now());
        }
    }
}

/// Per-second motion counts for the log.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MotionStats {
    /// Positions taken, of accepted datagrams and of those lost before them.
    pub accepted: u64,
    /// Those of them that came with a later datagram only, their own lost or
    /// late.
    pub made_up: u64,
    /// Accepted but at the position of the one before: the server sends a
    /// resting cursor's last position again. Not counted in the rate.
    pub repeated: u64,
    /// Accepted but replaced by a newer one already waiting in the socket.
    pub superseded: u64,
    pub stale: u64,
    pub bad: u64,
    /// Times the motion thread woke from a [`MOTION_POLL_MOVING`] wait.
    pub brief_wakes: u64,
    /// Time spent in those waits and what followed them.
    pub brief: Duration,
}

impl MotionStats {
    /// The log line for one interval, `None` when nothing happened.
    pub fn line(&self, secs: f64) -> Option<String> {
        if *self == MotionStats::default() {
            return None;
        }
        let moves = self.accepted.saturating_sub(self.repeated);
        let rate = (moves as f64 / secs.max(1e-3)).round() as u64;
        let mut line = format!(
            "motion {rate}/s (repeated {}, superseded {}, dropped stale {}, bad {})",
            self.repeated, self.superseded, self.stale, self.bad
        );
        if self.made_up > 0 {
            line.push_str(&format!(", {} made up for", self.made_up));
        }
        if self.brief_wakes > 0 {
            let wakes = self.brief_wakes as f64 / self.brief.as_secs_f64().max(1e-3);
            line.push_str(&format!(
                ", woke {}/s waiting {} ms",
                wakes.round() as u64,
                MOTION_POLL_MOVING.as_millis()
            ));
        }
        Some(line)
    }
}

/// How many of `path` (oldest first) are at the position of the one before
/// them, `before` being the last of the previous read.
fn repeats<P: Copy + PartialEq>(before: Option<P>, path: &[P]) -> u64 {
    let mut prev = before;
    path.iter().filter(|&&p| prev.replace(p) == Some(p)).count() as u64
}

/// Whether `read` (oldest first) goes anywhere from `last`, which becomes
/// its newest position.
fn moves_on(last: &mut Option<Pos>, read: &[Motion]) -> bool {
    let from = *last;
    *last = read.last().map(|&m| m.into()).or(from);
    read.iter().any(|&m| Some(m.into()) != from)
}

/// Holds the system timer at 1 ms through `set` while the pointer moves
/// here, so the motion socket's 1 ms receive timeout is not rounded up to
/// the default tick (15.6 ms on Windows). A hold is let go once: when the
/// pointer rests, or when this is dropped as the motion thread ends.
#[cfg(any(windows, test))]
struct FineTimer<F: FnMut(bool) -> bool> {
    /// Asks for (true) or lets go of (false) the 1 ms timer; true when done.
    set: F,
    held: bool,
}

#[cfg(any(windows, test))]
impl<F: FnMut(bool) -> bool> FineTimer<F> {
    fn new(set: F) -> Self {
        FineTimer { set, held: false }
    }

    fn hold(&mut self, on: bool) {
        if on != self.held {
            let done = (self.set)(on);
            self.held = on && done;
        }
    }
}

#[cfg(any(windows, test))]
impl<F: FnMut(bool) -> bool> Drop for FineTimer<F> {
    fn drop(&mut self) {
        self.hold(false);
    }
}

/// `timeBeginPeriod(1)` or `timeEndPeriod(1)`; false (logged) when refused.
#[cfg(windows)]
fn timer_period(fine: bool) -> bool {
    use windows_sys::Win32::Media::{TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod};
    // SAFETY: plain calls with a number; every begin is matched by one end
    // (see `FineTimer`).
    let r = unsafe {
        if fine {
            timeBeginPeriod(1)
        } else {
            timeEndPeriod(1)
        }
    };
    if r != TIMERR_NOERROR {
        let call = if fine {
            "timeBeginPeriod"
        } else {
            "timeEndPeriod"
        };
        log(format!("motion: {call}(1) failed ({r})"));
    }
    r == TIMERR_NOERROR
}

/// How long the motion thread waits for the next datagram: briefly while the
/// pointer moves here, long otherwise, so an idle client or one whose pointer
/// is on another screen does not wake a thousand times a second.
fn motion_wait(last_motion: Option<Instant>, now: Instant) -> Duration {
    match last_motion {
        Some(t) if now.saturating_duration_since(t) < MOVING_FOR => MOTION_POLL_MOVING,
        _ => MOTION_POLL,
    }
}

/// Whether a datagram is waiting, after at most `wait`.
///
/// Linux waits in `poll`, on a high-resolution timer: the socket's receive
/// timeout counts whole timer ticks plus one, so 1 ms became about 2 ms, long
/// enough for the processor to reach a deep idle state again.
#[cfg(target_os = "linux")]
fn ready_within(rx: &MotionReceiver, wait: Duration) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut fds = [PollFd::new(rx.socket(), PollFlags::IN)];
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: wait.subsec_nanos().into(),
    };
    matches!(poll(&mut fds, Some(&timeout)), Ok(n) if n > 0)
}

/// Windows waits in `WSAPoll`: a `recv` with a 1 ms receive timeout at times
/// came back only after about 12 ms (16 ms at the default timer), leaving the
/// datagrams that arrived meanwhile in the socket that long. One that came
/// as a timeout ended was lost (see [`proto::sock::readable_within`]).
#[cfg(windows)]
fn ready_within(rx: &MotionReceiver, wait: Duration) -> bool {
    proto::sock::readable_within(rx.socket(), wait)
}

/// Elsewhere the socket's receive timeout does the waiting.
#[cfg(not(any(target_os = "linux", windows)))]
fn ready_within(_: &MotionReceiver, _: Duration) -> bool {
    true
}

/// What to log of the first motion of a connection, which came from
/// `from` while the keepalives go to `server` from the same socket: a
/// firewall that lets the motion in only as an answer to them (Windows, for
/// a program no rule lets in) drops it when it comes from anywhere else.
fn first_motion_note(from: SocketAddr, server: SocketAddr) -> String {
    if from == server {
        format!("the first motion came from {from}, where the keepalives go")
    } else {
        format!(
            "the first motion came from {from}, not from {server}, where the keepalives go: \
             a firewall that takes the motion only as an answer to them drops it"
        )
    }
}

/// Whether `e`, from a read of the motion socket, says only that no motion
/// came: the wait ran out, or (Windows) a keepalive was refused with an
/// ICMP message, which the next read reports as `WSAECONNRESET`, while the
/// server was away or starting again. The server takes it the same way.
fn nothing_came(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::ConnectionReset
    )
}

fn lock_keepalive(m: &Mutex<MotionSender>) -> MutexGuard<'_, MotionSender> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How long an input helper that ends waits for its last word to the server
/// to be written ([`Connection::leaves`]).
const LEAVES_WAIT: Duration = Duration::from_millis(200);

/// The `y` of a beat: this side gets on (`gets_on`), and what the input
/// helper vouches for (`own`, see [`Helped::keepalive_own`]); 0 when it says
/// neither, and nothing goes.
fn beat_y(gets_on: bool, own: i32) -> i32 {
    let beat = if gets_on { proto::KEEPALIVE_BEAT } else { 0 };
    beat | own
}

/// The `x` of the keepalives: they ask for positions with fractions where
/// the injector puts them in, and for strokes whatever the injector, and say
/// whether this side takes `Msg::Helper`.
fn keepalive_x(direct: Option<&dyn DirectMotion>) -> i32 {
    let fractions = if direct.is_some_and(|d| d.fractions()) {
        proto::KEEPALIVE_FRACTIONS
    } else {
        0
    };
    let helper = if direct.is_some_and(|d| d.helper_notes()) {
        proto::KEEPALIVE_HELPER | proto::KEEPALIVE_LATE
    } else {
        0
    };
    fractions | proto::KEEPALIVE_STROKES | helper
}

/// Whether the motion thread took what came, for the control thread to tell
/// before a button: this side held up (the computer busy, say) during a
/// stroke, both have it all at once when it goes on, and a button that went
/// in first would leave out what its trail does not hold.
struct Reading {
    /// The motion's.
    socket: UdpSocket,
    /// From taking a datagram off the socket until what came went in.
    at_it: AtomicBool,
    /// Whether the control thread waits for that (see [`Reading::catch_up`]),
    /// and that thread: the lock is taken only while one does.
    awaited: AtomicBool,
    waits: Mutex<Option<Thread>>,
    /// How often that looks for itself: [`CATCH_UP_LOOK`].
    look: Duration,
}

/// How long a button waits at most for the motions made before it.
const CATCH_UP: Duration = Duration::from_millis(100);

/// How often it looks for itself whether they went in, or are lost: the
/// motion thread wakes it when they did.
const CATCH_UP_LOOK: Duration = Duration::from_millis(1);

impl Reading {
    fn new(socket: UdpSocket) -> Reading {
        Reading {
            socket,
            at_it: AtomicBool::new(false),
            awaited: AtomicBool::new(false),
            waits: Mutex::new(None),
            look: CATCH_UP_LOOK,
        }
    }

    fn at_it(&self, on: bool) {
        // In one order with `awaited`: whoever waits either finds this off
        // or is found here.
        self.at_it.store(on, Ordering::SeqCst);
        if !on
            && self.awaited.load(Ordering::SeqCst)
            && let Some(t) = &*self.waits.lock().unwrap_or_else(|e| e.into_inner())
        {
            t.unpark();
        }
    }

    /// Whether a button waits for what is still to be read: that goes in
    /// then without a wait for what is in already. A Mac that took 0.1 s for
    /// each move had the button go in after [`CATCH_UP`], and a circle of its
    /// stroke was missing.
    fn awaited(&self) -> bool {
        self.awaited.load(Ordering::SeqCst)
    }

    /// Waits, if the stroke lacks positions a button does not bring along
    /// (see [`Order::lacks`]), for as long as the motion thread may still
    /// have them, up to [`CATCH_UP`]. Lost ones are not waited for.
    fn catch_up(&self, order: &Mutex<Order>, before: u64, trail: usize) {
        let lacks = || lock_order(order).lacks(before, trail);
        if !lacks() {
            return;
        }
        let waits = |t| *self.waits.lock().unwrap_or_else(|e| e.into_inner()) = t;
        waits(Some(thread::current()));
        self.awaited.store(true, Ordering::SeqCst);
        let until = Instant::now() + CATCH_UP;
        let mut done = false;
        while lacks() && Instant::now() < until {
            let nothing =
                !proto::sock::has_waiting(&self.socket) && !self.at_it.load(Ordering::SeqCst);
            if nothing && done {
                break;
            }
            let looked = Instant::now();
            thread::park_timeout(self.look);
            // Twice, a while apart, as the thread may just have taken the
            // last one.
            done = nothing && looked.elapsed() >= self.look;
        }
        self.awaited.store(false, Ordering::SeqCst);
        waits(None);
    }
}

#[allow(clippy::too_many_arguments)]
fn motion_loop(
    mut rx: MotionReceiver,
    reading: &Reading,
    keepalive: &Mutex<MotionSender>,
    acks: &InputAcks,
    server: SocketAddr,
    cmds: CmdSender,
    direct: Option<Arc<dyn DirectMotion>>,
    order: &Mutex<Order>,
    pointer: &Pointer,
    out: &Sender<Out>,
    helped: &Helped,
    stop: &AtomicBool,
) {
    proto::prio::raise_current_thread_aside("motion in");
    if let Err(e) = rx.socket().set_read_timeout(Some(MOTION_POLL)) {
        log(format!("motion socket: {e}"));
        return;
    }
    let mut next_keepalive = Instant::now();
    let mut first_waits = KEEPALIVE_FIRST.iter().map(|&ms| Duration::from_millis(ms));
    let keepalive_x = keepalive_x(direct.as_deref());
    let mut stats = MotionStats::default();
    let mut interval_start = Instant::now();
    let (mut stale_seen, mut bad_seen) = (0, 0);
    let mut last_motion = None;
    match rx.socket().local_addr() {
        Ok(at) => log(format!(
            "motion: keepalives from {at} to {server}, motion taken on {at}"
        )),
        Err(e) => log(format!("motion socket: {e}")),
    }
    let mut first = true;
    // The positions of a read, and those of them to put in, kept from read
    // to read.
    let (mut read, mut path) = (Vec::new(), Vec::new());
    let mut waiting = Waiting::default();
    // Motions wait for a button (see [`Order::waits`]).
    let mut waits = false;
    // More waits to be read, and what went in was not waited for (see
    // [`DirectMotion::settle`]).
    let (mut more, mut unsettled) = (false, false);
    let settle = || {
        direct
            .as_ref()
            .is_none_or(|d| d.settle(&|| reading.awaited()))
    };
    // The newest position put in, and the newest read, to tell the server's
    // repeats apart.
    let (mut last_pos, mut last_read) = (None, None);
    #[cfg(not(target_os = "linux"))]
    let mut wait = MOTION_POLL;
    #[cfg(windows)]
    let mut fine = FineTimer::new(timer_period);
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= next_keepalive {
            // With the cursor elsewhere no beat goes: these say what the
            // input helper vouches for.
            let y = helped.keepalive_own(now);
            if let Err(e) = lock_keepalive(keepalive).send(keepalive_x, y) {
                log(format!("motion keepalive: {e}"));
            }
            if let Err(e) = acks.send() {
                log(format!("input keepalive: {e}"));
            }
            next_keepalive = now + first_waits.next().unwrap_or(KEEPALIVE_EVERY);
        }
        let want =
            motion_wait(last_motion, now).min((next_keepalive - now).max(2 * MOTION_POLL_MOVING));
        // At rest the receive timeout does the waiting, but on Windows.
        let arrived = if want == MOTION_POLL && !cfg!(windows) {
            true
        } else {
            ready_within(&rx, want)
        };
        #[cfg(not(target_os = "linux"))]
        if want != wait {
            #[cfg(windows)]
            fine.hold(want == MOTION_POLL_MOVING);
            // On Windows `ready_within` waits; the receive timeout stays at
            // the idle wait.
            #[cfg(not(windows))]
            if let Err(e) = rx.socket().set_read_timeout(Some(want)) {
                log(format!("motion socket: {e}"));
            }
            wait = want;
        }
        let nothing = || io::ErrorKind::TimedOut.into();
        let got = if !arrived {
            Err(nothing())
        } else {
            // No wait for another one after one it drops: as often as those
            // come, this thread sends its keepalives and hears that it is to
            // stop.
            rx.recv_one().and_then(|got| got.ok_or_else(nothing))
        };
        match got {
            Ok((m, from)) => {
                reading.at_it(true);
                if first {
                    first = false;
                    log(first_motion_note(from, server));
                }
                let came = Instant::now();
                acks.heard();
                took(&rx, m, &mut read);
                let mut superseded = 0;
                loop {
                    let until = Instant::now() + READ_STEP;
                    superseded += drain_waiting(&mut rx, &mut waiting, &mut read, until);
                    more = Instant::now() >= until && proto::sock::has_waiting(rx.socket());
                    let idle = || cmds.button_held() && direct.as_ref().is_some_and(|d| d.idle());
                    if !more || came.elapsed() >= READ_ON || idle() {
                        break;
                    }
                }
                stats.accepted += read.len() as u64;
                stats.superseded += superseded;
                stats.made_up += read.len() as u64 - 1 - superseded;
                if take_probes(&mut read) {
                    let _ = out.send(Out::Send(Msg::Helper(HelperNote::Hears)));
                }
                // The server's repeats of a resting cursor's position do
                // not have this thread wake that often again.
                if moves_on(&mut last_read, &read) {
                    last_motion = Some(came);
                }
            }
            Err(e) if nothing_came(&e) => {}
            Err(e) => {
                log(format!("motion socket: {e}"));
                thread::sleep(Duration::from_millis(100));
            }
        }
        if !read.is_empty() || waits {
            if more && unsettled {
                settle();
            }
            let put = put_in(direct.as_deref(), &cmds, order, &mut path, |o, path| {
                o.moved(&read, path);
                waits = o.waits();
                stats.repeated += repeats(last_pos, path);
                if let Some(&p) = path.last() {
                    last_pos = Some(p);
                    pointer.moved(p.x, p.y);
                }
            });
            if !put {
                return;
            }
            read.clear();
            unsettled |= !path.is_empty();
        }
        reading.at_it(false);
        // With more to read, that is done meanwhile.
        if unsettled && !std::mem::take(&mut more) {
            unsettled = !settle();
        }
        if want == MOTION_POLL_MOVING {
            stats.brief_wakes += 1;
            stats.brief += now.elapsed();
        }
        let elapsed = interval_start.elapsed();
        if elapsed >= STATS_EVERY {
            stats.stale = rx.dropped_stale() - stale_seen;
            stats.bad = rx.dropped_bad() - bad_seen;
            (stale_seen, bad_seen) = (rx.dropped_stale(), rx.dropped_bad());
            if let Some(line) = stats.line(elapsed.as_secs_f64())
                && proto::status::verbose()
            {
                log(line);
            }
            stats = MotionStats::default();
            interval_start = Instant::now();
        }
    }
}

/// Puts in the positions `decide` puts into `path` (oldest first): the newest
/// alone, unless a button is held and more came at once (held up on a
/// wireless network, say): then all of them, for the injector to keep as many
/// as its shape takes without holding the newest up much (see
/// [`crate::inject::pick`]), so a stroke in a paint program keeps its shape.
/// Injected right here when nothing sent before waits for the injector
/// thread; queued behind it otherwise. False when the injector is gone.
fn put_in(
    direct: Option<&dyn DirectMotion>,
    cmds: &CmdSender,
    order: &Mutex<Order>,
    path: &mut Vec<Pos>,
    mut decide: impl FnMut(&mut Order, &mut Vec<Pos>),
) -> bool {
    let decide = &mut |o: &mut Order, path: &mut Vec<Pos>| {
        decide(o, path);
        if !cmds.button_held() {
            path.drain(..path.len().saturating_sub(1));
        }
    };
    match direct {
        Some(d) => d.motions(order, cmds, path, decide),
        None => queue_motions(order, cmds, path, decide),
    }
}

/// Takes the motions that move nothing ([`proto::MOTION_PROBE`]) out of
/// `read`; whether there were any.
fn take_probes(read: &mut Vec<Motion>) -> bool {
    let probe = |m: &Motion| (m.x, m.y) == (proto::MOTION_PROBE, proto::MOTION_PROBE);
    if !read.iter().any(probe) {
        return false;
    }
    read.retain(|m| !probe(m));
    true
}

/// Adds `m`, which `rx` just accepted, to `read`, after the positions lost
/// before it that it makes up for.
fn took(rx: &MotionReceiver, m: Motion, read: &mut Vec<Motion>) {
    read.extend_from_slice(rx.passed());
    read.push(m);
}

/// How long the motion thread reads on while more waits, before it puts in
/// what it has: read more slowly than they come, on a busy computer, they
/// never end, and the cursor stood still for as long (1.5 s seen on macOS at
/// 8000 Hz). All that waits after a second held up takes less.
const READ_ON: Duration = Duration::from_millis(50);

/// How often the motion thread, reading on, looks whether what it put in of a
/// stroke is done (see [`DirectMotion::idle`]) and more may go in. The window
/// server of macOS took 0.2 to 0.4 ms for each move, so a button behind 1.2 s
/// of a stroke that waited went in after both 50 ms of reading and 50 ms of
/// that.
const READ_STEP: Duration = Duration::from_millis(1);

/// Reads whatever accepted datagrams are already waiting, their positions
/// into `read` behind those there (see [`took`]), and returns how many; with
/// `waiting` to read them to. Past `until` the rest is left for the next
/// call.
fn drain_waiting(
    rx: &mut MotionReceiver,
    waiting: &mut Waiting,
    read: &mut Vec<Motion>,
    until: Instant,
) -> u64 {
    let mut superseded = 0;
    loop {
        let more = loop {
            let Some(buf) = waiting.room() else {
                break true;
            };
            match recv_waiting(rx.socket(), buf) {
                Some(n) => waiting.came(n),
                None => break false,
            }
            // After each: one alone took 10 ms on a computer that busy.
            if Instant::now() >= until {
                break false;
            }
        };
        superseded += rx.accept_waiting(waiting, read);
        if !more {
            return superseded;
        }
    }
}

/// Reads a datagram already waiting into `buf` with `MSG_DONTWAIT`; its
/// length, or `None` when none waits or the read failed.
///
/// That reads without waiting while the socket stays blocking for the next
/// wait in [`motion_loop`]: one `recvfrom` per waiting datagram and one that
/// finds none, where switching the socket to non-blocking and back cost two
/// more system calls per motion.
#[cfg(target_os = "linux")]
fn recv_waiting(socket: &UdpSocket, buf: &mut [u8]) -> Option<usize> {
    use rustix::net::{RecvFlags, recv};
    recv(socket, buf, RecvFlags::DONTWAIT).ok().map(|(n, _)| n)
}

/// Reads a datagram already waiting into `buf` with `MSG_DONTWAIT`; its
/// length, or `None` when none waits or the read failed.
#[cfg(target_os = "macos")]
fn recv_waiting(socket: &UdpSocket, buf: &mut [u8]) -> Option<usize> {
    use std::ffi::{c_int, c_void};
    use std::os::fd::AsRawFd;
    /// `MSG_DONTWAIT` of `<sys/socket.h>`.
    const MSG_DONTWAIT: c_int = 0x80;
    unsafe extern "C" {
        fn recv(socket: c_int, buffer: *mut c_void, length: usize, flags: c_int) -> isize;
    }
    // SAFETY: an open socket, and a buffer of `buf.len()` bytes that lives
    // through the call.
    let n = unsafe {
        recv(
            socket.as_raw_fd(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            MSG_DONTWAIT,
        )
    };
    usize::try_from(n).ok()
}

/// Reads a datagram already waiting into `buf`; its length, or `None` when
/// none waits or the read failed.
///
/// Windows has no `MSG_DONTWAIT`: asking how much waiting data there is
/// (`FIONREAD`) and reading only then costs one system call per motion,
/// where switching the socket to non-blocking and back cost three.
#[cfg(windows)]
fn recv_waiting(socket: &UdpSocket, buf: &mut [u8]) -> Option<usize> {
    // Does not block: a datagram is waiting, and this thread is its only
    // reader.
    proto::sock::has_waiting(socket)
        .then(|| socket.recv(buf).ok())
        .flatten()
}

/// Reads a datagram already waiting into `buf`; its length, or `None` when
/// none waits or the read failed.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn recv_waiting(socket: &UdpSocket, buf: &mut [u8]) -> Option<usize> {
    socket.set_nonblocking(true).ok()?;
    let n = socket.recv(buf).ok();
    let _ = socket.set_nonblocking(false);
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_not_told_of_is_doubted_only_after_a_lost_connection() {
        let (tx, rx) = crate::inject::cmd_channel();
        assert!(tx.all_told());
        assert_eq!(rx.try_iter().count(), 0);
        tx.send(Cmd::Lost).unwrap();
        assert!(tx.all_told() && tx.all_told());
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [Cmd::Lost, Cmd::Doubted]);
    }

    #[test]
    fn the_second_ping_behind_the_first_enter_says_that_all_held_was_told() {
        let (enter, ping) = (Msg::Enter { x: 1, y: 1 }, Msg::Ping { t_us: 7 });
        let mut told = Told::default();
        let mut by = |m: &Msg| told.by(m);
        assert!(!by(&ping) && !by(&ping), "before it");
        assert!(!by(&enter) && !by(&ping));
        assert!(!by(&Msg::Leave) && !by(&enter));
        assert!(by(&ping));
        assert!(
            !by(&ping) && !by(&enter) && !by(&ping) && !by(&ping),
            "once"
        );
    }

    #[test]
    fn the_first_motion_from_elsewhere_than_the_keepalives_go_is_told() {
        let server: SocketAddr = "192.0.2.5:24900".parse().unwrap();
        assert_eq!(
            first_motion_note(server, server),
            "the first motion came from 192.0.2.5:24900, where the keepalives go"
        );
        for other in ["192.0.2.5:61946", "192.0.2.6:24900"] {
            let note = first_motion_note(other.parse().unwrap(), server);
            assert!(
                note.starts_with(&format!(
                    "the first motion came from {other}, not from 192.0.2.5:24900"
                )),
                "{note}"
            );
        }
    }

    #[test]
    fn a_refused_keepalive_is_no_motion_and_not_a_failure() {
        use io::ErrorKind::*;
        // WSAECONNRESET after an ICMP refusal, as Windows reports it.
        #[cfg(windows)]
        {
            let reset = io::Error::from_raw_os_error(10054);
            assert_eq!(reset.kind(), ConnectionReset);
            assert!(nothing_came(&reset));
        }
        for kind in [WouldBlock, TimedOut, ConnectionReset] {
            assert!(nothing_came(&kind.into()), "{kind:?}");
        }
        for kind in [ConnectionRefused, PermissionDenied, Other] {
            assert!(!nothing_came(&kind.into()), "{kind:?}");
        }
    }
    use crate::inject::Rect;

    #[test]
    fn the_motion_thread_wakes_often_only_while_the_pointer_moves() {
        let now = Instant::now();
        assert_eq!(motion_wait(None, now), MOTION_POLL);
        assert_eq!(motion_wait(Some(now), now), MOTION_POLL_MOVING);
        let recent = now - Duration::from_millis(500);
        assert_eq!(motion_wait(Some(recent), now), MOTION_POLL_MOVING);
        let idle = now - MOVING_FOR;
        assert_eq!(motion_wait(Some(idle), now), MOTION_POLL);
    }

    #[test]
    fn a_resting_cursors_position_sent_again_is_no_motion() {
        let at = |x, index| Motion {
            seq: index as u32,
            index,
            t_us: 0,
            x,
            y: 5,
            frac: (0, 0),
            held: false,
            count: 0,
        };
        let mut last = None;
        assert!(moves_on(&mut last, &[at(5, 0)]));
        assert!(!moves_on(&mut last, &[at(5, 1), at(5, 2)]));
        assert!(!moves_on(&mut last, &[]));
        assert!(moves_on(&mut last, &[at(5, 3), at(6, 4)]));
        assert!(moves_on(&mut last, &[at(5, 5), at(6, 6)]));
        assert!(!moves_on(&mut last, &[at(6, 7)]));
    }
    use proto::{BUTTON_LEFT, MotionDrop, MotionFilter};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    /// A motion receiver on loopback, the key its server side seals with, and
    /// a socket to send from.
    fn motion_pair() -> (MotionReceiver, proto::MotionKey, UdpSocket, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            Conn::server(s, "pw", server_id()).unwrap()
        });
        let client = Conn::client(std::net::TcpStream::connect(addr).unwrap(), "pw", None).unwrap();
        let server = server.join().unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = udp.local_addr().unwrap();
        udp.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let rx = client.motion_receiver(udp);
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        (rx, server.udp_tx_key(), tx, to)
    }

    /// Drains until `done` holds or a second has passed, adding up what each
    /// drain passed over and the positions each found into `path`. A
    /// datagram sent on loopback can still be on its way when `send_to`
    /// returns (seen on macOS), so one drain may find only part of what was
    /// sent.
    fn drain_until(
        rx: &mut MotionReceiver,
        first: (i32, i32),
        path: &mut Vec<(i32, i32)>,
        done: impl Fn(&MotionReceiver, (i32, i32)) -> bool,
    ) -> ((i32, i32), u64) {
        let (latest, superseded, fine) =
            drain_fine_until(rx, first.into(), |rx, at| done(rx, at.whole()));
        path.clear();
        path.extend(fine.iter().map(|p| p.whole()));
        (latest.whole(), superseded)
    }

    /// [`drain_until`] with the fractions.
    fn drain_fine_until(
        rx: &mut MotionReceiver,
        first: Pos,
        done: impl Fn(&MotionReceiver, Pos) -> bool,
    ) -> (Pos, u64, Vec<Pos>) {
        let deadline = Instant::now() + Duration::from_secs(1);
        let (mut latest, mut superseded, mut path) = (first, 0, vec![first]);
        loop {
            let mut read = Vec::new();
            superseded += drain_waiting(rx, &mut Waiting::default(), &mut read, deadline);
            path.extend(read.into_iter().map(Pos::from));
            latest = path.last().copied().unwrap_or(latest);
            if done(rx, latest) || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        (latest, superseded, path)
    }

    #[test]
    fn a_drain_ends_though_more_keeps_coming() {
        // On a busy computer some are still on their way when they are read.
        let whole = (0..5).any(|_| a_drain_ends_with_all_there());
        assert!(whole, "never all of them, one at a time");
    }

    fn a_drain_ends_with_all_there() -> bool {
        const SENT: i32 = 200;
        let (mut rx, key, tx, to) = motion_pair();
        for i in 0..SENT {
            tx.send_to(&key.seal(i as u64, 0, i, 1), to).unwrap();
        }
        thread::sleep(Duration::from_millis(50));
        let mut read = Vec::new();
        let mut drain = |read: &mut Vec<Motion>| {
            drain_waiting(&mut rx, &mut Waiting::default(), read, Instant::now())
        };
        let first = drain(&mut read);
        // The rest is there for the next ones, in order.
        for _ in 1..SENT {
            drain(&mut read);
        }
        let xs: Vec<i32> = read.iter().map(|m| m.x).collect();
        let whole = first == 1 && xs == (0..SENT).collect::<Vec<_>>();
        if !whole {
            eprintln!("{first} by the first, then {xs:?}");
        }
        whole
    }

    #[test]
    fn drain_takes_both_kinds_of_datagram_with_their_fractions() {
        let (mut rx, key, tx, to) = motion_pair();
        for p in [
            &key.seal_fine(0, 0, 10, 1, (128, 0))[..],
            &key.seal(1, 0, 11, 1),
            &key.seal_fine(2, 0, 11, 1, (3, 250)),
        ] {
            tx.send_to(p, to).unwrap();
        }
        let (first, _) = rx.recv().unwrap();
        let fine = |x, y, frac| Pos { x, y, frac };
        let all_in = |_: &MotionReceiver, at: Pos| at == fine(11, 1, (3, 250));
        let (latest, superseded, path) = drain_fine_until(&mut rx, first.into(), all_in);
        assert_eq!(superseded, 2);
        assert_eq!(latest, fine(11, 1, (3, 250)));
        assert_eq!(
            path,
            [
                fine(10, 1, (128, 0)),
                Pos::new(11, 1),
                fine(11, 1, (3, 250))
            ]
        );
        assert_eq!(repeats(None, &path), 0, "another fraction is no repeat");
    }

    #[test]
    fn drain_keeps_the_newest_accepted_and_leaves_the_socket_blocking() {
        let (mut rx, key, tx, to) = motion_pair();
        // Sent: 0, 2, a late 1, garbage, 3, 3 again, 4.
        for p in [
            &key.seal(0, 0, 10, 1)[..],
            &key.seal(2, 0, 12, 1),
            &key.seal(1, 0, 11, 1),
            &[7u8; 5],
            &key.seal(3, 0, 13, 1),
            &key.seal(3, 0, 13, 1),
            &key.seal(4, 0, 14, 1),
        ] {
            tx.send_to(p, to).unwrap();
        }
        let (first, _) = rx.recv().unwrap();
        assert_eq!((first.seq, first.x), (0, 10));
        let all_in = |rx: &MotionReceiver, at: (i32, i32)| {
            at == (14, 1) && (rx.dropped_stale(), rx.dropped_bad()) == (2, 1)
        };
        let mut path = Vec::new();
        assert_eq!(
            drain_until(&mut rx, (first.x, first.y), &mut path, all_in),
            ((14, 1), 3)
        );
        assert_eq!((rx.dropped_stale(), rx.dropped_bad()), (2, 1));
        assert_eq!(path, [(10, 1), (12, 1), (13, 1), (14, 1)]);

        // Nothing waiting: the drain returns at once.
        let t = Instant::now();
        let mut fine = Vec::new();
        assert_eq!(
            drain_waiting(&mut rx, &mut Waiting::default(), &mut fine, t + READ_ON),
            0
        );
        assert_eq!(fine, []);
        assert!(
            t.elapsed() < Duration::from_millis(100),
            "{:?}",
            t.elapsed()
        );

        // The socket still waits (up to its read timeout) for the next one.
        let t = Instant::now();
        let e = rx.recv().unwrap_err();
        assert!(
            matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
            "{e}"
        );
        assert!(
            t.elapsed() >= Duration::from_millis(200),
            "{:?}",
            t.elapsed()
        );

        // Newer ones after a drain are taken, older ones still dropped.
        tx.send_to(&key.seal(4, 0, 0, 0), to).unwrap();
        tx.send_to(&key.seal(6, 0, 16, 1), to).unwrap();
        tx.send_to(&key.seal(5, 0, 15, 1), to).unwrap();
        let (m, _) = rx.recv().unwrap();
        assert_eq!((m.seq, m.x), (6, 16));
        let all_in = |rx: &MotionReceiver, _: (i32, i32)| rx.dropped_stale() == 4;
        assert_eq!(
            drain_until(&mut rx, (m.x, m.y), &mut Vec::new(), all_in),
            ((16, 1), 0)
        );
        assert_eq!((rx.dropped_stale(), rx.dropped_bad()), (4, 1));
    }

    #[test]
    fn stats_line_only_with_activity() {
        assert_eq!(MotionStats::default().line(1.0), None);
        let s = MotionStats {
            accepted: 503,
            repeated: 3,
            superseded: 3,
            stale: 2,
            bad: 1,
            ..MotionStats::default()
        };
        assert_eq!(
            s.line(0.5).unwrap(),
            "motion 1000/s (repeated 3, superseded 3, dropped stale 2, bad 1)"
        );
        let waking = MotionStats {
            accepted: 3,
            repeated: 3,
            brief_wakes: 640,
            brief: Duration::from_millis(10_000),
            ..MotionStats::default()
        };
        assert_eq!(
            waking.line(1.0).unwrap(),
            "motion 0/s (repeated 3, superseded 0, dropped stale 0, bad 0), woke 64/s waiting 1 ms"
        );
    }

    #[test]
    fn a_position_sent_again_counts_as_repeated_not_as_a_move() {
        assert_eq!(repeats(None, &[(5, 5)]), 0);
        assert_eq!(repeats(Some((5, 5)), &[(5, 5)]), 1);
        assert_eq!(repeats(Some((5, 5)), &[(6, 5)]), 0);
        assert_eq!(repeats(Some((1, 1)), &[(2, 2), (2, 2), (3, 3), (3, 3)]), 2);
        assert_eq!(repeats(Some((2, 2)), &[(2, 2), (3, 3), (2, 2)]), 1);
        assert_eq!(repeats::<Pos>(None, &[]), 0);
    }

    #[test]
    fn the_fine_timer_is_let_go_once_for_each_hold() {
        use std::cell::RefCell;
        let calls = RefCell::new(Vec::new());
        {
            let mut t = FineTimer::new(|on| {
                calls.borrow_mut().push(on);
                true
            });
            t.hold(false);
            t.hold(true);
            t.hold(true);
            t.hold(false);
            t.hold(false);
            t.hold(true);
        }
        assert_eq!(*calls.borrow(), [true, false, true, false]);

        let calls = RefCell::new(Vec::new());
        {
            let mut t = FineTimer::new(|on| {
                calls.borrow_mut().push(on);
                !on
            });
            t.hold(true);
        }
        assert_eq!(*calls.borrow(), [true], "a refused hold is not let go");
    }

    #[test]
    fn control_messages_map_to_commands() {
        assert_eq!(
            command_of(&Msg::Enter { x: 1, y: 2 }),
            Some(Cmd::Enter { x: 1, y: 2 })
        );
        assert_eq!(command_of(&Msg::Leave), Some(Cmd::Leave));
        assert_eq!(
            command_of(&Msg::Wheel { dx: 0, dy: -120 }),
            Some(Cmd::Wheel { dx: 0, dy: -120 })
        );
        assert_eq!(command_of(&Msg::Ping { t_us: 1 }), None);
        assert_eq!(command_of(&Msg::Bye), None);
        // The input goes to the client's other connection: let go of what
        // is held, without the cover a Leave puts up.
        assert_eq!(
            command_of(&Msg::Turn { mine: false }),
            Some(Cmd::Disconnected)
        );
        assert_eq!(command_of(&Msg::Turn { mine: true }), None);
    }

    /// The key every fake server here proves; the clients expect it.
    fn server_id() -> &'static proto::Identity {
        static ID: std::sync::OnceLock<proto::Identity> = std::sync::OnceLock::new();
        ID.get_or_init(|| proto::Identity::generate().unwrap())
    }

    fn pinned() -> proto::Trust {
        proto::Trust::Pinned(server_id().fingerprint())
    }

    fn no_sink() -> Beginner {
        Beginner::start(Arc::new(Mutex::new(Box::new(drag::NoSink)))).unwrap()
    }

    fn screen() -> Screen {
        Screen::new(vec![Rect {
            x: 0,
            y: 0,
            w: 1280,
            h: 800,
        }])
        .unwrap()
    }

    /// A test run again in a process of its own whose standard error takes no
    /// more text, as a terminal stopped with Ctrl-S: the other tests write
    /// to theirs.
    #[cfg(unix)]
    mod stuck_stderr {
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
    fn input_goes_to_the_injector_while_the_log_cannot_be_written() {
        if stuck_stderr::again(
            "session::tests::input_goes_to_the_injector_while_the_log_cannot_be_written",
        ) {
            return;
        }
        proto::log::start();
        let (listener, _udp) = loopback_ports();
        let cfg = ClientConfig {
            server: listener.local_addr().unwrap().into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "t".into(),
        };
        let (cmd_tx, cmds) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        thread::spawn(move || {
            let inj = InjectorHandle {
                cmds: cmd_tx.into(),
                direct: None,
                clip: None,
            };
            serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
        });
        let mut conn = accept(&listener);
        thread::sleep(Duration::from_millis(300));
        stuck_stderr::stick();
        let started = Instant::now();
        conn.send(&Msg::Enter { x: 0, y: 400 }).unwrap();
        conn.send(&Msg::Key {
            code: 30,
            down: true,
        })
        .unwrap();
        let key = loop {
            match cmds.recv_timeout(Duration::from_secs(5)) {
                Ok(Cmd::Key { code: 30, down }) => break down,
                Ok(_) => {}
                Err(e) => stuck_stderr::end(false, &format!("no key: {e}")),
            }
        };
        let took = started.elapsed();
        stuck_stderr::end(
            key && took < Duration::from_secs(1),
            &format!("the key after {took:?}"),
        );
    }

    /// A fake server: checks Hello, learns the motion address from the
    /// second keepalive, as if the first was lost, then plays Enter, motion,
    /// a button, a key and Leave, and hangs up. `went_in` returns once the
    /// client put in the Enter, and then the last motion, or late enough.
    /// Returns the Hello it got and the Pong.
    fn fake_server(listener: TcpListener, udp: UdpSocket, went_in: impl Fn(Cmd)) -> (Msg, Msg) {
        let (s, _) = listener.accept().unwrap();
        let mut conn = Conn::server(s, "pw", server_id()).unwrap();
        let hello = conn.recv().unwrap();
        conn.send(&Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id: 7,
            app: proto::APP_VERSION.into(),
        })
        .unwrap();
        let mut filter = MotionFilter::new(conn.udp_rx_key());
        let mut buf = [0u8; 64];
        let mut lost = None;
        let peer = loop {
            let (n, from) = udp.recv_from(&mut buf).unwrap();
            match filter.open(&buf[..n]) {
                Ok(m) => {
                    assert_eq!((m.x, m.y), (proto::KEEPALIVE_STROKES, 0));
                    let first = *lost.get_or_insert(m.index);
                    if m.index != first {
                        break from;
                    }
                    udp.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
                }
                // `BadTag`: what the client says of the input datagrams, to
                // a server that does not know them.
                Err(MotionDrop::Stale | MotionDrop::BadTag) => {}
                Err(e) => panic!("keepalive rejected: {e:?}"),
            }
        };
        let mut motion = conn.motion_sender(udp, peer);
        conn.send(&Msg::Enter { x: 0, y: 400 }).unwrap();
        went_in(Cmd::Enter { x: 0, y: 400 });
        for i in 1..=50 {
            motion.send(i * 10, 400).unwrap();
        }
        went_in(Cmd::Motion(Pos::new(500, 400)));
        conn.send(&Msg::Button {
            button: BUTTON_LEFT,
            down: true,
        })
        .unwrap();
        conn.send(&Msg::Key {
            code: 30,
            down: true,
        })
        .unwrap();
        conn.send(&Msg::Ping { t_us: 99 }).unwrap();
        let pong = conn.recv().unwrap();
        conn.send(&Msg::Leave).unwrap();
        thread::sleep(Duration::from_millis(100));
        (hello, pong)
    }

    /// For [`fake_server`] where nothing tells what went in.
    fn a_while(_: Cmd) {
        thread::sleep(Duration::from_millis(200));
    }

    /// A loopback TCP listener and a UDP socket on the same port, as the
    /// server has them: the client sends its motion to the server's port.
    /// The port the system picks for TCP may be taken for UDP (by another
    /// test process); then another one is tried.
    fn loopback_ports() -> (TcpListener, UdpSocket) {
        for i in 0..100 {
            // Windows gives out TCP ports in order and refuses one in a
            // range it keeps for itself (Hyper-V, WinNAT) with an access
            // error. Such a range of UDP can be longer than the tries, so
            // every other try starts from a port UDP is given.
            let both = if i % 2 == 0 {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                UdpSocket::bind(listener.local_addr().unwrap()).map(|udp| (listener, udp))
            } else {
                let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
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

    /// The first datagram to `udp` under the key of `filter`, and where it
    /// came from. The port may have been that of a test before, whose client
    /// still sends there, under a key of its own.
    fn first_to(udp: &UdpSocket, filter: &mut MotionFilter) -> (Motion, SocketAddr) {
        let (since, mut buf) = (Instant::now(), [0u8; 64]);
        loop {
            let (n, from) = udp.recv_from(&mut buf).unwrap();
            match filter.open(&buf[..n]) {
                Ok(m) => return (m, from),
                Err(e) => assert!(since.elapsed() < Duration::from_secs(10), "only {e:?}"),
            }
        }
    }

    #[test]
    fn what_the_server_says_of_itself_stays_on_its_line_of_the_log() {
        let server = "192.0.2.1:24900";
        let line =
            |app: &str| connected_line(server, 7, app, proto::Cipher::Aes256Gcm, (1280, 800));
        assert_eq!(
            line("0.3.3"),
            "connected to 192.0.2.1:24900 (session 0000000000000007, Floe 0.3.3, AES-256-GCM), \
             sent screen 1280x800"
        );
        let forged = line(&format!(
            "1\n[   1.000] forged \u{202e}{}",
            "x".repeat(100_000)
        ));
        assert!(!forged.contains(['\n', '\u{202e}']), "{forged}");
        assert!(forged.contains("Floe 1\\n[   1.000] forged"), "{forged}");
        assert!(forged.len() < 600, "{}", forged.len());
    }

    #[test]
    fn the_version_the_server_says_is_kept_short_and_plain() {
        let (listener, _udp) = loopback_ports();
        let cfg = ClientConfig {
            server: listener.local_addr().unwrap().into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let status = Arc::new(Status::new());
        let (ev_tx, ev_rx) = mpsc::channel();
        let client = {
            let (status, ev_tx) = (status.clone(), ev_tx.clone());
            let (cmd_tx, _cmd_rx) = mpsc::channel();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &status, &ev_tx, &ev_rx)
            })
        };
        let (s, _) = listener.accept().unwrap();
        let mut conn = Conn::server(s, "pw", server_id()).unwrap();
        assert!(matches!(conn.recv().unwrap(), Msg::Hello { .. }));
        conn.send(&Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id: 1,
            app: format!("1\n\u{202e}{}", "x".repeat(1000)),
        })
        .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let app = loop {
            if let Some((_, app)) = status.snapshot().peer_apps.pop() {
                break app;
            }
            assert!(Instant::now() < end, "not connected");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(app, format!("1  {}", "x".repeat(proto::APP_MAX - 3)));
        ev_tx.send(Event::Stop).unwrap();
        client.join().unwrap().unwrap();
    }

    /// The next message of the client other than a ping behind one before.
    fn next(conn: &mut Conn) -> Msg {
        loop {
            let m = conn.recv().unwrap();
            if !matches!(m, Msg::Ping { t_us } if t_us == proto::TAIL_PING) {
                return m;
            }
        }
    }

    /// A connection read on a thread of its own, to wait for a message for a
    /// while: a read that times out may lose what came (see
    /// [`proto::ConnReader::set_read_timeout`]).
    struct Aside(mpsc::Receiver<Result<Msg, ProtoError>>, proto::ConnWriter);

    impl Aside {
        fn new(conn: Conn) -> Self {
            conn.set_read_timeout(None).unwrap();
            let (mut reader, writer) = conn.split();
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                loop {
                    let r = reader.recv();
                    let over = r.is_err();
                    if tx.send(r).is_err() || over {
                        return;
                    }
                }
            });
            Self(rx, writer)
        }

        fn send(&mut self, msg: &Msg) -> Result<(), ProtoError> {
            self.1.send(msg)
        }

        /// What comes within `wait`.
        fn within(&self, wait: Duration) -> Option<Msg> {
            match self.0.recv_timeout(wait) {
                Ok(r) => Some(r.expect("the connection ended")),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(e) => panic!("the connection ended: {e}"),
            }
        }
    }

    /// A server that answers the client's pings, as the real one does: after a
    /// while with nothing of it the client asks, and keeps what came until the
    /// answer is there. What came while a command was waited for is kept.
    struct Answers(Aside, VecDeque<Msg>);

    impl Answers {
        fn read(&mut self, wait: Duration) -> Option<Msg> {
            loop {
                match self.0.within(wait)? {
                    Msg::Ping { t_us } if t_us == proto::TAIL_PING => {}
                    Msg::Ping { t_us } => self.0.send(&Msg::Pong { t_us }).unwrap(),
                    m => return Some(m),
                }
            }
        }

        fn within(&mut self, wait: Duration) -> Option<Msg> {
            self.1.pop_front().or_else(|| self.read(wait))
        }

        fn next(&mut self) -> Msg {
            self.within(Duration::from_secs(5)).expect("nothing came")
        }

        /// The next command of the client is `cmd`, which is put in.
        fn took(&mut self, rx: &crate::inject::CmdReceiver, cmd: Cmd) {
            let end = Instant::now() + Duration::from_secs(5);
            let got = loop {
                if let Ok(got) = rx.recv_timeout(Duration::from_millis(5)) {
                    break got;
                }
                assert!(Instant::now() < end, "no {cmd:?}");
                let m = self.read(Duration::ZERO);
                self.1.extend(m);
            };
            assert_eq!(got, cmd);
            rx.applied(1);
        }
    }

    /// The server of `cfg`, connected to.
    fn reach(cfg: &ClientConfig) -> (TcpStream, SocketAddr) {
        Dialer::default().connect(&cfg.server, &|| false).unwrap()
    }

    /// Accepts the client's next connection and answers its Hello. One it
    /// gave up before it said anything, as it does where connecting takes too
    /// long, is not that.
    fn accept(listener: &TcpListener) -> Conn {
        let s = loop {
            let (s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            if !matches!(s.peek(&mut [0]), Ok(0)) {
                break s;
            }
        };
        let mut conn = Conn::server(s, "pw", server_id()).unwrap();
        assert!(matches!(conn.recv().unwrap(), Msg::Hello { .. }));
        conn.send(&Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id: 1,
            app: proto::APP_VERSION.into(),
        })
        .unwrap();
        conn
    }

    #[test]
    fn the_clipboard_follows_each_connection_and_is_released_at_the_end() {
        use crate::cliplink::tests::{Boxed, FakeClipboard, text};
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let fake = FakeClipboard::default();
        let link = Arc::new(ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap());
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: Some(link),
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };

        let mut first = accept(&listener);
        first
            .send(&Msg::ClipOffer {
                seq: 4,
                formats: text("from the server"),
            })
            .unwrap();
        assert_eq!(fake.wait_sets(1), vec![text("from the server")]);
        fake.change(text("copied here"));
        assert_eq!(
            first.recv().unwrap(),
            Msg::ClipOffer {
                seq: 0,
                formats: text("copied here")
            }
        );
        drop(first);

        let mut second = accept(&listener);
        second.send(&Msg::Ping { t_us: 1 }).unwrap();
        assert_eq!(second.recv().unwrap(), Msg::Pong { t_us: 1 });
        fake.change(text("copied again"));
        assert_eq!(
            second.recv().unwrap(),
            Msg::ClipOffer {
                seq: 1,
                formats: text("copied again")
            }
        );

        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
        // The setter lets the clipboard go on its own thread, not waited for.
        for _ in 0..500 {
            if *fake.dropped.lock().unwrap() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(*fake.dropped.lock().unwrap());
        assert_eq!(fake.wait_sets(1).len(), 1);
    }

    #[test]
    fn an_emptied_clipboard_is_emptied_on_the_other_side() {
        use crate::cliplink::tests::{Boxed, FakeClipboard, text};
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let fake = FakeClipboard::default();
        let link = Arc::new(ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap());
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: Some(link),
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };

        let mut server = accept(&listener);
        server
            .send(&Msg::ClipOffer {
                seq: 4,
                formats: text("from the server"),
            })
            .unwrap();
        assert_eq!(fake.wait_sets(1), vec![text("from the server")]);
        server.send(&Msg::ClipClear { seq: 4 }).unwrap();
        assert_eq!(fake.wait_sets(2)[1], Formats::new());

        fake.change(text("copied here"));
        assert_eq!(
            server.recv().unwrap(),
            Msg::ClipOffer {
                seq: 0,
                formats: text("copied here")
            }
        );
        // The backend reports what it sent gone with an empty list.
        fake.change(Formats::new());
        assert_eq!(server.recv().unwrap(), Msg::ClipClear { seq: 0 });

        // A large offer the server empties while its parts are on the way:
        // the parts after the ClipClear are not put together.
        let big = vec![(clip::MIME_TEXT.to_owned(), vec![b'p'; 1 << 20])];
        let mut parts = proto::ClipSender::new();
        parts.offer(5, big).unwrap();
        let mut sent = 0;
        while let Some(m) = parts.next() {
            if sent == 3 {
                server.send(&Msg::ClipClear { seq: 5 }).unwrap();
            }
            if let Msg::ClipPart { data, .. } = &m {
                parts.acked(data.len() as u32);
            }
            server.send(&m).unwrap();
            sent += 1;
        }
        assert!(sent > 3, "{sent}");
        server
            .send(&Msg::ClipOffer {
                seq: 6,
                formats: text("after"),
            })
            .unwrap();
        assert_eq!(
            fake.wait_sets(3),
            vec![text("from the server"), Formats::new(), text("after")]
        );

        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn status_follows_the_connection_and_a_quit_releases_and_returns() {
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let status = Arc::new(Status::new());
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let status = status.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: None,
                };
                let r = serve(&cfg, screen(), &inj, &status, &ev_tx, &ev_rx);
                (r, Instant::now())
            })
        };
        let mut conn = accept(&listener);
        conn.send(&Msg::Enter { x: 1, y: 2 }).unwrap();
        conn.send(&Msg::Key {
            code: 30,
            down: true,
        })
        .unwrap();
        // The ping behind another message is not answered.
        conn.send(&Msg::Ping {
            t_us: proto::TAIL_PING,
        })
        .unwrap();
        conn.send(&Msg::Ping { t_us: 5 }).unwrap();
        assert_eq!(conn.recv().unwrap(), Msg::Pong { t_us: 5 });
        let snap = status.snapshot();
        assert_eq!(snap.state, proto::status::LinkState::Connected);
        assert_eq!(snap.peer, addr.to_string());

        let asked = Instant::now();
        status.request_quit();
        // As the server does, close the connection once the client has
        // closed its side: on Windows the client's read waits for that, a
        // shutdown of its own does not end it.
        let server_side = thread::spawn(move || while conn.recv().is_ok() {});
        let (r, ended) = client.join().unwrap();
        let _ = server_side.join();
        assert!(r.is_ok(), "{r:?}");
        // The motion thread notices the stop within one MOTION_POLL.
        let took = ended - asked;
        assert!(took < MOTION_POLL + QUIT_POLL * 5, "{took:?}");
        let got: Vec<Cmd> = cmd_rx.try_iter().collect();
        assert_eq!(
            got,
            vec![
                Cmd::Enter { x: 1, y: 2 },
                Cmd::Key {
                    code: 30,
                    down: true
                },
                Cmd::Disconnected,
                Cmd::Disconnected,
            ]
        );
    }

    #[test]
    fn common_connect_failures_are_told_apart() {
        let io = |k: io::ErrorKind| ClientError::Io(k.into());
        let proto_io = |k: io::ErrorKind| ClientError::Proto(ProtoError::Io(k.into()));
        let cases = [
            (io(io::ErrorKind::ConnectionRefused), Failure::Refused),
            (io(io::ErrorKind::TimedOut), Failure::TimedOut),
            (proto_io(io::ErrorKind::WouldBlock), Failure::TimedOut),
            (io(io::ErrorKind::HostUnreachable), Failure::Unreachable),
            (io(io::ErrorKind::NetworkUnreachable), Failure::Unreachable),
            (proto_io(io::ErrorKind::UnexpectedEof), Failure::Closed),
            (io(io::ErrorKind::ConnectionReset), Failure::Closed),
            (
                ClientError::Proto(ProtoError::SecretMismatch),
                Failure::SecretMismatch,
            ),
            (ClientError::Proto(ProtoError::BadMagic), Failure::NotFloe),
            (io(io::ErrorKind::PermissionDenied), Failure::Other),
            (ClientError::Protocol("x".into()), Failure::Other),
            (
                ClientError::Proto(ProtoError::VersionMismatch { ours: 7, theirs: 8 }),
                Failure::Other,
            ),
        ];
        for (e, want) in cases {
            assert_eq!(failure_of(&e), want, "{e}");
        }
    }

    #[test]
    fn a_failed_connect_shows_as_an_error_until_it_connects() {
        // A port nothing listens on: the local end of a connection, held for
        // the test, so no other test or program can take it to listen on.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let held = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _other_end = listener.accept().unwrap();
        drop(listener);
        let addr = held.local_addr().unwrap();
        let status = Arc::new(Status::new());
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let status = status.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &status, &ev_tx, &ev_rx)
            })
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while status.snapshot().state != proto::status::LinkState::Error {
            assert!(Instant::now() < deadline, "no error shown");
            thread::sleep(Duration::from_millis(20));
        }
        let snap = status.snapshot();
        assert!(
            snap.error
                .starts_with(&format!("Cannot connect to {addr}: ")),
            "{}",
            snap.error
        );
        assert_eq!(snap.failure, Failure::Refused, "{}", snap.error);
        assert_eq!(snap.peer, "");
        status.request_quit();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn serves_a_session_and_reports_disconnect() {
        let (listener, udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || fake_server(listener, udp, a_while));

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                serve(
                    &cfg,
                    screen(),
                    &InjectorHandle {
                        cmds: cmd_tx.into(),
                        direct: None,
                        clip: None,
                    },
                    &Status::new(),
                    &ev_tx,
                    &ev_rx,
                )
            })
        };
        let (hello, pong) = server.join().unwrap();
        assert_eq!(
            hello,
            Msg::Hello {
                version: PROTOCOL_VERSION,
                screen_w: 1280,
                screen_h: 800,
                name: "test-desk".into(),
                scale_pct: 100,
                monitors: vec![proto::Monitor {
                    x: 0,
                    y: 0,
                    w: 1280,
                    h: 800
                }],
                app: proto::APP_VERSION.into(),
                helper: false,
            }
        );
        assert_eq!(pong, Msg::Pong { t_us: 99 });

        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !got.contains(&Cmd::Disconnected) && Instant::now() < deadline {
            if let Ok(c) = cmd_rx.recv_timeout(Duration::from_millis(100)) {
                got.push(c);
            }
        }
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());

        let motions: Vec<(i32, i32)> = got
            .iter()
            .filter_map(|c| match c {
                Cmd::Motion(p) => Some(p.whole()),
                _ => None,
            })
            .collect();
        assert_eq!(motions.last(), Some(&(500, 400)), "{got:?}");
        assert!(motions.windows(2).all(|w| w[0].0 < w[1].0), "{motions:?}");
        let others: Vec<Cmd> = got
            .into_iter()
            .filter(|c| !matches!(c, Cmd::Motion { .. }))
            .collect();
        assert_eq!(
            others,
            vec![
                Cmd::Enter { x: 0, y: 400 },
                Cmd::Button {
                    button: BUTTON_LEFT,
                    down: true
                },
                Cmd::Key {
                    code: 30,
                    down: true
                },
                Cmd::Leave,
                Cmd::Disconnected,
            ]
        );
    }

    #[test]
    fn drag_messages_reach_the_drag_out_before_the_button_up_behind_them() {
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };
        let mut conn = accept(&listener);
        conn.send(&Msg::DragExits {
            exits: vec![proto::DragExit {
                monitor: 0,
                side: 0,
            }],
        })
        .unwrap();
        // No drag is over a border here (and no source on this system):
        // the crossing is called off, before the button-up goes in.
        conn.send(&Msg::DragSend { transfer_id: 5 }).unwrap();
        conn.send(&Msg::Button {
            button: BUTTON_LEFT,
            down: false,
        })
        .unwrap();
        conn.send(&Msg::Ping { t_us: 2 }).unwrap();
        assert_eq!(next(&mut conn), Msg::DragCancel { transfer_id: 5 });
        assert_eq!(next(&mut conn), Msg::Pong { t_us: 2 });
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
        let got: Vec<Cmd> = cmd_rx.try_iter().collect();
        assert_eq!(
            got,
            vec![
                Cmd::Button {
                    button: BUTTON_LEFT,
                    down: false
                },
                Cmd::Disconnected,
                Cmd::Disconnected,
            ]
        );
    }

    /// An injector whose motions wait until the test opens it.
    struct Gate(Mutex<bool>, std::sync::Condvar);

    impl DirectMotion for Gate {
        fn motions(
            &self,
            order: &Mutex<Order>,
            _: &CmdSender,
            path: &mut Vec<Pos>,
            decide: &mut dyn FnMut(&mut Order, &mut Vec<Pos>),
        ) -> bool {
            decide(&mut lock_order(order), path);
            let shut = self.0.lock().unwrap();
            drop(self.1.wait_while(shut, |shut| *shut).unwrap());
            true
        }
    }

    #[test]
    fn a_lost_connection_lets_go_before_its_threads_end_and_again_after() {
        let (listener, udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || fake_server(listener, udp, a_while));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let cmds = CmdSender::from(cmd_tx);
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        // The motion thread is held in its first motion, so the connection
        // cannot finish closing.
        let gate = Arc::new(Gate(Mutex::new(true), std::sync::Condvar::new()));
        let client = {
            let (ev_tx, cmds, gate) = (ev_tx.clone(), cmds.clone(), gate.clone());
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds,
                    direct: Some(gate),
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };
        server.join().unwrap();
        let mut got = Vec::new();
        while let Ok(c) = cmd_rx.recv_timeout(Duration::from_secs(2)) {
            got.push(c);
            if c == Cmd::Disconnected {
                break;
            }
        }
        let early = got.last() == Some(&Cmd::Disconnected);
        // What the closing threads still bring in.
        let late = Cmd::Key {
            code: 42,
            down: true,
        };
        cmds.send(Cmd::Enter { x: 0, y: 0 }).unwrap();
        cmds.send(late).unwrap();
        *gate.0.lock().unwrap() = false;
        gate.1.notify_all();
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
        assert!(early, "still held while the connection closes: {got:?}");
        let after: Vec<Cmd> = cmd_rx.try_iter().collect();
        assert_eq!(after.last(), Some(&Cmd::Disconnected), "{after:?}");

        // Each press is let go of once, however often the end is told.
        let mut state = crate::inject::State::new(screen());
        let mut ops = Vec::new();
        for c in got.into_iter().chain(after).chain([Cmd::Disconnected]) {
            state.handle(c, &mut ops);
        }
        let keys: Vec<(u32, bool)> = ops
            .iter()
            .filter_map(|o| match o {
                crate::inject::Op::Key { code, down } => Some((*code, *down)),
                _ => None,
            })
            .collect();
        assert_eq!(keys, [(30, true), (30, false), (42, true), (42, false)]);
    }

    #[test]
    fn a_quit_lets_go_before_the_file_copy_ends_and_its_drop_is_told_as_quit() {
        use crate::cliplink::tests::{Boxed, FakeClipboard};
        use clip::files::Notice;

        struct Sink(mpsc::Sender<()>);
        impl dnd::sink::DragSink for Sink {
            fn begin(&mut self, _: Vec<std::path::PathBuf>) -> Result<(), String> {
                Ok(())
            }
            fn cancel(&mut self) {}
            fn taking(&self) -> Option<bool> {
                // Asked as the button goes up and the drop waits.
                let _ = self.0.send(());
                None
            }
        }
        const DRAG: u64 = 0x5e55_0001;
        const STUCK: u64 = 0x5e55_0002;
        let wait = Duration::from_secs(5);

        let root = std::env::temp_dir().join(format!("floe-client-quit-{}", std::process::id()));
        let link = Arc::new(ClipLink::start(Box::new(Boxed(FakeClipboard::default()))).unwrap());
        link.enable_files(root.clone());
        // The file copy's read thread is held in telling of the refused copy
        // `STUCK`, as a disk would hold it.
        let told = Arc::new(Mutex::new(Vec::new()));
        let (stuck_tx, stuck_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let go_rx = Mutex::new(go_rx);
        clip::files::report_to(Some({
            let told = told.clone();
            Arc::new(move |n: &Notice| match n {
                Notice::NotReceived { id: STUCK, .. } => {
                    let _ = stuck_tx.send(());
                    let _ = go_rx.lock().unwrap().recv_timeout(wait * 4);
                }
                Notice::NotReceived { id: DRAG, .. } | Notice::DragCalledOff { id: DRAG, .. } => {
                    told.lock().unwrap().push(n.clone());
                }
                _ => {}
            })
        }));

        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let control = accept(&listener);
            let (s, _) = listener.accept().unwrap();
            let mut files = Conn::server_for(s, "pw", server_id(), proto::Channel::Files).unwrap();
            assert!(matches!(files.recv().unwrap(), Msg::Welcome { .. }));
            (control, files)
        });
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, _ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let inj = InjectorHandle {
            cmds: cmd_tx.into(),
            direct: None,
            clip: Some(link),
        };
        let mode = Mode {
            turn: &Always,
            grace: TURN_GRACE,
            drags: false,
            helper: false,
            proof: None,
            remote: &|| false,
        };
        let (up_tx, up_rx) = mpsc::channel();
        let sink = Beginner::start(Arc::new(Mutex::new(Box::new(Sink(up_tx))))).unwrap();
        let conn =
            Connection::open(&cfg, reach(&cfg), &screen(), &inj, &sink, &ev_tx, 1, &mode).unwrap();
        let (mut control, mut files) = server.join().unwrap();

        // A drop that waits for its files, with a key held.
        let button = |down| Msg::Button {
            button: BUTTON_LEFT,
            down,
        };
        for m in [
            Msg::Enter { x: 1, y: 1 },
            Msg::DragFiles {
                transfer_id: DRAG,
                names: vec!["f".into()],
            },
            button(true),
            Msg::Key {
                code: 30,
                down: true,
            },
            button(false),
            Msg::Ping { t_us: 3 },
        ] {
            control.send(&m).unwrap();
        }
        while control.recv().unwrap() != (Msg::Pong { t_us: 3 }) {}
        // The drag begins on a thread of its own, and only then takes its
        // button-up.
        up_rx.recv_timeout(wait).unwrap();
        let offer = |id, drag, name: &str| Msg::FileOffer {
            transfer_id: id,
            drag,
            seq: 1,
            files: vec![(name.into(), 1 << 20)],
        };
        files.send(&offer(DRAG, true, "f")).unwrap();
        files.send(&offer(STUCK, false, "../f")).unwrap();
        stuck_rx.recv_timeout(wait).unwrap();

        let ending = thread::spawn(move || conn.end(true, false));
        let mut got = Vec::new();
        while !got.contains(&Cmd::Disconnected) {
            match cmd_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(c) => got.push(c),
                Err(_) => break,
            }
        }
        let early = !ending.is_finished();
        go_tx.send(()).unwrap();
        ending.join().unwrap();
        clip::files::report_to(None);
        let _ = std::fs::remove_dir(&root);

        assert!(early, "the file copy did not hold the end up");
        let up = |down| Cmd::Button {
            button: BUTTON_LEFT,
            down,
        };
        assert_eq!(
            got,
            [
                Cmd::Enter { x: 1, y: 1 },
                up(true),
                Cmd::Key {
                    code: 30,
                    down: true
                },
                up(false),
                Cmd::Disconnected,
            ]
        );
        assert_eq!(cmd_rx.try_iter().last(), Some(Cmd::Disconnected));
        assert_eq!(
            *told.lock().unwrap(),
            [Notice::NotReceived {
                id: DRAG,
                why: Reason::Quit
            }]
        );
    }

    #[test]
    fn letting_go_calls_the_drag_off_before_its_button_goes_up() {
        #[derive(Debug, PartialEq)]
        enum Did {
            Begun,
            Cancelled(Vec<Cmd>),
        }
        struct Sink(Arc<Mutex<Vec<Did>>>, Receiver<Cmd>);
        impl dnd::sink::DragSink for Sink {
            fn begin(&mut self, _: Vec<std::path::PathBuf>) -> Result<(), String> {
                self.0.lock().unwrap().push(Did::Begun);
                Ok(())
            }
            fn cancel(&mut self) {
                let sent = self.1.try_iter().collect();
                self.0.lock().unwrap().push(Did::Cancelled(sent));
            }
        }
        let press = Cmd::Button {
            button: BUTTON_LEFT,
            down: true,
        };
        let did = Arc::new(Mutex::new(Vec::new()));
        // What the sink sees of the commands sent, and what the injector does.
        let (seen_tx, seen_rx) = mpsc::channel();
        let sink: dnd::sink::SharedSink =
            Arc::new(Mutex::new(Box::new(Sink(did.clone(), seen_rx))));
        // Nothing is removed: the folder of the copy is only a name here.
        let core = Drag::new(sink, CmdSender::from(seen_tx), Box::new(|_| {}))
            .removing(Arc::new(|_, _| {}));
        let drag = DragCtl::start(core).unwrap();
        let dir = std::env::temp_dir().join("floe-test-no-such-copy");
        drag.files(7, &["a.txt".into()], Some(&dir));
        assert_eq!(drag.cmd(press), None, "the drag puts its press in itself");

        let (tx, rx) = mpsc::channel();
        let_go(&drag, &CmdSender::from(tx), Cmd::Disconnected);
        let did = std::mem::take(&mut *did.lock().unwrap());
        assert_eq!(did, [Did::Begun, Did::Cancelled(vec![press])]);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [Cmd::Disconnected]);
    }

    /// An injector that goes along with an input helper.
    struct Noted;

    impl crate::inject::MoveNow for Noted {
        const HELPER_NOTES: bool = true;

        fn move_now(&mut self, _: Pos) -> bool {
            true
        }
    }

    /// An injector that writes down what it is given, in order.
    struct Log(Vec<Cmd>);

    impl crate::inject::MoveNow for Log {
        fn move_now(&mut self, p: Pos) -> bool {
            self.0.push(Cmd::Motion(p));
            true
        }

        fn path_now(&mut self, points: &[Pos]) -> bool {
            self.0.extend(points.iter().map(|&p| Cmd::Motion(p)));
            true
        }

        fn cmds_now(&mut self, cmds: &mut Vec<Cmd>) -> bool {
            self.0.append(cmds);
            true
        }
    }

    #[test]
    fn what_a_helper_left_goes_in_where_it_was_made_and_the_cursor_back() {
        use crate::inject::{Shared, cmd_channel};
        let (cmds, rx) = cmd_channel();
        let shared = Shared::new(Log(Vec::new()), &rx);
        let order = Mutex::new(Order::default());
        let system = crate::drag_out::System {
            source: Box::new(|| None),
            monitors: Box::new(Vec::new),
            sink_dirs: Box::new(|_| Vec::new()),
            local: Box::new(|| None),
        };
        let pointer = DragOut::new(system, Box::new(|_| {})).pointer();
        let mut inject = Injecting {
            cmds: &cmds,
            direct: Some(&shared),
            order: &order,
            pointer: &pointer,
            now: Vec::new(),
            path: Vec::new(),
            entered: Some(Pos::new(700, 8)),
        };
        let press = |code, button, down, ago_ms| proto::LatePress {
            code,
            button,
            wheel: None,
            down,
            ago_ms,
        };
        let wheel = |at, ago_ms| proto::LatePress {
            wheel: Some(proto::LateWheel { dx: 0, dy: 120, at }),
            ..press(0, None, false, ago_ms)
        };
        let at = Some((1, (30, 40)));
        let all = [
            press(29, None, true, 510),
            press(0, at, true, 400),
            press(0, at, false, 0),
            wheel(None, 30),
            wheel(Some((50, 60)), 20),
        ];
        assert!(inject.late(&late::steps(9, &all, Some(9)), None));
        let left = |down| Cmd::Button { button: 1, down };
        let to = |x, y| Cmd::Motion(Pos::new(x, y));
        assert_eq!(
            std::mem::take(&mut shared.lock().0),
            [
                Cmd::HoldsKey {
                    code: 29,
                    down: true
                },
                Cmd::Ago(400),
                to(30, 40),
                left(true),
                Cmd::Ago(1),
                to(30, 40),
                left(false),
                Cmd::Ago(30),
                Cmd::Wheel { dx: 0, dy: 120 },
                Cmd::Ago(20),
                to(50, 60),
                Cmd::Wheel { dx: 0, dy: 120 },
                Cmd::Ago(0),
                to(700, 8),
            ]
        );
        // Not known which went in: none goes in twice.
        assert!(inject.late(&late::steps(9, &all, None), None));
        let got = std::mem::take(&mut shared.lock().0);
        let goes = |c: &Cmd| {
            matches!(
                c,
                Cmd::Key { .. } | Cmd::Button { .. } | Cmd::Wheel { .. } | Cmd::Motion(_)
            )
        };
        assert!(!got.iter().any(goes), "{got:?}");
    }

    #[test]
    fn the_keepalives_ask_for_fractions_only_where_they_go_in() {
        use crate::inject::{MoveNow, Shared, cmd_channel};
        struct Fine;
        impl MoveNow for Fine {
            const FRACTIONS: bool = true;
            fn move_now(&mut self, _: Pos) -> bool {
                true
            }
        }
        let (_tx, rx) = cmd_channel();
        let strokes = proto::KEEPALIVE_STROKES;
        assert_eq!(keepalive_x(None), strokes);
        let whole = Shared::new(Log(Vec::new()), &rx);
        assert_eq!(keepalive_x(Some(&whole)), strokes);
        let fine = Shared::new(Fine, &rx);
        assert_eq!(
            keepalive_x(Some(&fine)),
            proto::KEEPALIVE_FRACTIONS | strokes
        );
        let noted = Shared::new(Noted, &rx);
        assert_eq!(
            keepalive_x(Some(&noted)),
            proto::KEEPALIVE_HELPER | proto::KEEPALIVE_LATE | strokes
        );
    }

    #[test]
    fn positions_that_came_at_once_all_go_in_only_while_a_button_is_held() {
        use crate::inject::{Shared, cmd_channel};
        let order = Mutex::new(Order::default());
        let put_in = |path: &[Pos], held, direct: Option<&dyn DirectMotion>, cmds: &CmdSender| {
            cmds.follow(Cmd::Button {
                button: BUTTON_LEFT,
                down: held,
            });
            super::put_in(direct, cmds, &order, &mut Vec::new(), |_, p| {
                p.extend_from_slice(path)
            })
        };
        let motions = |p: &[Pos]| -> Vec<Cmd> { p.iter().map(|&p| Cmd::Motion(p)).collect() };
        let ps = |p: &[(i32, i32)]| -> Vec<Pos> { p.iter().map(|&p| Pos::from(p)).collect() };
        let burst = ps(&[(1, 1), (2, 2), (3, 3), (4, 4)]);
        let (tx, rx) = cmd_channel();
        let shared = Shared::new(Log(Vec::new()), &rx);
        let direct: Option<&dyn DirectMotion> = Some(&shared);

        // No button: the newest alone, as before.
        assert!(put_in(&burst, false, direct, &tx));
        assert_eq!(shared.lock().0, motions(&ps(&[(4, 4)])));
        // A button held: every position, oldest first.
        shared.lock().0.clear();
        assert!(put_in(&burst, true, direct, &tx));
        assert_eq!(shared.lock().0, motions(&burst));
        // One position alone goes in as a motion.
        shared.lock().0.clear();
        assert!(put_in(&ps(&[(5, 5)]), true, direct, &tx));
        assert_eq!(shared.lock().0, motions(&ps(&[(5, 5)])));
        assert!(rx.try_iter().next().is_none());

        // Queued behind a command not applied yet: the same, in the queue.
        tx.send(Cmd::Leave).unwrap();
        assert!(put_in(&burst, false, direct, &tx));
        assert!(put_in(&burst, true, direct, &tx));
        let mut want = vec![Cmd::Leave, Cmd::Motion(Pos::new(4, 4))];
        want.extend(motions(&burst));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), want);
        assert_eq!(shared.lock().0, motions(&ps(&[(5, 5)])));

        // No injector on the motion thread (macOS): the queue too.
        let (tx, rx) = cmd_channel();
        assert!(put_in(&burst, false, None, &tx));
        assert!(put_in(&burst, true, None, &tx));
        let mut want = vec![Cmd::Motion(Pos::new(4, 4))];
        want.extend(motions(&burst));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), want);
        drop(rx);
        assert!(!put_in(&burst, false, None, &tx));
        assert!(!put_in(&burst, true, None, &tx));
    }

    /// What goes in when datagrams are late or lost around a stroke, on the
    /// motion thread (`direct`) or all through the queue, as the input
    /// helper has it.
    fn stroke_through(direct: bool) -> Vec<Cmd> {
        use crate::inject::{Shared, cmd_channel};
        let (listener, udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, cmd_rx) = cmd_channel();
        let shared = Arc::new(Shared::new(Log(Vec::new()), &cmd_rx));
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let (ev_tx, shared) = (ev_tx.clone(), shared.clone());
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx,
                    direct: direct.then_some(shared as Arc<dyn DirectMotion>),
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };
        let mut conn = accept(&listener);
        udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (m, peer) = first_to(&udp, &mut MotionFilter::new(conn.udp_rx_key()));
        assert_eq!(m.x & proto::KEEPALIVE_STROKES, proto::KEEPALIVE_STROKES);

        // Position number i is at x = 10 i.
        let spot = |i: u64| proto::Spot {
            x: i as i32 * 10,
            y: 5,
            frac: (0, 0),
        };
        let spots = |n: std::ops::Range<u64>| n.map(spot).collect::<Vec<_>>();
        let key = conn.udp_tx_key();
        let applied = || {
            let mut log = shared.lock();
            let got: Vec<Cmd> = cmd_rx.try_iter().collect();
            cmd_rx.applied(got.len());
            log.0.extend(got);
            log.0.clone()
        };
        // Sent on the control channel and taken, as the Pong says.
        let mut say = |m: Msg| {
            conn.send(&m).unwrap();
            conn.send(&Msg::Ping { t_us: 9 }).unwrap();
            while conn.recv().unwrap() != (Msg::Pong { t_us: 9 }) {}
            applied();
        };
        let button = |count: u8, before: u64, trail| Msg::ButtonAt {
            button: BUTTON_LEFT,
            down: count % 2 == 1,
            count,
            at: spot(before - 1),
            before,
            trail,
        };
        let come = |p: &[u8], x: i32| {
            udp.send_to(p, peer).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while applied().last() != Some(&Cmd::Motion(Pos::new(x, 5))) {
                assert!(Instant::now() < deadline, "no motion to {x}");
                thread::sleep(Duration::from_millis(1));
            }
        };
        let late = |p: &[u8]| {
            udp.send_to(p, peer).unwrap();
            thread::sleep(Duration::from_millis(50));
            applied();
        };

        say(Msg::Enter { x: 0, y: 5 });
        // The press overtakes numbers 0 to 3; 2 comes late.
        say(button(1, 4, Vec::new()));
        late(&key.seal(2, 0, 20, 5));
        // 4 is lost and 5 brings it; 6 to 8 are lost and the button-up
        // brings them; 7 comes late.
        come(&key.seal_stroke(5, 0, spot(5), 1, &spots(4..5)), 50);
        say(button(2, 9, spots(4..9)));
        late(&key.seal_stroke(7, 0, spot(7), 1, &spots(4..7)));
        // 9 and 10 come before the next press, made in between.
        come(&key.seal(9, 0, 90, 5), 90);
        come(&key.seal_stroke(10, 0, spot(10), 3, &[]), 100);
        say(button(3, 10, Vec::new()));
        // An older server, which says nothing of the place.
        say(Msg::Button {
            button: BUTTON_LEFT,
            down: false,
        });
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
        let log = shared.lock().0.clone();
        log
    }

    /// An injector that is done with a motion only `each` after it returned,
    /// as the window server of macOS; what went in, and when.
    struct Slow {
        each: Duration,
        busy: Mutex<Instant>,
        puts: Mutex<Vec<(Instant, usize)>>,
    }

    impl DirectMotion for Slow {
        fn motions(
            &self,
            order: &Mutex<Order>,
            _: &CmdSender,
            path: &mut Vec<Pos>,
            decide: &mut dyn FnMut(&mut Order, &mut Vec<Pos>),
        ) -> bool {
            decide(&mut lock_order(order), path);
            let now = Instant::now();
            *self.busy.lock().unwrap() = now + self.each;
            self.puts.lock().unwrap().push((now, path.len()));
            true
        }

        fn idle(&self) -> bool {
            Instant::now() >= *self.busy.lock().unwrap()
        }

        fn settle(&self, hurry: &dyn Fn() -> bool) -> bool {
            while !self.idle() && !hurry() {
                thread::sleep(Duration::from_micros(50));
            }
            self.idle()
        }
    }

    /// Runs `test` with a client that has the left button down (count 1,
    /// before position 0) and an injector that takes `each` for a motion.
    fn with_a_stroke<T>(
        each: Duration,
        test: impl FnOnce(&mut Conn, &UdpSocket, SocketAddr, &Slow, &mpsc::Receiver<Cmd>) -> T,
    ) -> T {
        let (listener, udp) = loopback_ports();
        // The port may have been another test's before, whose client sends
        // there still: such a datagram comes first.
        let stray = UdpSocket::bind("127.0.0.1:0").unwrap();
        stray.send_to(&[7; 24], udp.local_addr().unwrap()).unwrap();
        let cfg = ClientConfig {
            server: listener.local_addr().unwrap().into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let slow = Arc::new(Slow {
            each,
            busy: Mutex::new(Instant::now()),
            puts: Mutex::default(),
        });
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let client = {
            let (ev_tx, slow) = (ev_tx.clone(), slow.clone());
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: Some(slow),
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };
        let mut conn = accept(&listener);
        udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // Only the client's own tells where it is.
        let mut its = MotionFilter::new(conn.udp_rx_key());
        let mut buf = [0; 64];
        let peer = loop {
            let (n, from) = udp.recv_from(&mut buf).unwrap();
            if its.open(&buf[..n]).is_ok() {
                break from;
            }
        };
        conn.send(&Msg::Enter { x: 0, y: 5 }).unwrap();
        conn.send(&left_at(1, 0, Vec::new())).unwrap();
        conn.send(&Msg::Ping { t_us: 9 }).unwrap();
        while conn.recv().unwrap() != (Msg::Pong { t_us: 9 }) {}
        let got = test(&mut conn, &udp, peer, &slow, &cmd_rx);
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
        got
    }

    /// The median of what `once` takes in five tries: a computer that is busy
    /// with other things makes one of them longer or shorter.
    fn usually(once: impl Fn() -> Duration) -> Duration {
        let mut took: Vec<Duration> = (0..5).map(|_| once()).collect();
        took.sort();
        took[2]
    }

    fn step_at(i: u64) -> proto::Spot {
        proto::Spot {
            x: (i % 800) as i32,
            y: 5,
            frac: (0, 0),
        }
    }

    fn left_at(count: u8, before: u64, trail: Vec<proto::Spot>) -> Msg {
        Msg::ButtonAt {
            button: BUTTON_LEFT,
            down: count % 2 == 1,
            count,
            at: step_at(before),
            before,
            trail,
        }
    }

    /// Nothing of 1.2 s of a stroke went in until all of it was read, or for
    /// 50 ms, and a Mac took as long again for the moves then. Told by how
    /// often some of it goes in while more comes, not by how soon: once in
    /// every [`READ_ON`] then, however slow the computer, and after every
    /// few moves now. Where that runs out between two moves, as nobody gets
    /// to send any, what is read goes in too: so the median of five tries,
    /// again if a computer busy with other things read too little in them.
    #[test]
    fn a_stroke_goes_in_while_more_of_it_is_read() {
        let each = Duration::from_millis(4);
        let once = |_| {
            with_a_stroke(each, |conn, udp, peer, slow, _| {
                let key = conn.udp_tx_key();
                let trail: Vec<_> = (0..300).map(step_at).collect();
                let sealed = |i| key.seal_stroke(i, 0, step_at(i), 1, &trail);
                let packets: Vec<Vec<u8>> = (300..12_300).map(sealed).collect();
                // From more threads than read them, so that they never end.
                let start = Instant::now();
                let before = slow.puts.lock().unwrap().len();
                thread::scope(|s| {
                    for part in 0..4 {
                        let mine = packets.iter().skip(part).step_by(4);
                        s.spawn(move || {
                            for p in mine {
                                let _ = udp.send_to(p, peer);
                                if start.elapsed() > READ_ON * 2 {
                                    break;
                                }
                            }
                        });
                    }
                });
                let took = start.elapsed();
                let puts = slow.puts.lock().unwrap().len() - before;
                // One more may have been read by then, and one begun.
                let then = took.as_millis() / READ_ON.as_millis() + 2;
                (puts as f64 / then as f64, puts, took)
            })
        };
        let five = |_| {
            let mut tries: Vec<_> = (0..5).map(once).collect();
            tries.sort_by(|a, b| a.0.total_cmp(&b.0));
            tries
        };
        let mut seen = Vec::new();
        assert!(
            (0..30).map(five).any(|tries| {
                let often = tries[2].0 > 1.3;
                seen.push(tries);
                often
            }),
            "{seen:?}"
        );
    }

    /// The button waited for the cursor to get where it was put, though
    /// nothing else of the stroke was to come.
    #[test]
    fn a_button_does_not_wait_for_what_is_put_in_to_be_done() {
        let once = || {
            with_a_stroke(CATCH_UP * 4, |conn, udp, peer, slow, cmds| {
                let key = conn.udp_tx_key();
                let first = key.seal_stroke(0, 0, step_at(0), 1, &[]);
                udp.send_to(&first, peer).unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while slow.puts.lock().unwrap().is_empty() {
                    assert!(Instant::now() < deadline, "the first does not go in");
                    thread::sleep(Duration::from_millis(1));
                }
                // Those numbered 1 to 97 are lost.
                let end = (98..100).map(step_at).collect();
                let sent = Instant::now();
                conn.send(&left_at(2, 100, end)).unwrap();
                let up = Cmd::Button {
                    button: BUTTON_LEFT,
                    down: false,
                };
                while cmds.recv_timeout(Duration::from_secs(5)).unwrap() != up {}
                sent.elapsed()
            })
        };
        let waited = usually(once);
        assert!(waited < CATCH_UP / 2, "{waited:?}");
    }

    /// It went in after [`CATCH_UP`], and the end of the stroke not at all.
    #[test]
    fn a_stroke_goes_in_before_its_button_though_the_injector_is_slow() {
        let once = || {
            with_a_stroke(CATCH_UP * 4, |conn, udp, peer, slow, cmds| {
                let key = conn.udp_tx_key();
                let put = || -> usize { slow.puts.lock().unwrap().iter().map(|p| p.1).sum() };
                let deadline = Instant::now() + Duration::from_secs(5);
                let first = key.seal_stroke(0, 0, step_at(0), 1, &[]);
                udp.send_to(&first, peer).unwrap();
                while put() < 1 {
                    assert!(Instant::now() < deadline, "the first does not go in");
                    thread::sleep(Duration::from_millis(1));
                }
                // These come while that is not done, and are not lost.
                for i in 1..60 {
                    let step = key.seal_stroke(i, 0, step_at(i), 1, &[]);
                    udp.send_to(&step, peer).unwrap();
                }
                let end = (58..60).map(step_at).collect();
                conn.send(&left_at(2, 60, end)).unwrap();
                let up = Cmd::Button {
                    button: BUTTON_LEFT,
                    down: false,
                };
                while cmds.recv_timeout(Duration::from_secs(5)).unwrap() != up {}
                // Those the button brings along may be in twice.
                put()
            })
        };
        let most = (0..5).map(|_| once()).find(|&n| n >= 58);
        assert!(most.is_some(), "the stroke is not in before the button");
    }

    #[test]
    fn a_ping_goes_right_behind_the_last_message_before_a_pause() {
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let ours = thread::spawn(move || {
            Conn::client(TcpStream::connect(addr).unwrap(), "pw", None).unwrap()
        });
        let mut server = Conn::server(listener.accept().unwrap().0, "pw", server_id()).unwrap();
        let (_reader, writer) = ours.join().unwrap().split();
        let (out, rx) = mpsc::channel();
        let writing = thread::spawn(move || {
            let (slot, stop) = (ClipSlot::default(), AtomicBool::new(false));
            writer_loop(writer, &rx, &slot, &stop, &OnceLock::new());
        });
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let turn = Msg::Turn { mine: false };
        out.send(Out::Send(turn.clone())).unwrap();
        assert_eq!(server.recv().unwrap(), turn);
        let tail = Msg::Ping {
            t_us: proto::TAIL_PING,
        };
        assert_eq!(server.recv().unwrap(), tail);
        // None behind an answer.
        out.send(Out::Send(Msg::Pong { t_us: 3 })).unwrap();
        assert_eq!(server.recv().unwrap(), Msg::Pong { t_us: 3 });
        server
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        assert!(server.recv().is_err());
        out.send(Out::Stop).unwrap();
        writing.join().unwrap();
    }

    #[test]
    fn the_server_gets_its_pong_though_the_injector_is_stuck() {
        use crate::inject::{Shared, cmd_channel};
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, cmd_rx) = cmd_channel();
        let shared = Arc::new(Shared::new(Log(Vec::new()), &cmd_rx));
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let (ev_tx, shared) = (ev_tx.clone(), shared.clone());
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx,
                    direct: Some(shared as Arc<dyn DirectMotion>),
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };
        let mut conn = accept(&listener);
        let button = |down| Msg::Button {
            button: BUTTON_LEFT,
            down,
        };
        let key = Msg::Key {
            code: 30,
            down: true,
        };
        let stuck = shared.lock();
        for m in [button(true), key, button(false), Msg::Ping { t_us: 9 }] {
            conn.send(&m).unwrap();
        }
        // An error once the read times out: the injector is stuck for as
        // long as that takes.
        while conn.recv().unwrap() != (Msg::Pong { t_us: 9 }) {}
        drop(stuck);
        let want = [
            Cmd::Button {
                button: BUTTON_LEFT,
                down: true,
            },
            Cmd::Key {
                code: 30,
                down: true,
            },
            Cmd::Button {
                button: BUTTON_LEFT,
                down: false,
            },
        ];
        assert_eq!(cmd_rx.try_iter().collect::<Vec<_>>(), want);
        assert_eq!(shared.lock().0, []);
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    /// A system bus as far as its Hello: what is asked after that is counted
    /// in `asked` and never answered.
    #[cfg(target_os = "linux")]
    fn mute_bus(s: std::os::unix::net::UnixStream, asked: &AtomicUsize) -> std::io::Result<()> {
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
        let path = std::env::temp_dir().join(format!("floe-mute-client-{}", std::process::id()));
        let bus = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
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
                    .args(["--exact", &format!("session::tests::{name}"), "--nocapture"])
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
        let (listener, udp) = loopback_ports();
        let cfg = ClientConfig {
            server: listener.local_addr().unwrap().into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let (cmd_tx, _cmd_rx) = crate::inject::cmd_channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let stop = ev_tx.clone();
        let client = thread::spawn(move || {
            let inj = InjectorHandle {
                cmds: cmd_tx,
                direct: None,
                clip: None,
            };
            serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
        });
        let mut conn = accept(&listener);
        let since = Instant::now();
        conn.send(&Msg::Ping { t_us: 9 }).unwrap();
        while conn.recv().unwrap() != (Msg::Pong { t_us: 9 }) {}
        // Nor does the motion thread, which starts with a keepalive.
        udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        udp.recv_from(&mut [0; 64]).unwrap();
        println!("took {} ms", since.elapsed().as_millis());
        // It is asked all the same: listed once the wait for it is over.
        while proto::prio::threads().is_empty() {
            assert!(since.elapsed() < Duration::from_secs(10), "not asked");
            thread::sleep(Duration::from_millis(10));
        }
        stop.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn input_goes_in_from_the_datagrams_once_while_the_control_channel_brings_nothing() {
        let (listener, udp) = loopback_ports();
        udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let cfg = ClientConfig {
            server: listener.local_addr().unwrap().into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "t".into(),
        };
        let (cmd_tx, cmds) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let stop = ev_tx.clone();
        let client = thread::spawn(move || {
            let inj = InjectorHandle {
                cmds: cmd_tx.into(),
                direct: None,
                clip: None,
            };
            serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
        });
        let mut conn = accept(&listener);
        let here = udp.local_addr().unwrap().ip();
        let (mut inputs, peer) = conn.input_sender(udp.try_clone().unwrap(), here);
        let mut says = MotionFilter::new(conn.input_rx_key());
        let mut buf = [0; 64];
        loop {
            let (n, from) = udp.recv_from(&mut buf).unwrap();
            if let Ok(m) = says.open(&buf[..n]) {
                assert_eq!((m.x, m.y), (0, 0));
                assert_eq!(peer.heard(from, &m), (true, None));
                break;
            }
        }
        let key = |code, down| Msg::Key { code, down };
        let sent = [
            Msg::Enter { x: 0, y: 400 },
            key(29, true),
            key(46, true),
            key(46, false),
            key(29, false),
            Msg::Wheel { dx: 0, dy: 120 },
            Msg::Button {
                button: BUTTON_LEFT,
                down: true,
            },
        ];
        let want: Vec<Cmd> = sent.iter().filter_map(command_of).collect();
        for m in &sent {
            inputs.goes(m, Instant::now(), true);
        }
        let took = |n: usize| -> Vec<Cmd> {
            (0..n)
                .map(|_| cmds.recv_timeout(Duration::from_secs(5)).unwrap())
                .collect()
        };
        assert_eq!(took(want.len()), want);
        // It says that it has them, so none goes again.
        while udp
            .recv_from(&mut buf)
            .map(|(n, _)| says.open(&buf[..n]).map(|m| m.y))
            .unwrap()
            != Ok(sent.len() as i32)
        {}
        // Then TCP brings them, and what comes after.
        for m in sent.iter().chain([&key(30, true)]) {
            conn.send(m).unwrap();
        }
        assert_eq!(took(1), [command_of(&key(30, true)).unwrap()]);
        // That one once, then one that a datagram brought, and the connection
        // gone before TCP could: it went in, and is let go of.
        for code in [30, 31] {
            inputs.goes(&key(code, true), Instant::now(), true);
        }
        assert_eq!(took(1), [command_of(&key(31, true)).unwrap()]);
        drop(conn);
        assert_eq!(took(1), [Cmd::Disconnected]);
        stop.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn a_button_from_the_datagrams_waits_for_a_drag_called_off_too() {
        // With no turn for this thread meanwhile, it is not told in time.
        assert!((0..5).any(|_| a_button_waits_for_a_drag_called_off()));
    }

    /// Whether this thread was there while the button was held back.
    fn a_button_waits_for_a_drag_called_off() -> bool {
        /// Hands the holder of its drag core out.
        struct Held(mpsc::Sender<Cmd>, mpsc::Sender<dnd::sink::Holder>);
        impl dnd::sink::Host for Held {
            fn button(&self, button: u8, down: bool) {
                let _ = self.0.send(Cmd::Button { button, down });
            }
            fn holder(&self, holder: dnd::sink::Holder) {
                let _ = self.1.send(holder);
            }
            fn log(&self, _: std::fmt::Arguments<'_>) {}
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            Conn::server(listener.accept().unwrap().0, "pw", server_id()).unwrap()
        });
        let client = Conn::client(std::net::TcpStream::connect(addr).unwrap(), "pw", None).unwrap();
        let server = server.join().unwrap();
        // Nothing goes over TCP here.
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut inputs, peer) = server.input_sender(udp.try_clone().unwrap(), addr.ip());
        let own = UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = own.local_addr().unwrap();
        let (mut reader, _writer) = client
            .split_with_input(own, udp.local_addr().unwrap())
            .unwrap();
        reader.set_read_timeout(Some(Duration::from_secs(10)), Duration::ZERO);
        let acks = reader.acks();
        acks.send().unwrap();
        let (says, _) = first_to(&udp, &mut MotionFilter::new(server.input_rx_key()));
        assert!(peer.heard(to, &says).0);

        let (cmd_tx, cmds) = mpsc::channel();
        let (holder_tx, holder) = mpsc::channel();
        let sink: dnd::sink::SharedSink = Arc::new(Mutex::new(Box::new(crate::drag::NoSink)));
        let core = Drag::new(
            sink.clone(),
            Held(cmd_tx.clone(), holder_tx),
            Box::new(|_| {}),
        )
        .apart(&Beginner::start(sink).unwrap());
        let drag = DragCtl::start(core).unwrap();
        let holder = holder.try_recv().unwrap();
        let control = thread::spawn(move || {
            let system = crate::drag_out::System {
                source: Box::new(|| None),
                monitors: Box::new(Vec::new),
                sink_dirs: Box::new(|_| Vec::new()),
                local: Box::new(|| None),
            };
            let mut drag_out = DragOut::new(system, Box::new(|_| {}));
            let pointer = drag_out.pointer();
            control_loop(
                &mut reader,
                &mpsc::channel().0,
                &cmd_tx.into(),
                None,
                &drag,
                &AtomicU64::new(0),
                &mut drag_out,
                &Mutex::default(),
                &Reading::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
                &pointer,
                None,
                &super::Helped::default(),
            )
        });
        let button = |down| Msg::Button {
            button: BUTTON_LEFT,
            down,
        };
        let key = Msg::Key {
            code: 30,
            down: true,
        };
        let next = || cmds.recv_timeout(Duration::from_secs(5)).unwrap();
        inputs.goes(&button(true), Instant::now(), true);
        assert_eq!(Some(next()), command_of(&button(true)));
        let (declined, wait) = mpsc::channel();
        let held = Instant::now();
        assert!(holder.hold(wait).is_none());
        for m in [&button(false), &key] {
            inputs.goes(m, Instant::now(), true);
        }
        let first = next();
        let second = cmds.try_recv();
        let in_time = held.elapsed() < dnd::source::DECLINE_WAIT;
        let _ = declined.send(());
        if in_time {
            assert_eq!(Some(first), command_of(&key), "the button-up did not wait");
            assert!(second.is_err(), "{second:?}");
            assert_eq!(Some(next()), command_of(&button(false)));
        }
        acks.close();
        control.join().unwrap();
        in_time
    }

    /// What the motion thread at rest hears of `n` probes, each sent as its
    /// wait since the one before ends.
    #[cfg(windows)]
    fn heard_at_the_end_of_waits(n: usize) -> usize {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            Conn::server(listener.accept().unwrap().0, "pw", server_id()).unwrap()
        });
        let client = Conn::client(std::net::TcpStream::connect(addr).unwrap(), "pw", None).unwrap();
        let server = server.join().unwrap();
        let bind = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let (own, udp) = (bind(), bind());
        let (to, at) = (own.local_addr().unwrap(), udp.local_addr().unwrap());
        let mut probes = server.motion_sender(udp.try_clone().unwrap(), to);
        let keepalive = Mutex::new(client.motion_sender(own.try_clone().unwrap(), at));
        let reading = Reading::new(own.try_clone().unwrap());
        let rx = client.motion_receiver(own);
        let (reader, _writer) = client.split_with_input(bind(), at).unwrap();
        let acks = reader.acks();
        let (out, hears) = mpsc::channel();
        let stop = AtomicBool::new(false);
        let system = crate::drag_out::System {
            source: Box::new(|| None),
            monitors: Box::new(Vec::new),
            sink_dirs: Box::new(|_| Vec::new()),
            local: Box::new(|| None),
        };
        let pointer = DragOut::new(system, Box::new(|_| {})).pointer();
        thread::scope(|s| {
            s.spawn(|| {
                let cmds = mpsc::channel().0.into();
                motion_loop(
                    rx,
                    &reading,
                    &keepalive,
                    &acks,
                    at,
                    cmds,
                    None,
                    &Mutex::default(),
                    &pointer,
                    &out,
                    &super::Helped::default(),
                    &stop,
                )
            });
            proto::prio::raise_current_thread_aside("probes");
            for _ in 0..n {
                probes
                    .send(proto::MOTION_PROBE, proto::MOTION_PROBE)
                    .unwrap();
                // Ends on the same tick as the wait, where a sleep has a
                // finer timer.
                thread::park_timeout(MOTION_POLL);
            }
            stop.store(true, Ordering::Relaxed);
        });
        hears.try_iter().count()
    }

    #[cfg(windows)]
    #[test]
    fn a_motion_that_comes_as_a_wait_ends_is_not_lost() {
        assert_eq!(heard_at_the_end_of_waits(8), 8);
    }

    #[test]
    fn keys_and_the_wheel_go_in_without_the_injector_thread_in_order() {
        use crate::inject::{Shared, cmd_channel};
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, cmd_rx) = cmd_channel();
        let shared = Arc::new(Shared::new(Log(Vec::new()), &cmd_rx));
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let (ev_tx, shared) = (ev_tx.clone(), shared.clone());
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx,
                    direct: Some(shared as Arc<dyn DirectMotion>),
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };
        let mut conn = accept(&listener);
        let key = |down| Msg::Key { code: 29, down };
        let button = |down| Msg::Button {
            button: BUTTON_LEFT,
            down,
        };
        let sent = [
            key(true),
            button(true),
            button(false),
            Msg::Wheel { dx: 0, dy: 120 },
            key(false),
        ];
        let want: Vec<Cmd> = sent.iter().filter_map(command_of).collect();
        let mut say = |msgs: &[Msg]| {
            for m in msgs.iter().chain([&Msg::Ping { t_us: 9 }]) {
                conn.send(m).unwrap();
            }
            while conn.recv().unwrap() != (Msg::Pong { t_us: 9 }) {}
        };
        say(&sent);
        let since = Instant::now();
        while !proto::prio::threads()
            .iter()
            .any(|(n, _)| *n == "control in")
        {
            assert!(since.elapsed() < Duration::from_secs(10), "not raised");
            thread::sleep(Duration::from_millis(5));
        }
        // No injector thread runs here.
        assert_eq!(shared.lock().0, want);
        assert_eq!(cmd_rx.try_iter().next(), None);
        // Behind one that waits for that thread, they wait too.
        say(&[&[Msg::Leave], &sent[..]].concat());
        assert_eq!(shared.lock().0, want);
        let queued: Vec<Cmd> = cmd_rx.try_iter().collect();
        assert_eq!(queued, [&[Cmd::Leave], &want[..]].concat());
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn what_a_helper_left_goes_in_right_after_the_cursor_entered() {
        for helper in [false, true] {
            what_a_helper_left_goes_in_at(helper);
        }
    }

    /// At the user's Floe, or at the next `helper`.
    fn what_a_helper_left_goes_in_at(helper: bool) {
        use crate::inject::{MoveNow, Shared, cmd_channel};
        /// One whose helper put in as many as the word says.
        struct Asked(bool);
        static SETTLED: AtomicBool = AtomicBool::new(false);
        SETTLED.store(false, Ordering::Release);
        impl MoveNow for Asked {
            fn helper_settles() {
                SETTLED.store(true, Ordering::Release);
            }
            fn helper_put_in(word: u64, _: u64, _: &[proto::LatePress]) -> Option<u64> {
                Some(word)
            }
            fn last_helper_put_in(
                &mut self,
                word: u64,
                _: u64,
                _: &[proto::LatePress],
            ) -> Option<u64> {
                assert!(self.0, "only a helper asks");
                Some(word - 1)
            }
            fn move_now(&mut self, _: Pos) -> bool {
                true
            }
        }
        let (listener, _udp) = loopback_ports();
        let (cmd_tx, cmd_rx) = cmd_channel();
        let shared = Arc::new(Shared::new(Asked(helper), &cmd_rx));
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: listener.local_addr().unwrap().into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx,
                    direct: Some(shared as Arc<dyn DirectMotion>),
                    clip: None,
                };
                let mode = Mode {
                    turn: &Always,
                    grace: TURN_GRACE,
                    drags: !helper,
                    helper,
                    proof: None,
                    remote: &|| false,
                };
                let status = Status::new();
                serve_with(&cfg, screen(), &inj, &status, &ev_tx, &ev_rx, &mode)
            })
        };
        let mut conn = accept(&listener);
        let press = |code, down| proto::LatePress {
            code,
            button: None,
            wheel: None,
            down,
            ago_ms: 300,
        };
        assert!(!SETTLED.load(Ordering::Acquire));
        conn.send(&Msg::Enter { x: 1, y: 2 }).unwrap();
        conn.send(&Msg::Late {
            word: if helper { 8 } else { 7 },
            first: 7,
            presses: vec![press(30, true), press(30, false)],
        })
        .unwrap();
        // Applied as they come, as the injector does.
        let mut got = Vec::new();
        while got.last() != Some(&Cmd::Ago(0)) {
            got.push(cmd_rx.recv_timeout(Duration::from_secs(5)).unwrap());
            cmd_rx.applied(1);
        }
        conn.send(&Msg::Ping { t_us: 9 }).unwrap();
        while conn.recv().unwrap() != (Msg::Pong { t_us: 9 }) {}
        got.retain(|c| *c != Cmd::Turn);
        let up = Cmd::Key {
            code: 30,
            down: false,
        };
        let holds = Cmd::HoldsKey {
            code: 30,
            down: true,
        };
        let mut want = vec![Cmd::Enter { x: 1, y: 2 }];
        // The helper goes on with the word, one of them being in.
        want.extend(helper.then_some(Cmd::Word {
            word: 8,
            sent: 7,
            on: true,
        }));
        want.extend([holds, Cmd::Ago(300), up, Cmd::Ago(0)]);
        assert_eq!(got, want);
        assert!(SETTLED.load(Ordering::Acquire), "before the cursor moved");
        // With none left, a move of the helper may have taken the cursor
        // elsewhere since it entered.
        conn.send(&Msg::Late {
            word: 7,
            first: 8,
            presses: Vec::new(),
        })
        .unwrap();
        conn.send(&Msg::Ping { t_us: 10 }).unwrap();
        while conn.recv().unwrap() != (Msg::Pong { t_us: 10 }) {}
        let mut got: Vec<Cmd> = cmd_rx.try_iter().collect();
        got.retain(|c| *c != Cmd::Turn);
        assert_eq!(got, [Cmd::Ago(0), Cmd::Motion(Pos::new(1, 2))]);
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn a_stroke_goes_in_as_it_was_made_whatever_comes_late_or_not_at_all() {
        let to = |x| Cmd::Motion(Pos::new(x, 5));
        let button = |down| Cmd::Button {
            button: BUTTON_LEFT,
            down,
        };
        let want = [
            Cmd::Enter { x: 0, y: 5 },
            to(30),
            button(true),
            to(40),
            to(50),
            to(60),
            to(70),
            to(80),
            button(false),
            to(90),
            to(100),
            to(90),
            button(true),
            to(100),
            button(false),
        ];
        for direct in [true, false] {
            assert_eq!(stroke_through(direct), want, "direct {direct}");
        }
    }

    #[test]
    fn motion_is_injected_on_the_motion_thread_in_order_with_the_commands() {
        use crate::inject::{Shared, cmd_channel};
        let (listener, udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();

        let (cmd_tx, cmd_rx) = cmd_channel();
        let shared = Arc::new(Shared::new(Log(Vec::new()), &cmd_rx));
        let server = {
            let shared = shared.clone();
            // However long a busy computer takes: a motion that comes before
            // the Enter is in, or a button before the motions are, tells
            // nothing of the client.
            let went_in = move |c: Cmd| {
                let since = Instant::now();
                while !shared.lock().0.contains(&c) {
                    assert!(since.elapsed() < Duration::from_secs(10), "no {c:?}");
                    thread::sleep(Duration::from_millis(5));
                }
            };
            thread::spawn(move || fake_server(listener, udp, went_in))
        };
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            let direct: Arc<dyn DirectMotion> = shared.clone();
            thread::spawn(move || {
                serve(
                    &cfg,
                    screen(),
                    &InjectorHandle {
                        cmds: cmd_tx,
                        direct: Some(direct),
                        clip: None,
                    },
                    &Status::new(),
                    &ev_tx,
                    &ev_rx,
                )
            })
        };
        // The injector thread: what comes through the queue goes into the
        // same log, under the same lock.
        let injector = {
            let shared = shared.clone();
            thread::spawn(move || {
                let mut queued_motions = 0;
                let deadline = Instant::now() + Duration::from_secs(30);
                while !shared.lock().0.contains(&Cmd::Disconnected) && Instant::now() < deadline {
                    if let Ok(c) = cmd_rx.recv_timeout(Duration::from_millis(100)) {
                        queued_motions += usize::from(matches!(c, Cmd::Motion { .. }));
                        let mut log = shared.lock();
                        log.0.push(c);
                        cmd_rx.applied(1);
                    }
                }
                queued_motions
            })
        };
        server.join().unwrap();
        let queued_motions = injector.join().unwrap();
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());

        let got = std::mem::take(&mut shared.lock().0);
        let motions: Vec<(i32, i32)> = got
            .iter()
            .filter_map(|c| match c {
                Cmd::Motion(p) => Some(p.whole()),
                _ => None,
            })
            .collect();
        assert_eq!(motions.last(), Some(&(500, 400)), "{got:?}");
        assert!(motions.windows(2).all(|w| w[0].0 < w[1].0), "{motions:?}");
        // Nothing queued them: the Enter was applied long before.
        assert_eq!(queued_motions, 0, "{got:?}");
        // Every motion came after the Enter and before the Button.
        let at = |c: &Cmd| got.iter().position(|g| g == c).unwrap();
        let first_motion = got.iter().position(|c| matches!(c, Cmd::Motion { .. }));
        let last_motion = got.iter().rposition(|c| matches!(c, Cmd::Motion { .. }));
        assert!(
            first_motion > Some(at(&Cmd::Enter { x: 0, y: 400 })),
            "{got:?}"
        );
        let button = Cmd::Button {
            button: BUTTON_LEFT,
            down: true,
        };
        assert!(last_motion < Some(at(&button)), "{got:?}");
        assert!(at(&Cmd::Leave) < at(&Cmd::Disconnected), "{got:?}");
    }

    /// A turn switched by the test; notes when the client first found it
    /// ended.
    struct Flag(AtomicBool, Mutex<Option<Instant>>);

    impl Turn for Flag {
        fn mine(&self) -> bool {
            let mine = self.0.load(Ordering::Acquire);
            if !mine {
                self.1.lock().unwrap().get_or_insert_with(Instant::now);
            }
            mine
        }
    }

    /// The next connection to `listener` within `within`, if one comes.
    fn accept_within(listener: &TcpListener, within: Duration) -> Option<Conn> {
        Some(welcomed(reached_within(listener, within)?))
    }

    /// The next connection to `listener`, before its handshake, which takes
    /// seconds on a busy computer.
    fn reached_within(listener: &TcpListener, within: Duration) -> Option<TcpStream> {
        listener.set_nonblocking(true).unwrap();
        let (began, deadline) = (Instant::now(), Instant::now() + within);
        let got = loop {
            match listener.accept() {
                Ok((s, _)) => break Some(s),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    // Told where a test fails for it: the time ran out (it
                    // would block), or the listener could not take one.
                    eprintln!(
                        "no connection to {:?} in {:?} of {within:?}: {e:?}; {} files open here",
                        listener.local_addr().ok(),
                        began.elapsed(),
                        files_open()
                    );
                    break None;
                }
            }
        };
        listener.set_nonblocking(false).unwrap();
        got
    }

    /// How many files this process has open, 0 where that is not told.
    fn files_open() -> usize {
        std::fs::read_dir("/proc/self/fd").map_or(0, Iterator::count)
    }

    /// Has the client on `s` in.
    fn welcomed(s: TcpStream) -> Conn {
        s.set_nonblocking(false).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut conn = Conn::server(s, "pw", server_id()).unwrap();
        assert!(matches!(conn.recv().unwrap(), Msg::Hello { .. }));
        conn.send(&Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id: 1,
            app: proto::APP_VERSION.into(),
        })
        .unwrap();
        conn
    }

    /// A button went in first and left out the stroke that waited on the
    /// socket, but for its last 400 positions: with this side held up for
    /// 1.2 s, a circle of 240 pixels was missing.
    #[test]
    fn a_button_waits_for_the_stroke_that_came_and_not_for_a_lost_one() {
        let steps = |r: std::ops::Range<u64>| -> Vec<Motion> {
            r.map(|index| Motion {
                seq: index as u32,
                index,
                t_us: 0,
                x: index as i32,
                y: 0,
                frac: (0, 0),
                held: true,
                count: 1,
            })
            .collect()
        };
        let order = Mutex::new(Order::default());
        let at = |x| proto::Spot {
            x,
            y: 0,
            frac: (0, 0),
        };
        let press = (BUTTON_LEFT, true, 1);
        lock_order(&order).before_button(press, at(0), 0, &[], &mut Vec::new());
        lock_order(&order).after_button(&mut Vec::new());
        let reading = Reading::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let to = reading.socket.local_addr().unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let waited = |before, trail| {
            let start = Instant::now();
            reading.catch_up(&order, before, trail);
            start.elapsed()
        };

        // A computer that gives this thread no turn for that long makes each of
        // these waits longer, or the other thread too late: not every time.
        let soon = |before, most: Duration| (0..10).any(|_| waited(before, 2) < most);

        // Nothing there: lost.
        assert!(soon(10, CATCH_UP / 2));
        // Read a while later, and put in a while after that.
        let put_in = (0..10).any(|_| {
            *lock_order(&order) = Order::default();
            lock_order(&order).before_button(press, at(0), 0, &[], &mut Vec::new());
            lock_order(&order).after_button(&mut Vec::new());
            tx.send_to(b"motion", to).unwrap();
            let mut path = Vec::new();
            let start = Instant::now();
            let (long, all_in) = thread::scope(|s| {
                s.spawn(|| {
                    thread::sleep(Duration::from_millis(20));
                    reading.at_it(true);
                    reading.socket.recv(&mut [0; 8]).unwrap();
                    thread::sleep(Duration::from_millis(20));
                    lock_order(&order).moved(&steps(0..9), &mut path);
                    reading.at_it(false);
                });
                let long = waited(10, 2);
                (long, !lock_order(&order).lacks(10, 2))
            });
            assert!(all_in || long >= CATCH_UP, "not waited for: {long:?}");
            assert!(!all_in || start.elapsed() >= Duration::from_millis(40));
            assert_eq!(path.len(), 9);
            all_in && long >= Duration::from_millis(30)
        });
        assert!(put_in, "never waited until it was in");
        assert!(!lock_order(&order).lacks(10, 2));
        // One that is never read does not keep the button out.
        tx.send_to(b"motion", to).unwrap();
        assert!(waited(20, 2) >= CATCH_UP);
        assert!(soon(20, CATCH_UP * 3));
    }

    /// It looked once a millisecond whether the stroke was in, and was not
    /// woken: here it would look too late, on a busy computer too.
    #[test]
    fn a_button_goes_in_right_behind_the_stroke_it_waited_for() {
        let mut reading = Reading::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        reading.look = CATCH_UP / 2;
        let reading = reading;
        let step = |index| Motion {
            seq: index as u32,
            index,
            t_us: 0,
            x: 1,
            y: 0,
            frac: (0, 0),
            held: true,
            count: 1,
        };
        let at = proto::Spot {
            x: 0,
            y: 0,
            frac: (0, 0),
        };
        let mut late: Vec<Duration> = (0..20)
            .map(|i| {
                let order = Mutex::new(Order::default());
                let press = (BUTTON_LEFT, true, 1);
                lock_order(&order).before_button(press, at, 0, &[], &mut Vec::new());
                lock_order(&order).after_button(&mut Vec::new());
                reading.at_it(true);
                thread::scope(|s| {
                    let went = s.spawn(|| {
                        let start = Instant::now();
                        let after = Duration::from_micros(2000 + 47 * i);
                        while start.elapsed() < after {
                            std::hint::spin_loop();
                        }
                        lock_order(&order).moved(&[step(0), step(1)], &mut Vec::new());
                        let went = Instant::now();
                        reading.at_it(false);
                        went
                    });
                    reading.catch_up(&order, 3, 1);
                    let now = Instant::now();
                    now.saturating_duration_since(went.join().unwrap())
                })
            })
            .collect();
        late.sort();
        let median = late[late.len() / 2];
        eprintln!("{median:?} behind it at the median, {:?} at most", late[19]);
        assert!(median < CATCH_UP / 10, "{median:?}");
    }

    #[test]
    fn a_client_connects_on_its_turn_and_lets_go_a_moment_after_it() {
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let turn = Arc::new(Flag(AtomicBool::new(false), Mutex::new(None)));
        let grace = Duration::from_millis(600);
        let client = {
            let (ev_tx, turn) = (ev_tx.clone(), turn.clone());
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: None,
                };
                let mode = Mode {
                    turn: &*turn,
                    grace,
                    drags: false,
                    helper: false,
                    proof: None,
                    remote: &|| false,
                };
                serve_with(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx, &mode)
            })
        };
        // Not its turn: it does not connect.
        assert!(accept_within(&listener, Duration::from_millis(700)).is_none());
        // Its turn: it connects at once, not after the reconnect delay.
        turn.0.store(true, Ordering::Release);
        let asked = Instant::now();
        let reached = reached_within(&listener, RECONNECT_DELAY).expect("not connected");
        assert!(asked.elapsed() < RECONNECT_DELAY, "{:?}", asked.elapsed());
        let mut conn = welcomed(reached);

        // The turn ends: the connection stays for the grace from when the
        // client finds it ended, then goes. Other programs may hold one of
        // them up.
        let mut took = Vec::new();
        loop {
            *turn.1.lock().unwrap() = None;
            turn.0.store(false, Ordering::Release);
            let ended = Instant::now();
            while conn.recv().is_ok() {
                assert!(ended.elapsed() < Duration::from_secs(5), "still open");
            }
            let closed = Instant::now();
            let found = turn.1.lock().unwrap().expect("the client never asked");
            let closed = closed - found;
            took.push(closed);
            assert!(closed >= grace, "closed {closed:?} after it found that");
            // The server closes its side too, as the real one does.
            drop(conn);
            if closed < grace + TAKING_TURNS_POLL * 3 + SCHED_SLACK {
                break;
            }
            assert!(took.len() < 5, "closed {took:?} after it found that");
            turn.0.store(true, Ordering::Release);
            conn = accept_within(&listener, RECONNECT_DELAY * 2).expect("not connected again");
        }

        // A turn that ends and comes back within the grace keeps it. The
        // client asks once it is connected, which it may be long after it was
        // let in; where this comes back too late itself, it is tried again.
        turn.0.store(true, Ordering::Release);
        let mut tries = 0;
        let mut conn = loop {
            let conn = accept_within(&listener, RECONNECT_DELAY * 2).expect("not connected again");
            *turn.1.lock().unwrap() = None;
            turn.0.store(false, Ordering::Release);
            let asked = Instant::now();
            let found = loop {
                if let Some(found) = *turn.1.lock().unwrap() {
                    break found;
                }
                assert!(asked.elapsed() < Duration::from_secs(5), "it never asked");
                thread::sleep(Duration::from_millis(5));
            };
            turn.0.store(true, Ordering::Release);
            if found.elapsed() < grace / 2 {
                break conn;
            }
            tries += 1;
            assert!(tries < 5, "its turn never came back in time");
        };
        thread::sleep(grace + TAKING_TURNS_POLL * 2);
        conn.send(&Msg::Ping { t_us: 9 }).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // It said the turn went and came back.
        let mut turns = Vec::new();
        loop {
            match next(&mut conn) {
                Msg::Turn { mine } => turns.push(mine),
                m => {
                    assert_eq!(m, Msg::Pong { t_us: 9 });
                    break;
                }
            }
        }
        assert_eq!(turns, [false, true]);

        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    /// A turn switched by the test, of a side that stays connected off it.
    struct Staying(AtomicBool);

    impl Turn for Staying {
        fn mine(&self) -> bool {
            self.0.load(Ordering::Acquire)
        }

        fn stays(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_side_that_stays_keeps_its_connection_off_its_turn_and_says_whose_turn_it_is() {
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let turn = Arc::new(Staying(AtomicBool::new(false)));
        let grace = Duration::from_millis(300);
        let client = {
            let (ev_tx, turn) = (ev_tx.clone(), turn.clone());
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: None,
                };
                let mode = Mode {
                    turn: &*turn,
                    grace,
                    drags: false,
                    helper: true,
                    proof: None,
                    remote: &|| false,
                };
                serve_with(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx, &mode)
            })
        };
        // Off its turn, the helper connects all the same, and says what it is.
        let (s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut conn = Conn::server(s, "pw", server_id()).unwrap();
        match next(&mut conn) {
            Msg::Hello { helper, .. } => assert!(helper),
            other => panic!("expected Hello, got {other:?}"),
        }
        conn.send(&Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id: 1,
            app: proto::APP_VERSION.into(),
        })
        .unwrap();
        // A helper is taken to be off its turn: it says so only once it
        // has the turn, and when the turn ends. The injector hears of each
        // change before the server does, so before the input that follows.
        let wait = Duration::from_secs(5);
        assert!(cmd_rx.try_recv().is_err(), "no change yet");
        turn.0.store(true, Ordering::Release);
        assert_eq!(next(&mut conn), Msg::Turn { mine: true });
        assert_eq!(cmd_rx.try_recv(), Ok(Cmd::Turn));
        turn.0.store(false, Ordering::Release);
        assert_eq!(next(&mut conn), Msg::Turn { mine: false });
        assert_eq!(cmd_rx.try_recv(), Ok(Cmd::Turn));
        // Another window came to the front: the injector looks at once.
        ev_tx.send(Event::Look).unwrap();
        assert_eq!(cmd_rx.recv_timeout(wait), Ok(Cmd::Turn));
        // The connection stays well past the grace of one that lets go.
        thread::sleep(grace + TAKING_TURNS_POLL * 3);
        conn.send(&Msg::Ping { t_us: 5 }).unwrap();
        assert_eq!(next(&mut conn), Msg::Pong { t_us: 5 });

        // The server sends the input to the client's other connection:
        // what was held here is let go of.
        conn.send(&Msg::Enter { x: 1, y: 1 }).unwrap();
        conn.send(&Msg::Turn { mine: false }).unwrap();
        assert_eq!(
            cmd_rx.recv_timeout(wait).unwrap(),
            Cmd::Enter { x: 1, y: 1 }
        );
        assert_eq!(cmd_rx.recv_timeout(wait).unwrap(), Cmd::Disconnected);

        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    /// The helper had the turn from a sign-in on, and kept it beside the user's
    /// Floe where it does not take all of the input.
    #[test]
    fn a_users_floe_says_its_turn_soon_unless_the_helper_takes_the_input() {
        for (helped, turns) in [(false, vec![true]), (true, vec![])] {
            let (listener, _udp) = loopback_ports();
            let addr = listener.local_addr().unwrap();
            let (cmd_tx, _cmd_rx) = mpsc::channel();
            let (ev_tx, ev_rx) = mpsc::channel();
            let cfg = ClientConfig {
                server: addr.into(),
                secret: "pw".into(),
                trust: pinned(),
                name: "test-desk".into(),
            };
            let client = {
                let ev_tx = ev_tx.clone();
                thread::spawn(move || {
                    let inj = InjectorHandle {
                        cmds: cmd_tx.into(),
                        direct: None,
                        clip: None,
                    };
                    let mode = Mode {
                        turn: &Staying(AtomicBool::new(true)),
                        grace: Duration::from_millis(300),
                        drags: false,
                        helper: false,
                        proof: None,
                        remote: &|| false,
                    };
                    serve_with(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx, &mode)
                })
            };
            let (s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut conn = Conn::server(s, "pw", server_id()).unwrap();
            assert!(matches!(next(&mut conn), Msg::Hello { .. }));
            conn.send(&Msg::Welcome {
                version: PROTOCOL_VERSION,
                session_id: 1,
                app: proto::APP_VERSION.into(),
            })
            .unwrap();
            if helped {
                conn.send(&Msg::Helper(HelperNote::On)).unwrap();
            }
            thread::sleep(TURN_SAID_AFTER * 3);
            conn.send(&Msg::Ping { t_us: 5 }).unwrap();
            let mut said = Vec::new();
            loop {
                match next(&mut conn) {
                    Msg::Turn { mine } => said.push(mine),
                    Msg::Pong { t_us: 5 } => break,
                    _ => {}
                }
            }
            assert_eq!(said, turns, "the helper takes the input: {helped}");
            ev_tx.send(Event::Stop).unwrap();
            assert!(client.join().unwrap().is_ok());
        }
    }

    #[test]
    fn a_helper_that_lost_its_server_keeps_what_is_held_and_connects_again_at_once() {
        use std::io::Read;
        // (the helper, the server says that it ends, it was heard until then,
        // the connection broke off and was not closed in order, which what is
        // sent there hears first)
        for (helper, bye, heard, broke, by_sending) in [
            (true, false, false, false, false),
            (true, true, false, false, false),
            (false, false, false, false, false),
            // It ended there, and the user's Floe has nothing of its.
            (true, false, true, false, false),
            // The user's Floe may have its own connection still.
            (true, false, true, true, false),
            (false, false, true, true, false),
            #[cfg(unix)]
            (true, false, true, true, true),
        ] {
            let (listener, _udp) = loopback_ports();
            let addr = listener.local_addr().unwrap();
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let (ev_tx, ev_rx) = mpsc::channel();
            let cfg = ClientConfig {
                server: addr.into(),
                secret: "pw".into(),
                trust: pinned(),
                name: "test-desk".into(),
            };
            let client = {
                let ev_tx = ev_tx.clone();
                thread::spawn(move || {
                    let inj = InjectorHandle {
                        cmds: cmd_tx.into(),
                        direct: None,
                        clip: None,
                    };
                    let mode = Mode {
                        turn: &Staying(AtomicBool::new(true)),
                        grace: TURN_GRACE,
                        drags: false,
                        helper,
                        proof: None,
                        remote: &|| false,
                    };
                    serve_with(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx, &mode)
                })
            };
            let mut conn = accept(&listener);
            // One lost sooner waits before it connects again.
            for i in 0..22 {
                thread::sleep(Duration::from_millis(100));
                if heard {
                    conn.send(&Msg::Ping { t_us: i }).unwrap();
                }
            }
            // Its answers are there, unread: none meets the end on its way.
            thread::sleep(Duration::from_millis(300));
            while cmd_rx.try_recv().is_ok() {}
            let socket = conn.try_clone_socket().unwrap();
            let mut conn = Some(conn);
            if heard && !broke {
                // With nothing left to read there: what is not read makes
                // the end of a socket a reset.
                socket.shutdown(Shutdown::Write).unwrap();
                while matches!((&socket).read(&mut [0; 4096]), Ok(1..)) {}
                conn = None;
            } else if by_sending {
                #[cfg(unix)]
                sends_no_more(socket.peer_addr().unwrap());
                let ping = Msg::Ping { t_us: 99 };
                conn.as_mut().unwrap().send(&ping).unwrap();
            } else if bye {
                // Closed only once that was read, as the server does: Windows
                // drops what is not read yet.
                conn.as_mut().unwrap().send(&Msg::Bye).unwrap();
            } else {
                conn = None;
            }
            drop(socket);
            let since = Instant::now();
            let ended = loop {
                match cmd_rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                    c @ (Cmd::Lost | Cmd::Disconnected) => break c,
                    _ => {}
                }
            };
            drop(conn);
            let lost = helper && !bye && (!heard || broke);
            let want = if lost { Cmd::Lost } else { Cmd::Disconnected };
            assert_eq!(ended, want, "{helper} {bye} {heard} {broke} {by_sending}");
            let again = reached_within(&listener, RECONNECT_DELAY * 3);
            let took = since.elapsed();
            assert_eq!(took < RECONNECT_DELAY, lost, "{took:?}");
            let again = again.unwrap_or_else(|| {
                // Whether it comes later, and whether the listener takes one.
                let probe = TcpStream::connect_timeout(&addr, Duration::from_secs(1));
                let probed = probe.as_ref().map(|_| ()).map_err(|e| e.kind());
                let mut later = None;
                for _ in 0..2 {
                    let waited = Instant::now();
                    let came = reached_within(&listener, RECONNECT_DELAY * 5);
                    later = came.map(|s| (waited.elapsed(), s.peer_addr().ok()));
                    let its_own = probe.as_ref().ok().and_then(|p| p.local_addr().ok());
                    if later.as_ref().is_none_or(|l| l.1 != its_own) {
                        break;
                    }
                }
                panic!(
                    "not connected again ({helper} {bye} {heard} {broke} {by_sending}) {took:?} \
                     after it ended; the listener took a connection of this test: {probed:?}; \
                     the client came later: {later:?}"
                );
            });
            let again = welcomed(again);
            // As it lets the server go itself, it lets go of what is held.
            while cmd_rx.try_recv().is_ok() {}
            ev_tx.send(Event::Stop).unwrap();
            assert!(client.join().unwrap().is_ok());
            assert!(cmd_rx.try_iter().any(|c| c == Cmd::Disconnected));
            drop(again);
        }
    }

    /// Its connection broke off as it sent something, and the server is not
    /// there any more: what was held is let go of as soon as that shows.
    #[cfg(unix)]
    #[test]
    fn a_helper_that_cannot_send_lets_go_once_its_server_is_gone() {
        let (listener, _udp) = loopback_ports();
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: listener.local_addr().unwrap().into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let status = Arc::new(Status::new());
        let (events, its) = (ev_tx.clone(), status.clone());
        let client = thread::spawn(move || {
            let inj = InjectorHandle {
                cmds: cmd_tx.into(),
                direct: None,
                clip: None,
            };
            let mode = Mode {
                turn: &Staying(AtomicBool::new(true)),
                grace: TURN_GRACE,
                drags: false,
                helper: true,
                proof: None,
                remote: &|| false,
            };
            serve_with(&cfg, screen(), &inj, &its, &events, &ev_rx, &mode)
        });
        let mut conn = accept(&listener);
        // One lost sooner waits before it connects again, as long as it has
        // this one: on a busy computer that begins long after it was let in.
        let end = Instant::now() + Duration::from_secs(10);
        while status.snapshot().peer_apps.is_empty() {
            assert!(Instant::now() < end, "not connected");
            conn.send(&Msg::Ping { t_us: 0 }).unwrap();
            thread::sleep(Duration::from_millis(20));
        }
        for t_us in 0..22 {
            thread::sleep(Duration::from_millis(100));
            conn.send(&Msg::Ping { t_us }).unwrap();
        }
        drop(listener);
        sends_no_more(conn.try_clone_socket().unwrap().peer_addr().unwrap());
        conn.send(&Msg::Ping { t_us: 99 }).unwrap();
        let ended = |within| loop {
            match cmd_rx.recv_timeout(within).unwrap() {
                c @ (Cmd::Lost | Cmd::Disconnected) => break c,
                _ => {}
            }
        };
        // Told as the connection ends, and again after its threads did.
        assert_eq!(ended(Duration::from_secs(5)), Cmd::Lost);
        let since = Instant::now();
        while ended(crate::inject::LOST_FOR) != Cmd::Disconnected {}
        assert!(since.elapsed() < crate::inject::LOST_FOR);
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    /// Nothing can be sent any more by the socket of this process at `addr`.
    #[cfg(unix)]
    fn sends_no_more(addr: SocketAddr) {
        use std::os::fd::BorrowedFd;
        let fds = std::fs::read_dir("/dev/fd").unwrap();
        let fds = fds.filter_map(|f| f.ok()?.file_name().to_str()?.parse().ok());
        let its = fds.filter_map(|fd| {
            // SAFETY: only to have one of its own; one closed meanwhile gives
            // an error.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            let s = TcpStream::from(fd.try_clone_to_owned().ok()?);
            (s.local_addr().ok()? == addr && s.peer_addr().is_ok()).then_some(s)
        });
        let s = its.last().expect("no such socket");
        s.shutdown(Shutdown::Write).unwrap();
    }

    /// A turn of this side only while the helper takes the input.
    struct Helped;

    impl Turn for Helped {
        fn mine(&self) -> bool {
            false
        }

        fn stays(&self) -> bool {
            true
        }

        fn mine_helped(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_side_told_the_helper_takes_the_input_says_it_can_and_when_a_drag_is_over() {
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmds, rx) = crate::inject::cmd_channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let status = Arc::new(Status::new());
        let client = {
            let (ev_tx, status) = (ev_tx.clone(), status.clone());
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds,
                    direct: None,
                    clip: None,
                };
                let mode = Mode {
                    turn: &Helped,
                    grace: TURN_GRACE,
                    drags: true,
                    helper: false,
                    proof: None,
                    remote: &|| false,
                };
                serve_with(&cfg, screen(), &inj, &status, &ev_tx, &ev_rx, &mode)
            })
        };
        let wait = Duration::from_secs(5);
        let mut server = Answers(Aside::new(accept(&listener)), VecDeque::new());
        assert_eq!(server.next(), Msg::Turn { mine: false });
        server.took(&rx, Cmd::Turn);
        server.0.send(&Msg::Helper(HelperNote::On)).unwrap();
        server.took(&rx, Cmd::Helped(true));
        server.took(&rx, Cmd::Turn);
        assert_eq!(server.next(), Msg::Turn { mine: true });
        server.took(&rx, Cmd::Turn);
        server.0.send(&Msg::Helper(HelperNote::Here)).unwrap();
        server.took(&rx, Cmd::Beside { here: true });
        server.0.send(&Msg::Helper(HelperNote::Away)).unwrap();
        server.took(&rx, Cmd::Beside { here: false });

        // The rate of the motion that goes to the helper is shown here.
        for (hz, live) in [(125, true), (90, false)] {
            server
                .0
                .send(&Msg::Helper(HelperNote::Rate { hz, live }))
                .unwrap();
            let want = if live { Rate::Live(hz) } else { Rate::Last(hz) };
            let since = Instant::now();
            while status.snapshot().rate != want {
                assert!(since.elapsed() < wait, "{:?}", status.snapshot().rate);
                thread::sleep(Duration::from_millis(5));
            }
        }

        // A drag refused here is over, told once what was sent before it
        // went in.
        server.0.send(&Msg::Enter { x: 1, y: 1 }).unwrap();
        server
            .0
            .send(&Msg::DragFiles {
                transfer_id: 9,
                names: vec!["a".into()],
            })
            .unwrap();
        assert_eq!(server.next(), Msg::DragCancel { transfer_id: 9 });
        let early = server.within(TAKING_TURNS_POLL * 6);
        assert_eq!(early, None, "the Enter is not in yet");
        server.took(&rx, Cmd::Enter { x: 1, y: 1 });
        let done = Msg::Helper(HelperNote::DragDone(1));
        assert_eq!(server.next(), done);

        // The two take turns again; the connection's end ends it too.
        server.0.send(&Msg::Helper(HelperNote::Off)).unwrap();
        server.took(&rx, Cmd::Helped(false));
        server.took(&rx, Cmd::Turn);
        assert_eq!(server.next(), Msg::Turn { mine: false });
        server.took(&rx, Cmd::Turn);
        server.0.send(&Msg::Helper(HelperNote::On)).unwrap();
        server.took(&rx, Cmd::Helped(true));
        server.took(&rx, Cmd::Turn);
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
        let rest: Vec<Cmd> = rx.try_iter().filter(|c| *c != Cmd::Turn).collect();
        // What is held is let go of first, by the thread that ends it, and
        // once more at the very end.
        assert_eq!(rest.last(), Some(&Cmd::Disconnected));
        let (helped, rest): (Vec<Cmd>, Vec<Cmd>) =
            rest.into_iter().partition(|c| matches!(c, Cmd::Helped(_)));
        assert_eq!(helped, [Cmd::Helped(false)]);
        assert_eq!(rest, [Cmd::Disconnected; 2]);
    }

    #[test]
    fn a_server_that_asks_is_told_what_is_in_front_and_each_time_that_changes() {
        struct Fronted<'a>(&'a Mutex<Option<Instant>>, &'a AtomicU32);
        impl Turn for Fronted<'_> {
            fn mine(&self) -> bool {
                true
            }

            fn stays(&self) -> bool {
                true
            }

            fn own_front(&self) -> Option<Instant> {
                *self.0.lock().unwrap()
            }

            fn front_changes(&self) -> u32 {
                self.1.load(Ordering::Acquire)
            }
        }
        let came = AtomicU32::new(0);
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmds, _rx) = crate::inject::cmd_channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let status = Arc::new(Status::new());
        let own = Mutex::new(Some(Instant::now()));
        thread::scope(|s| {
            let client = {
                let ev_tx = ev_tx.clone();
                let (own, came, cfg, status) = (&own, &came, &cfg, &status);
                s.spawn(move || {
                    let inj = InjectorHandle {
                        cmds,
                        direct: None,
                        clip: None,
                    };
                    let mode = Mode {
                        turn: &Fronted(own, came),
                        grace: TURN_GRACE,
                        drags: true,
                        helper: false,
                        proof: None,
                        remote: &|| false,
                    };
                    serve_with(cfg, screen(), &inj, status, &ev_tx, &ev_rx, &mode)
                })
            };
            // Also as an assertion fails: the scope waits for the client.
            struct Stops(mpsc::Sender<Event>);
            impl Drop for Stops {
                fn drop(&mut self) {
                    let _ = self.0.send(Event::Stop);
                }
            }
            let stops = Stops(ev_tx.clone());
            let mut conn = accept(&listener);
            let changes = |to: bool| {
                *own.lock().unwrap() = to.then(Instant::now);
                ev_tx.send(Event::Look).unwrap();
            };
            // One that does not ask (0.4) would end the connection.
            changes(false);
            changes(true);
            thread::sleep(Duration::from_millis(300));
            conn.send(&Msg::Ping { t_us: 1 }).unwrap();
            let first = next(&mut conn);
            assert_eq!(first, Msg::Pong { t_us: 1 }, "told before it asked");
            let ask = |n| Msg::Helper(HelperNote::AskFront(n));
            let told = |n, own_ms| {
                Msg::Helper(HelperNote::Front {
                    n,
                    own_ms,
                    only_ms: own_ms,
                })
            };
            conn.send(&ask(0)).unwrap();
            assert_eq!(next(&mut conn), told(0, 1));
            changes(false);
            assert_eq!(next(&mut conn), told(0, 0));
            // Another administrator's came in its place: said again.
            came.fetch_add(1, Ordering::AcqRel);
            ev_tx.send(Event::Look).unwrap();
            assert_eq!(next(&mut conn), told(0, 0));
            changes(true);
            assert_eq!(next(&mut conn), told(0, 1));
            // Another of the user's own came: nothing is said of it.
            came.fetch_add(1, Ordering::AcqRel);
            ev_tx.send(Event::Look).unwrap();
            // Another came between, and is gone again.
            changes(true);
            assert_eq!(next(&mut conn), told(0, 0));
            assert_eq!(next(&mut conn), told(0, 1));
            // Asked again, as the helper takes the input again.
            conn.send(&ask(0)).unwrap();
            assert_eq!(next(&mut conn), told(0, 1));
            // Another window came by then: said beside the answer.
            *own.lock().unwrap() = None;
            conn.send(&ask(0)).unwrap();
            assert_eq!(next(&mut conn), told(0, 0));
            assert_eq!(next(&mut conn), told(0, 0));
            // For how long is not known here: as an administrator's.
            conn.send(&ask(7)).unwrap();
            assert_eq!(next(&mut conn), told(7, 0));
            drop(stops);
            assert!(client.join().unwrap().is_ok());
        });
    }

    #[test]
    fn a_helper_with_a_key_proves_it_says_what_is_in_front_and_that_it_leaves() {
        struct Own<'a>(&'a AtomicBool);
        impl Turn for Own<'_> {
            fn mine(&self) -> bool {
                true
            }

            fn stays(&self) -> bool {
                true
            }

            fn own(&self, _: bool) -> Option<(bool, bool)> {
                Some((self.0.load(Ordering::Acquire), true))
            }
        }
        // It is taken away for good (`forget`), or the server knows another.
        for (forget, known) in [(false, true), (true, true), (false, false)] {
            let case = (forget, known);
            // Whether its last word was written in the time the client waits for
            // that.
            let once = || {
                let (listener, _udp) = loopback_ports();
                let (cmds, _rx) = crate::inject::cmd_channel();
                let (ev_tx, ev_rx) = mpsc::channel();
                let cfg = ClientConfig {
                    server: listener.local_addr().unwrap().into(),
                    secret: "pw".into(),
                    trust: pinned(),
                    name: "test-desk".into(),
                };
                let status = Arc::new(Status::new());
                let key = proto::Identity::generate().unwrap();
                let fingerprint = key.fingerprint();
                let heard = Arc::new(Mutex::new(Vec::new()));
                let hears = {
                    let heard = heard.clone();
                    move |known| heard.lock().unwrap().push(known)
                };
                let proof = Arc::new(crate::HelperKey::new(key).hearing(hears));
                let own = AtomicBool::new(true);
                thread::scope(|s| {
                    let client = {
                        let ev_tx = ev_tx.clone();
                        let (own, cfg, status, proof) = (&own, &cfg, &status, proof.clone());
                        s.spawn(move || {
                            let inj = InjectorHandle {
                                cmds,
                                direct: None,
                                clip: None,
                            };
                            let mode = Mode {
                                turn: &Own(own),
                                grace: TURN_GRACE,
                                drags: false,
                                helper: true,
                                proof: Some(proof),
                                remote: &|| false,
                            };
                            serve_with(cfg, screen(), &inj, status, &ev_tx, &ev_rx, &mode)
                        })
                    };
                    struct Stops<'a>(mpsc::Sender<Event>, &'a Status);
                    impl Drop for Stops<'_> {
                        fn drop(&mut self) {
                            self.1.request_quit();
                            let _ = self.0.send(Event::Stop);
                        }
                    }
                    let stops = Stops(ev_tx.clone(), &status);
                    let (stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut conn = Conn::server(stream, "pw", server_id()).unwrap();
                    assert!(matches!(
                        conn.recv().unwrap(),
                        Msg::Hello { helper: true, .. }
                    ));
                    // Right behind the Hello, and good for this connection and
                    // this client's name alone.
                    let Msg::Helper(HelperNote::Proof { key, sig }) = conn.recv().unwrap() else {
                        panic!("{case:?}: the proof comes first");
                    };
                    let proves = proto::HelperProof { key, sig };
                    let binding = conn.binding();
                    assert_eq!(proves.proves(&binding, "test-desk"), Some(fingerprint));
                    assert_eq!(proves.proves(&binding, "another"), None);
                    assert_eq!(proves.proves(&[7; proto::BINDING_LEN], "test-desk"), None);
                    conn.send(&Msg::Welcome {
                        version: PROTOCOL_VERSION,
                        session_id: 1,
                        app: proto::APP_VERSION.into(),
                    })
                    .unwrap();
                    let note = |n| Msg::Helper(n);
                    let said = |conn: &mut Conn| loop {
                        match next(conn) {
                            Msg::Turn { .. } | Msg::Pong { .. } => {}
                            m => break m,
                        }
                    };
                    conn.send(&note(HelperNote::Proven(known))).unwrap();
                    if !known {
                        // It ends this connection, and says why where it is seen.
                        wait_until(|| *heard.lock().unwrap() == [false]);
                        drop(stops);
                        assert!(client.join().unwrap().is_ok());
                        return true;
                    }
                    assert_eq!(said(&mut conn), note(HelperNote::Own(true)), "{case:?}");
                    for to in [false, true] {
                        own.store(to, Ordering::Release);
                        ev_tx.send(Event::Look).unwrap();
                        assert_eq!(said(&mut conn), note(HelperNote::Own(to)), "{case:?}");
                    }
                    wait_until(|| *heard.lock().unwrap() == [true]);
                    if forget {
                        proof.forget();
                    }
                    // Asked to end by its service.
                    status.request_quit();
                    let asked = Instant::now();
                    let last = loop {
                        match conn.recv() {
                            Ok(Msg::Turn { .. } | Msg::Pong { .. } | Msg::Ping { .. }) => {}
                            m => break m,
                        }
                    };
                    let long = asked.elapsed();
                    drop(stops);
                    assert!(client.join().unwrap().is_ok());
                    match last {
                        Ok(m) => assert_eq!(m, note(HelperNote::Leaves { forget }), "{case:?}"),
                        Err(e) => assert!(long >= LEAVES_WAIT, "{case:?}: {e} after {long:?}"),
                    }
                    long < LEAVES_WAIT
                })
            };
            assert!((0..5).any(|_| once()), "{case:?}: never in time");
        }
    }

    /// Waits up to 5 s for `done`.
    fn wait_until(done: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < until, "not within 5 s");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_side_beside_the_helper_says_when_the_files_of_a_copy_are_in() {
        use crate::cliplink::tests::{Boxed, FakeClipboard};
        struct Sink;
        impl dnd::sink::DragSink for Sink {
            fn begin(&mut self, _: Vec<std::path::PathBuf>) -> Result<(), String> {
                Ok(())
            }
            fn cancel(&mut self) {}
        }
        let root = std::env::temp_dir().join(format!("floe-client-in-{}", std::process::id()));
        let src = root.join("one.txt");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&src, "one").unwrap();
        let link = Arc::new(ClipLink::start(Box::new(Boxed(FakeClipboard::default()))).unwrap());
        link.enable_files(root.join("client"));
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let control = accept(&listener);
            let (s, _) = listener.accept().unwrap();
            let mut files = Conn::server_for(s, "pw", server_id(), proto::Channel::Files).unwrap();
            assert!(matches!(files.recv().unwrap(), Msg::Welcome { .. }));
            (control, files)
        });
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, _ev_rx) = mpsc::channel();
        let inj = InjectorHandle {
            cmds: cmd_tx.into(),
            direct: None,
            clip: Some(link),
        };
        let mode = Mode {
            turn: &Always,
            grace: TURN_GRACE,
            drags: false,
            helper: false,
            proof: None,
            remote: &|| false,
        };
        let sink = Beginner::start(Arc::new(Mutex::new(Box::new(Sink)))).unwrap();
        let conn =
            Connection::open(&cfg, reach(&cfg), &screen(), &inj, &sink, &ev_tx, 1, &mode).unwrap();
        let (mut control, files) = server.join().unwrap();
        files.set_read_timeout(None).unwrap();
        let socket = files.try_clone_socket().unwrap();
        let from = clip::files::Files::new(root.join("server"), Box::new(|_| {}));
        from.attach(files, socket).unwrap();
        // What it says of files that are in, once a ping after them came
        // back; a server that does not know the message hears nothing.
        let mut said = |helped: bool| {
            if helped {
                control.send(&Msg::Helper(HelperNote::On)).unwrap();
                control.send(&Msg::Ping { t_us: 1 }).unwrap();
                while control.recv().unwrap() != (Msg::Pong { t_us: 1 }) {}
            }
            let id = clip::files::copy_id();
            assert!(from.send_as(id, vec![src.clone()]));
            let file = root.join("client").join(clip::files::dir_name(id));
            let since = Instant::now();
            while helped != conn.helped.on() || !file.join("one.txt").exists() {
                assert!(since.elapsed() < Duration::from_secs(5), "not in");
                thread::sleep(Duration::from_millis(5));
            }
            thread::sleep(Duration::from_millis(500));
            control.send(&Msg::Ping { t_us: 2 }).unwrap();
            let mut notes = Vec::new();
            loop {
                match control.recv().unwrap() {
                    Msg::Pong { t_us: 2 } => return (id, notes),
                    Msg::Helper(n) => notes.push(n),
                    _ => {}
                }
            }
        };
        assert_eq!(said(false).1, []);
        let (id, notes) = said(true);
        assert_eq!(notes, [HelperNote::FilesIn(id)]);
        conn.end(true, false);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_side_that_hung_does_not_answer_and_drops_what_went_elsewhere_meanwhile() {
        let (listener, udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmds, rx) = crate::inject::cmd_channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds,
                    direct: None,
                    clip: None,
                };
                let mode = Mode {
                    turn: &Helped,
                    grace: TURN_GRACE,
                    drags: false,
                    helper: true,
                    proof: None,
                    remote: &|| false,
                };
                serve_with(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx, &mode)
            })
        };
        let key = |code, down| Msg::Key { code, down };
        let kept = || Msg::Helper(HelperNote::Kept);
        let conn = accept(&listener);
        // Hears the client out until `done` says so of all it said, answering
        // its own pings only when `answer`. However long that takes on a
        // busy computer: what is waited for either comes or is missing.
        let hear = |conn: &mut Aside, answer: bool, done: &mut dyn FnMut(&[Msg]) -> bool| {
            let (mut got, since) = (Vec::new(), Instant::now());
            while !done(&got) {
                assert!(since.elapsed() < Duration::from_secs(10), "only {got:?}");
                match conn.within(Duration::from_millis(10)) {
                    Some(Msg::Ping { t_us }) if answer => {
                        conn.send(&Msg::Pong { t_us }).unwrap();
                    }
                    Some(m) => got.push(m),
                    None => {}
                }
            }
            got
        };
        let answered = |conn: &mut Aside, answer: bool, t_us| {
            conn.send(&Msg::Ping { t_us }).unwrap();
            hear(conn, answer, &mut |got| {
                // That its turn changed may get to the injector only now,
                // after what was there was applied: no ping is answered
                // while that waits.
                let mut late: Vec<Cmd> = rx.try_iter().collect();
                assert!(late.iter().all(|c| *c == Cmd::Turn), "{late:?}");
                let n = late.len();
                rx.drop_stale(&mut late);
                rx.applied(n);
                got.contains(&Msg::Pong { t_us })
            })
        };
        // Takes commands off the queue until `last` is there. They are not
        // applied yet: to the client they wait still.
        let taken = |conn: &mut Aside, batch: &mut Vec<Cmd>, last: Cmd| {
            hear(conn, true, &mut |_| {
                batch.extend(rx.try_iter());
                batch.contains(&last)
            })
        };
        let apply = |batch: &mut Vec<Cmd>| {
            let mut got = std::mem::take(batch);
            let n = got.len();
            rx.drop_stale(&mut got);
            rx.applied(n);
            got.retain(|c| *c != Cmd::Turn);
            got
        };
        let mut batch = Vec::new();
        // A motion that moves nothing: told of, and not put in.
        let mut filter = MotionFilter::new(conn.udp_rx_key());
        let (_, from) = first_to(&udp, &mut filter);
        let heard_on = udp.try_clone().unwrap();
        let mut motion = conn.motion_sender(udp, from);
        let mut conn = Aside::new(conn);
        motion
            .send(proto::MOTION_PROBE, proto::MOTION_PROBE)
            .unwrap();
        let hears = Msg::Helper(HelperNote::Hears);
        hear(&mut conn, true, &mut |got| got.contains(&hears));
        motion.send(5, 6).unwrap();
        let at = Cmd::Motion(Pos::new(5, 6));
        let mut said = taken(&mut conn, &mut batch, at);
        let mut got = apply(&mut batch);
        got.retain(|c| matches!(c, Cmd::Motion(_)));
        assert_eq!(got, [at]);

        conn.send(&Msg::Helper(HelperNote::On)).unwrap();
        conn.send(&Msg::Enter { x: 1, y: 1 }).unwrap();
        said.extend(taken(&mut conn, &mut batch, Cmd::Enter { x: 1, y: 1 }));
        apply(&mut batch);
        said.extend(answered(&mut conn, true, 5001));
        assert!(!said.contains(&hears), "told of once: {said:?}");

        // Pinged often, it says that it gets on past the control channel too,
        // and no more once it does not.
        let beats = |udp: &UdpSocket, filter: &mut MotionFilter, ms| {
            udp.set_read_timeout(Some(Duration::from_millis(20)))
                .unwrap();
            let (since, mut n, mut buf) = (Instant::now(), 0, [0u8; 64]);
            while since.elapsed() < Duration::from_millis(ms) {
                // What it says of the input datagrams is under another key.
                if let Ok((len, _)) = udp.recv_from(&mut buf)
                    && let Ok(m) = filter.open(&buf[..len])
                {
                    n += u32::from(m.y == proto::KEEPALIVE_BEAT);
                }
            }
            n
        };
        assert_eq!(beats(&heard_on, &mut filter, 300), 0);
        for t_us in [6001, 6002] {
            conn.send(&Msg::Ping { t_us }).unwrap();
        }
        // Pinged on as by the server, with what else gets to the injector taken
        // off: to the client that waits otherwise, and it beats no more.
        let two_beats = |conn: &mut Aside, filter: &mut MotionFilter| {
            let (since, mut n) = (Instant::now(), 0);
            while n < 2 {
                assert!(since.elapsed() < Duration::from_secs(10), "{n} beats");
                answered(conn, true, 6100);
                n += beats(&heard_on, filter, 50);
            }
        };
        two_beats(&mut conn, &mut filter);
        conn.send(&key(29, true)).unwrap();
        let down = |code| command_of(&key(code, true)).unwrap();
        taken(&mut conn, &mut batch, down(29));
        // It beats for [`BEATS_FOR`] after the pings if it does not notice,
        // about 30 times; a busy computer only makes that fewer.
        let mut after = 0;
        loop {
            let n = beats(&heard_on, &mut filter, 500);
            after += n;
            assert!(after < 10, "a key waits");
            if n == 0 {
                break;
            }
        }
        assert_eq!(apply(&mut batch), [down(29)]);
        for t_us in [6003, 6004] {
            answered(&mut conn, true, t_us);
        }
        two_beats(&mut conn, &mut filter);
        // The next ping comes late enough for it to look again, after one
        // that found nothing waiting.
        thread::sleep(BEAT);
        answered(&mut conn, true, 6005);
        thread::sleep(BEAT);

        // Keys wait in the injector for a while: pings go unanswered.
        conn.send(&key(30, true)).unwrap();
        taken(&mut conn, &mut batch, down(30));
        conn.send(&Msg::Ping { t_us: 7001 }).unwrap();
        thread::sleep(BEAT);
        conn.send(&Msg::Ping { t_us: 7002 }).unwrap();
        // The input went elsewhere: that key does not go in here any more.
        conn.send(&kept()).unwrap();
        let mut said = taken(&mut conn, &mut batch, Cmd::Kept);
        assert_eq!(apply(&mut batch), [Cmd::Kept]);
        thread::sleep(BEAT);
        said.extend(answered(&mut conn, true, 7003));
        assert_eq!(said, [Msg::Pong { t_us: 7003 }]);

        // Here again, then nothing comes for a while: what comes then waits
        // for the server to say what else is on the way.
        let enter = Cmd::Enter { x: 2, y: 2 };
        conn.send(&Msg::Enter { x: 2, y: 2 }).unwrap();
        taken(&mut conn, &mut batch, enter);
        assert_eq!(apply(&mut batch), [enter]);
        thread::sleep(LATE_AFTER);
        conn.send(&key(31, true)).unwrap();
        let asked = hear(&mut conn, false, &mut |got| !got.is_empty());
        let [Msg::Ping { t_us }] = asked[..] else {
            panic!("{asked:?}");
        };
        // Nothing goes in meanwhile, and no answer says that it did.
        conn.send(&Msg::Ping { t_us: 8001 }).unwrap();
        assert_eq!(conn.within(Duration::from_millis(200)), None);
        batch.extend(rx.try_iter());
        assert_eq!(apply(&mut batch), []);
        conn.send(&kept()).unwrap();
        conn.send(&Msg::Pong { t_us }).unwrap();
        let mut said = taken(&mut conn, &mut batch, Cmd::Kept);
        assert_eq!(apply(&mut batch), [Cmd::Kept]);
        said.extend(answered(&mut conn, true, 8002));
        assert!(said.contains(&Msg::Pong { t_us: 8002 }), "{said:?}");

        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn after_a_pause_a_key_goes_in_though_the_control_channel_is_held_up() {
        let (listener, udp) = loopback_ports();
        udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (cmds, rx) = crate::inject::cmd_channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: listener.local_addr().unwrap().into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds,
                    direct: None,
                    clip: None,
                };
                let mode = Mode {
                    turn: &Helped,
                    grace: TURN_GRACE,
                    drags: false,
                    helper: true,
                    proof: None,
                    remote: &|| false,
                };
                serve_with(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx, &mode)
            })
        };
        // Nothing goes over TCP here.
        let conn = accept(&listener);
        let here = udp.local_addr().unwrap().ip();
        let (mut inputs, peer) = conn.input_sender(udp.try_clone().unwrap(), here);
        let mut says = MotionFilter::new(conn.input_rx_key());
        let mut asked = || {
            let mut buf = [0; 64];
            loop {
                let (n, from) = udp.recv_from(&mut buf).unwrap();
                if let Ok(m) = says.open(&buf[..n]) {
                    return peer.heard(from, &m).1;
                }
            }
        };
        // The commands until `last`, however long a busy computer takes.
        let came = |last: Cmd| {
            let mut got = Vec::new();
            while !got.contains(&last) {
                match rx.recv_timeout(Duration::from_secs(10)) {
                    Ok(c) => got.push(c),
                    Err(e) => panic!("no {last:?} after {got:?}: {e}"),
                }
            }
            rx.applied(got.len());
            got.retain(|c| *c != Cmd::Turn);
            got
        };
        assert_eq!(asked(), None);
        let key = |code| Msg::Key { code, down: true };
        for m in [Msg::Helper(HelperNote::On), Msg::Enter { x: 1, y: 1 }] {
            inputs.goes(&m, Instant::now(), true);
        }
        came(Cmd::Enter { x: 1, y: 1 });
        thread::sleep(LATE_AFTER);
        inputs.goes(&key(31), Instant::now(), true);
        let n = loop {
            if let Some(n) = asked() {
                break n;
            }
        };
        assert!(rx.try_iter().all(|c| c == Cmd::Turn));
        inputs.goes(&key(32), Instant::now(), true);
        inputs.aside(&Msg::Pong { t_us: n.into() });
        let want = [31, 32].map(|k| command_of(&key(k)).unwrap());
        assert_eq!(came(want[1]), want);
        // Not asked any more, but for a pause this computer made itself.
        inputs.goes(&key(33), Instant::now(), true);
        let since = Instant::now();
        while let Some(n) = asked() {
            assert!(since.elapsed() < Duration::from_secs(10), "asks on");
            inputs.aside(&Msg::Pong { t_us: n.into() });
        }
        let last = command_of(&key(33)).unwrap();
        assert_eq!(came(last), [last]);
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn an_injector_at_the_same_thing_at_two_looks_hangs() {
        let t = Instant::now();
        let at = |n: u64| t + BEAT * n as u32;
        let mut b = Beat::default();
        let waits = [Some(3), None, None];
        let nothing = [None; 3];
        assert!(!b.hangs(waits, at(0)), "the first look");
        assert!(!b.hangs(waits, at(0) + BEAT / 2), "too soon to tell");
        assert!(b.hangs(waits, at(1)));
        assert!(b.hangs(nothing, at(1) + BEAT / 2), "too soon to tell");
        assert!(!b.hangs(nothing, at(2)));
        // At work both times, at another thing.
        assert!(!b.hangs([Some(4), Some(1), None], at(3)));
        assert!(!b.hangs([Some(5), Some(2), Some(1)], at(4)));
        assert!(b.hangs([Some(6), Some(2), Some(3)], at(5)));
        assert!(b.hangs([None, None, Some(3)], at(6)));
        assert!(!b.hangs([None, None, Some(5)], at(7)));
    }

    #[test]
    fn beats_go_only_while_the_server_pings_often_and_a_while_after() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut p = Pings::default();
        p.came(ms(0));
        p.came(ms(1000));
        p.came(ms(2000));
        assert!(!p.watched(ms(2000)), "the cursor is elsewhere");
        p.came(ms(2200));
        assert!(p.watched(ms(2200)) && p.watched(ms(5199)));
        assert!(!p.watched(ms(5200)));
        assert!(p.beat_due(ms(2200)));
        assert!(!p.beat_due(ms(2299)));
        assert!(p.beat_due(ms(2300)));
    }

    #[test]
    fn what_comes_after_a_pause_waits_and_is_dropped_only_where_the_input_left() {
        let key = |code| Msg::Key { code, down: true };
        let ping = Msg::Ping { t_us: 99 };
        let kept = Msg::Helper(HelperNote::Kept);
        let enter = Msg::Enter { x: 0, y: 0 };
        let t = Instant::now();
        // What goes on of `came` after a pause, once the ping is answered.
        let after = |here: bool, helped: bool, pause: Duration, came: &[Msg]| {
            let (mut late, mut ready) = (Late::default(), VecDeque::new());
            if here {
                assert_eq!(late.came(enter.clone(), helped, t, &mut ready), None);
            } else {
                late.came(ping.clone(), helped, t, &mut ready);
            }
            ready.clear();
            let mut asked = None;
            for m in came {
                let ask = late.came(m.clone(), helped, t + pause, &mut ready);
                assert!(asked.is_none() || ask.is_none(), "asked twice");
                asked = asked.or(ask);
            }
            let before: Vec<Msg> = ready.drain(..).collect();
            if let Some(Msg::Ping { t_us }) = asked {
                late.came(Msg::Pong { t_us }, helped, t + pause, &mut ready);
            }
            (before, Vec::from(ready))
        };
        let came = [ping.clone(), key(30), kept.clone(), enter.clone(), key(31)];
        assert_eq!(
            after(true, true, LATE_AFTER, &came),
            (
                vec![ping.clone()],
                vec![kept.clone(), enter.clone(), key(31)]
            )
        );
        // The input stayed: nothing is lost.
        assert_eq!(
            after(true, true, LATE_AFTER, &[key(30), key(31)]),
            (vec![], vec![key(30), key(31)])
        );
        // A ping behind one that waits is not answered before that went in.
        let pinged = [ping.clone(), key(30), ping.clone(), key(31)];
        assert_eq!(
            after(true, true, LATE_AFTER, &pinged),
            (vec![ping.clone()], vec![key(30), ping.clone(), key(31)])
        );
        // Not where the cursor is elsewhere, nor where the two take turns.
        for (here, helped) in [(false, true), (true, false)] {
            let got = after(here, helped, LATE_AFTER, &came);
            assert_eq!(got, (came.to_vec(), vec![]));
        }
        // Held up while the cursor came here and left again: what was
        // clicked and typed here in between is out of date too.
        let came = [enter.clone(), key(30), kept.clone(), ping.clone()];
        let rest = vec![enter.clone(), kept.clone(), ping.clone()];
        let want = (vec![], rest);
        assert_eq!(after(false, true, LATE_ENTER_AFTER, &came), want);
        // An `Enter` after a usual rest does not wait.
        let rest = Duration::from_millis(1100);
        assert_eq!(after(false, true, rest, &came), (came.to_vec(), vec![]));
    }

    #[test]
    fn a_closed_file_channel_is_tried_again_ever_further_apart_until_it_opens() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut b = Backoff::new(t0);
        // Open: nothing to do, and the waits start over.
        assert!(!b.due(at(5_000), true));
        // It closes: the first try 2 s after it was last seen open.
        assert!(!b.due(at(6_000), false));
        assert!(b.due(at(7_000), false));
        // Then 4 s, 8 s, ... apart.
        assert!(!b.due(at(10_900), false));
        assert!(b.due(at(11_000), false));
        assert!(!b.due(at(18_900), false));
        assert!(b.due(at(19_000), false));
        // Never more than a minute apart.
        let mut now = 19_000;
        for _ in 0..10 {
            now += FILES_AGAIN_MOST.as_millis() as u64;
            assert!(b.due(at(now), false));
        }
        assert_eq!(b.wait, FILES_AGAIN_MOST);
        // Open again: the next close is tried 2 s after.
        assert!(!b.due(at(now + 1), true));
        assert!(b.due(at(now + 1 + 2_000), false));
    }

    /// What a busy CI runner adds to a few looks of [`TURN_POLL`] or
    /// [`TAKING_TURNS_POLL`]: a wait bounded by them is still far below the
    /// grace of a turn.
    const SCHED_SLACK: Duration = Duration::from_millis(300);

    /// A turn that is always this side's, counting how often it is asked.
    #[derive(Default)]
    struct Counted {
        changes: AtomicBool,
        quiet: AtomicBool,
        asked: AtomicUsize,
    }

    impl Turn for Counted {
        fn mine(&self) -> bool {
            self.asked.fetch_add(1, Ordering::Relaxed);
            true
        }

        fn changes(&self) -> bool {
            self.changes.load(Ordering::Relaxed)
        }

        fn quiet(&self) -> bool {
            self.quiet.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn a_turn_is_asked_for_often_only_where_it_may_change_unheard() {
        let turn = Counted::default();
        let polled = |changes, quiet, told| {
            turn.changes.store(changes, Ordering::Relaxed);
            turn.quiet.store(quiet, Ordering::Relaxed);
            let mode = Mode {
                turn: &turn,
                grace: TURN_GRACE,
                drags: false,
                helper: false,
                proof: None,
                remote: &|| false,
            };
            polls(&mode, told)
        };
        assert!(!Always.changes(), "a client alone on its desktop");
        for (quiet, told) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(polled(false, quiet, told), (QUIT_POLL, TURN_POLL));
        }
        let often = (TAKING_TURNS_POLL, TAKING_TURNS_POLL);
        assert_eq!(polled(true, false, false), often);
        assert_eq!(polled(true, false, true), often, "it changed of late");
        assert_eq!(polled(true, true, false), often, "the windows count");
        // Each time it wakes it asks.
        assert_eq!(polled(true, true, true), (QUIT_POLL, Duration::ZERO));
    }

    #[test]
    fn a_client_whose_turn_stays_is_left_to_rest_and_looks_when_told() {
        const OVER: Duration = Duration::from_millis(1500);
        const LOOKS: usize = 50;
        for changes in [false, true] {
            let (listener, _udp) = loopback_ports();
            let addr = listener.local_addr().unwrap();
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let (ev_tx, ev_rx) = mpsc::channel();
            let cfg = ClientConfig {
                server: addr.into(),
                secret: "pw".into(),
                trust: pinned(),
                name: "test-desk".into(),
            };
            // As the input helper's service starts, or stops, meanwhile.
            let turn = Arc::new(Counted {
                changes: AtomicBool::new(!changes),
                quiet: AtomicBool::new(true),
                asked: AtomicUsize::new(0),
            });
            let client = {
                let (ev_tx, turn) = (ev_tx.clone(), turn.clone());
                thread::spawn(move || {
                    let inj = InjectorHandle {
                        cmds: cmd_tx.into(),
                        direct: None,
                        clip: None,
                    };
                    let mode = Mode {
                        turn: &*turn,
                        grace: TURN_GRACE,
                        drags: false,
                        helper: false,
                        proof: None,
                        remote: &|| false,
                    };
                    serve_with(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx, &mode)
                })
            };
            let mut conn = accept(&listener);
            turn.changes.store(changes, Ordering::Relaxed);
            if changes {
                conn.send(&Msg::Helper(HelperNote::On)).unwrap();
                while cmd_rx.recv_timeout(Duration::from_secs(5)).unwrap() != Cmd::Helped(true) {}
            }
            thread::sleep(QUIT_POLL * 2);
            // At most as often as it wakes for a quit request, or the turn:
            // a slow computer only asks less.
            let since = Instant::now();
            let from = turn.asked.load(Ordering::Relaxed);
            thread::sleep(OVER);
            let asked = turn.asked.load(Ordering::Relaxed) - from;
            let every = if changes { QUIT_POLL } else { TURN_POLL };
            let most = (since.elapsed().as_millis() / every.as_millis()) as usize + 2;
            assert!(asked <= most, "{changes}: asked {asked} times, not {most}");

            // It looks for each event, without waiting.
            let from = turn.asked.load(Ordering::Relaxed);
            for _ in 0..LOOKS {
                ev_tx.send(Event::Look).unwrap();
            }
            ev_tx.send(Event::Stop).unwrap();
            assert!(client.join().unwrap().is_ok());
            let asked = turn.asked.load(Ordering::Relaxed) - from;
            assert!(asked >= LOOKS, "{changes}: asked {asked} times");
            drop(conn);
        }
    }

    #[test]
    fn a_change_no_event_told_of_is_seen_all_the_same() {
        /// A turn that ends while it is taken for quiet.
        struct Unheard(AtomicBool);
        impl Turn for Unheard {
            fn mine(&self) -> bool {
                self.0.load(Ordering::Relaxed)
            }
            fn stays(&self) -> bool {
                true
            }
            fn quiet(&self) -> bool {
                true
            }
        }
        let (listener, _udp) = loopback_ports();
        let cfg = ClientConfig {
            server: listener.local_addr().unwrap().into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let turn = Arc::new(Unheard(AtomicBool::new(true)));
        let client = {
            let (ev_tx, turn) = (ev_tx.clone(), turn.clone());
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: None,
                };
                let mode = Mode {
                    turn: &*turn,
                    grace: TURN_GRACE,
                    drags: false,
                    helper: false,
                    proof: None,
                    remote: &|| false,
                };
                serve_with(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx, &mode)
            })
        };
        let mut conn = accept(&listener);
        conn.send(&Msg::Helper(HelperNote::On)).unwrap();
        for mine in [false, true] {
            turn.0.store(mine, Ordering::Relaxed);
            assert_eq!(next(&mut conn), Msg::Turn { mine });
        }
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn the_main_loop_wakes_for_the_next_beat_and_look_at_the_injector() {
        let t = Instant::now();
        let at = |n| t + Duration::from_millis(n);
        let ms = Duration::from_millis;
        let mut pings = Pings::default();
        let mut beat = Beat::default();
        assert_eq!(pings.beat_in(&beat, t, false), Duration::MAX, "not watched");
        assert!(!pings.came(at(0)));
        assert!(pings.came(at(200)), "watched from here on");
        assert!(!pings.came(at(400)), "still");
        // Nothing went yet: soon, but not without a pause.
        assert_eq!(pings.beat_in(&beat, at(400), false), ms(1));
        assert!(!beat.hangs([Some(1), None, None], at(400)));
        assert!(pings.beat_due(at(400)));
        assert_eq!(pings.beat_in(&beat, at(400), false), BEATS_EVERY);
        assert!(pings.beat_due(at(500)));
        assert_eq!(pings.beat_in(&beat, at(500), false), ms(50), "the injector");
        // It hangs: no beat goes, so none is waited for.
        assert!(beat.hangs([Some(1), None, None], at(550)));
        assert_eq!(pings.beat_in(&beat, at(650), false), ms(50));
        // One that says what is in front goes on saying so.
        assert_eq!(pings.beat_in(&beat, at(650), true), ms(1));
        assert_eq!(
            pings.beat_in(&beat, at(400) + BEATS_FOR, false),
            Duration::MAX
        );
        assert_eq!(
            pings.beat_in(&beat, at(400) + BEATS_FOR, true),
            Duration::MAX
        );
    }

    #[test]
    fn a_helper_vouches_only_for_what_was_the_users_own_all_the_while() {
        let t = Instant::now();
        let mut v = Vouch::default();
        assert!(!v.holds(t), "nothing looked at yet");
        // The first look does not know what was before it.
        assert_eq!(v.looked(true, false, t), Some(true));
        assert!(!v.holds(t));
        assert_eq!(v.looked(true, true, t), None, "told once");
        assert!(v.holds(t));
        // A UAC prompt came and went between two looks.
        assert_eq!(v.looked(true, false, t), None);
        assert!(!v.holds(t));
        assert_eq!(v.looked(true, true, t), None);
        assert!(v.holds(t));
        // It is there: said at once, and nothing is vouched for.
        assert_eq!(v.looked(false, true, t), Some(false));
        assert!(!v.holds(t));
        assert_eq!(v.looked(false, true, t), None);
        assert!(!v.holds(t));
        // Gone: not for the time before this look.
        assert_eq!(v.looked(true, true, t), Some(true));
        assert!(!v.holds(t));
        assert_eq!(v.looked(true, true, t), None);
        assert!(v.holds(t));
        // Not the user's at one look of several between two keepalives.
        v.looked(false, true, t);
        v.looked(true, true, t);
        assert!(!v.holds(t));
        // The thread that looks is kept from it, as by a program that takes
        // every processor: another thread's keepalive does not go by what it
        // saw last, nor does the first one after it looks again.
        assert_eq!(v.looked(true, true, t), None);
        assert!(v.holds(t + VOUCH_FRESH));
        assert!(!v.holds(t + VOUCH_FRESH + Duration::from_millis(1)));
        let later = t + Duration::from_secs(3);
        assert_eq!(v.looked(true, true, later), None);
        assert!(!v.holds(later), "it did not look meanwhile");
        assert_eq!(v.looked(true, true, later), None);
        assert!(v.holds(later));
    }

    #[test]
    fn the_keepalives_of_a_helper_vouch_only_with_a_key_the_server_took() {
        let t = Instant::now();
        let without = super::Helped::default();
        without.vouch().looked(true, true, t);
        without.vouch().looked(true, true, t);
        assert_eq!(without.keepalive_own(t), 0, "as to a server of 0.4");
        let key = proto::Identity::generate().unwrap();
        let with = super::Helped {
            helper: true,
            proof: Some(Arc::new(crate::HelperKey::new(key))),
            ..super::Helped::default()
        };
        assert_eq!(with.keepalive_own(t), 0, "not looked yet");
        with.vouch().looked(true, true, t);
        assert_eq!(
            with.keepalive_own(t),
            0,
            "nor for the time before it looked"
        );
        assert_eq!(with.keepalive_own(t), proto::KEEPALIVE_OWN);
        with.vouch().looked(false, true, t);
        assert_eq!(with.keepalive_own(t), 0);
    }

    #[test]
    fn a_beat_says_what_the_helper_vouches_for_while_it_hangs_too() {
        let (beat, own) = (proto::KEEPALIVE_BEAT, proto::KEEPALIVE_OWN);
        assert_eq!(beat & own, 0);
        assert_eq!(beat_y(true, own), beat | own);
        assert_eq!(beat_y(true, 0), beat, "as one of before 0.5");
        assert_eq!(beat_y(false, own), own, "it hangs, and says so alone");
        assert_eq!(beat_y(false, 0), 0, "nothing goes");
    }

    // macOS has no 127.0.0.2 without setting it up.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_server_named_is_looked_up_at_each_try_and_followed_to_another_address() {
        use crate::dial::tests::name;
        // Input and motion at one port of each of three addresses.
        let (listener, udp) = loopback_ports();
        let port = listener.local_addr().unwrap().port();
        let moved = TcpListener::bind(("127.0.0.2", port)).unwrap();
        let moved_udp = UdpSocket::bind(("127.0.0.2", port)).unwrap();
        let other = TcpListener::bind(("127.0.0.3", port)).unwrap();
        name("desk.test", None);
        let status = Arc::new(Status::new());
        let cfg = ClientConfig {
            server: Server::Named {
                host: "desk.test".into(),
                port,
            },
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let shown = format!("desk.test:{port}");
        let client = serving(cfg, status.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while status.snapshot().error.is_empty() {
            assert!(Instant::now() < deadline, "no reason shown");
            thread::sleep(Duration::from_millis(5));
        }
        let snap = status.snapshot();
        assert!(
            snap.error.contains("looking up desk.test: not known"),
            "{}",
            snap.error
        );

        let motion_at = |udp: &UdpSocket| {
            udp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            udp.recv_from(&mut [0; 64]).unwrap();
        };
        name("desk.test", Some(&["127.0.0.1"]));
        let conn = accept(&listener);
        motion_at(&udp);
        // It shows a moment after the first datagram went.
        while status.snapshot().peer.is_empty() {
            assert!(Instant::now() < deadline, "no server shown");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(status.snapshot().peer, shown);

        // Another computer has the name's address: refused as at any address.
        let fake = impostor(other);
        name("desk.test", Some(&["127.0.0.3"]));
        drop((listener, conn));
        wait_changed(&status);
        fake.join().unwrap();

        name("desk.test", Some(&["127.0.0.2"]));
        let conn = accept(&moved);
        motion_at(&moved_udp);
        status.request_quit();
        let server_side = thread::spawn(move || {
            let mut conn = conn;
            while conn.recv().is_ok() {}
        });
        assert!(client.join().unwrap().is_ok());
        let _ = server_side.join();
    }

    #[test]
    fn a_remote_session_lets_go_of_the_server_at_once_until_it_ends() {
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let remote = Arc::new(AtomicBool::new(true));
        let status = Arc::new(Status::new());
        let grace = Duration::from_secs(3);
        let client = {
            let (ev_tx, remote, status) = (ev_tx.clone(), remote.clone(), status.clone());
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: None,
                };
                let is_remote = || remote.load(Ordering::Acquire);
                let mode = Mode {
                    turn: &Always,
                    grace,
                    drags: false,
                    helper: false,
                    proof: None,
                    remote: &is_remote,
                };
                serve_with(&cfg, screen(), &inj, &status, &ev_tx, &ev_rx, &mode)
            })
        };
        // Remote from the start: it does not connect.
        assert!(accept_within(&listener, Duration::from_millis(700)).is_none());
        assert!(status.remote_session());
        // The remote session ends: it connects at once.
        remote.store(false, Ordering::Release);
        let asked = Instant::now();
        let reached = reached_within(&listener, RECONNECT_DELAY).expect("not connected");
        assert!(asked.elapsed() < RECONNECT_DELAY, "{:?}", asked.elapsed());
        let mut conn = welcomed(reached);
        assert!(!status.remote_session());

        // Remote again: the connection goes within a few looks, not after
        // the grace of a turn. Other programs may hold one of them up.
        let soon = TURN_POLL * 3 + SCHED_SLACK;
        let mut took = Vec::new();
        loop {
            remote.store(true, Ordering::Release);
            let became = Instant::now();
            while conn.recv().is_ok() {
                assert!(became.elapsed() < Duration::from_secs(5), "still open");
            }
            took.push(became.elapsed());
            assert!(status.remote_session());
            if took.last().is_some_and(|t| *t < soon) {
                break;
            }
            assert!(took.len() < 5, "closed {took:?} after it became remote");
            drop(conn);
            remote.store(false, Ordering::Release);
            conn = accept_within(&listener, RECONNECT_DELAY * 2).expect("not connected again");
        }
        assert!(soon < grace);
        // And stays off while remote.
        assert!(accept_within(&listener, Duration::from_millis(700)).is_none());

        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn a_server_that_sends_nothing_is_left_and_connected_again() {
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };
        // A stopped server: the connection stays open and nothing comes.
        let _first = accept(&listener);
        let silent = Instant::now();
        listener.set_nonblocking(true).unwrap();
        let deadline = silent + Duration::from_secs(12);
        let again = loop {
            match listener.accept() {
                Ok(_) => break true,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break false,
            }
        };
        let took = silent.elapsed();
        eprintln!("connected again: {again} after {took:?}");
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
        assert!(again, "still on the silent server after {took:?}");
        assert!(took < SERVER_SILENCE + RECONNECT_DELAY + Duration::from_secs(2));
    }

    /// The client's next connection to `listener` within `within`, answered,
    /// with the Hello it sent. Meanwhile `conn` is pinged, so the client does
    /// not leave it for the server's silence.
    fn next_connection(
        listener: &TcpListener,
        conn: &mut Conn,
        within: Duration,
    ) -> Option<(Conn, Msg)> {
        listener.set_nonblocking(true).unwrap();
        conn.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let deadline = Instant::now() + within;
        let mut t_us = 0;
        let got = loop {
            match listener.accept() {
                Ok((s, _)) => break Some(s),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("accept: {e}"),
            }
            if Instant::now() >= deadline {
                break None;
            }
            t_us += 1;
            if conn.send(&Msg::Ping { t_us }).is_ok() {
                while let Ok(m) = conn.recv() {
                    if m == (Msg::Pong { t_us }) {
                        break;
                    }
                }
            }
            thread::sleep(Duration::from_millis(100));
        };
        listener.set_nonblocking(false).unwrap();
        let s = got?;
        s.set_nonblocking(false).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut next = Conn::server(s, "pw", server_id()).unwrap();
        let hello = next.recv().unwrap();
        next.send(&Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id: 2,
            app: proto::APP_VERSION.into(),
        })
        .unwrap();
        Some((next, hello))
    }

    /// Answers a file channel `s` of the client, with its raw stream.
    fn answer_files(s: TcpStream) -> (Conn, TcpStream) {
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let raw = s.try_clone().unwrap();
        let mut conn = Conn::server_for(s, "pw", server_id(), proto::Channel::Files).unwrap();
        assert!(matches!(conn.recv().unwrap(), Msg::Welcome { .. }));
        (conn, raw)
    }

    /// Whether the client leaves the channel of `raw` open for `wait`.
    fn stays_open(raw: &TcpStream, wait: Duration) -> bool {
        use std::io::Read;
        raw.set_read_timeout(Some(wait)).unwrap();
        match (&*raw).read(&mut [0u8; 1]) {
            Ok(n) => n > 0,
            Err(e) => matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
        }
    }

    /// A client that shares files, received under a folder of `name`, on a
    /// thread of its own until the test ends.
    struct Sharing {
        listener: TcpListener,
        _udp: UdpSocket,
        clipboard: crate::cliplink::tests::FakeClipboard,
        link: Arc<ClipLink>,
        cmds: Receiver<Cmd>,
        events: Sender<Event>,
        client: Option<JoinHandle<Result<(), ClientError>>>,
        root: std::path::PathBuf,
    }

    impl Sharing {
        fn start(name: &str) -> Sharing {
            use crate::cliplink::tests::{Boxed, FakeClipboard};
            let (listener, udp) = loopback_ports();
            let root = std::env::temp_dir().join(format!("floe-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&root).unwrap();
            let clipboard = FakeClipboard::default();
            let link = Arc::new(ClipLink::start(Box::new(Boxed(clipboard.clone()))).unwrap());
            link.enable_files(root.join("in"));
            let (cmd_tx, cmds) = mpsc::channel();
            let (events, ev_rx) = mpsc::channel();
            let cfg = ClientConfig {
                server: listener.local_addr().unwrap().into(),
                secret: "pw".into(),
                trust: pinned(),
                name: "test-desk".into(),
            };
            let client = {
                let (events, clip) = (events.clone(), Some(link.clone()));
                thread::spawn(move || {
                    let inj = InjectorHandle {
                        cmds: cmd_tx.into(),
                        direct: None,
                        clip,
                    };
                    serve(&cfg, screen(), &inj, &Status::new(), &events, &ev_rx)
                })
            };
            Sharing {
                listener,
                _udp: udp,
                clipboard,
                link,
                cmds,
                events,
                client: Some(client),
                root,
            }
        }

        #[cfg(unix)]
        fn wait_attached(&self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !self.link.files().unwrap().attached() {
                assert!(Instant::now() < deadline, "no file channel");
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for Sharing {
        fn drop(&mut self) {
            let _ = self.events.send(Event::Stop);
            let ended = self.client.take().unwrap().join();
            let _ = std::fs::remove_dir_all(&self.root);
            if !thread::panicking() {
                assert!(ended.unwrap().is_ok());
            }
        }
    }

    #[test]
    fn input_goes_in_and_copies_wait_while_the_file_channel_opens() {
        let c = Sharing::start("opening");
        let copied = c.root.join("copied.txt");
        std::fs::write(&copied, b"copied").unwrap();
        let mut control = accept(&c.listener);
        // Accepted, not answered.
        let files = c.listener.accept().unwrap().0;
        let sent = Instant::now();
        control.send(&Msg::Enter { x: 1, y: 1 }).unwrap();
        control.send(&Msg::Ping { t_us: 9 }).unwrap();
        let first = c.cmds.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first, Cmd::Enter { x: 1, y: 1 });
        while control.recv().unwrap() != (Msg::Pong { t_us: 9 }) {}
        assert!(sent.elapsed() < Duration::from_secs(5));

        let list = clip::files::uri_list(&[copied]);
        c.clipboard
            .change(vec![(clip::files::MIME_FILES.into(), list)]);
        assert!(!c.link.files().unwrap().attached());
        let (mut files, _raw) = answer_files(files);
        loop {
            match files.recv().unwrap() {
                Msg::FileOffer { files, .. } => {
                    assert_eq!(files, [("copied.txt".to_owned(), 6)]);
                    break;
                }
                Msg::FileOfferMore { .. } | Msg::ClipAck { .. } => {}
                m => panic!("{m:?}"),
            }
        }
    }

    #[test]
    fn a_drag_sent_while_the_file_channel_opens_is_called_off_when_it_does_not_come() {
        let c = Sharing::start("not-opening");
        let mut control = accept(&c.listener);
        let files = c.listener.accept().unwrap().0;
        let file = c.root.join("a.txt");
        std::fs::write(&file, b"a").unwrap();
        // Expected before the control channel is read.
        control.send(&Msg::Enter { x: 1, y: 1 }).unwrap();
        c.cmds.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(c.link.files().unwrap().send_as(5, vec![file]));
        drop(files);
        loop {
            match control.recv().unwrap() {
                Msg::DragCancel { transfer_id } => break assert_eq!(transfer_id, 5),
                m => eprintln!("{m:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_became_a_pipe_does_not_keep_the_client_from_connecting_again() {
        let c = Sharing::start("pipe");
        let (big, small) = (c.root.join("a.bin"), c.root.join("b.txt"));
        std::fs::write(&big, vec![7u8; 32 << 20]).unwrap();
        std::fs::write(&small, b"small").unwrap();
        let first = accept(&c.listener);
        let (mut files, _raw) = answer_files(c.listener.accept().unwrap().0);
        c.wait_attached();
        let copy = vec![big, small.clone()];
        c.link.files().unwrap().send(copy).unwrap();
        // The offer is out: the second file becomes one that does not open.
        while !matches!(files.recv().unwrap(), Msg::FileOffer { .. }) {}
        std::fs::remove_file(&small).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&small).status();
        assert!(made.unwrap().success());
        files
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        while files.recv().is_ok() {}
        drop((files, first));
        let again = accept_within(&c.listener, Duration::from_secs(15));
        assert!(again.is_some(), "still in the file");
    }

    #[test]
    fn a_drag_slow_to_begin_holds_no_other_input_up_and_its_buttons_keep_their_place() {
        // Of this test alone: a copy is called off by number, whichever
        // connection of the process brings it.
        const DRAG: u64 = 0x510e_0001;
        /// Waits in `begin` for a go.
        struct Slow(Receiver<()>);
        impl dnd::sink::DragSink for Slow {
            fn begin(&mut self, _: Vec<std::path::PathBuf>) -> Result<(), String> {
                self.0
                    .recv_timeout(Duration::from_secs(60))
                    .map_err(|e| e.to_string())
            }
            fn begin_streamed(
                &mut self,
                paths: Vec<std::path::PathBuf>,
                _: Arc<dnd::stream::Feed>,
            ) -> Result<(), String> {
                self.begin(paths)
            }
            fn streams(&self) -> bool {
                true
            }
            fn cancel(&mut self) {}
            fn press_after_begin(&self) -> bool {
                true
            }
        }
        use crate::cliplink::tests::{Boxed, FakeClipboard};
        let (listener, _udp) = loopback_ports();
        let cfg = ClientConfig {
            server: listener.local_addr().unwrap().into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let link = Arc::new(ClipLink::start(Box::new(Boxed(FakeClipboard::default()))).unwrap());
        let root = std::env::temp_dir().join(format!("floe-slow-begin-{}", std::process::id()));
        link.enable_files(root);
        let (cmd_tx, cmds) = mpsc::channel();
        let (ev_tx, _ev_rx) = mpsc::channel();
        let inj = InjectorHandle {
            cmds: cmd_tx.into(),
            direct: None,
            clip: Some(link),
        };
        let mode = Mode {
            turn: &Always,
            grace: TURN_GRACE,
            drags: false,
            helper: false,
            proof: None,
            remote: &|| false,
        };
        let (go, go_rx) = mpsc::channel();
        let sink = Beginner::start(Arc::new(Mutex::new(Box::new(Slow(go_rx))))).unwrap();
        let server = thread::spawn(move || {
            let control = accept(&listener);
            (control, answer_files(listener.accept().unwrap().0))
        });
        let conn =
            Connection::open(&cfg, reach(&cfg), &screen(), &inj, &sink, &ev_tx, 1, &mode).unwrap();
        let (mut control, (mut files, _raw)) = server.join().unwrap();
        files
            .send(&Msg::FileOffer {
                transfer_id: DRAG,
                drag: true,
                seq: 0,
                files: vec![("a.txt".into(), 6)],
            })
            .unwrap();
        let at = |x, y| proto::Spot { x, y, frac: (0, 0) };
        let button = |down, x, count| Msg::ButtonAt {
            button: BUTTON_LEFT,
            down,
            count,
            at: at(x, 0),
            before: 0,
            trail: Vec::new(),
        };
        let key = |down| Msg::Key { code: 30, down };
        let names = vec!["a.txt".into()];
        for m in [
            Msg::Enter { x: 5, y: 5 },
            Msg::DragFiles {
                transfer_id: DRAG,
                names,
            },
            button(true, 10, 1),
            key(true),
            button(false, 20, 2),
            key(false),
            button(true, 500, 3),
            button(false, 510, 4),
            Msg::Ping { t_us: 99 },
        ] {
            control.send(&m).unwrap();
        }
        while control.recv().unwrap() != (Msg::Pong { t_us: 99 }) {}
        let motion = |x| Cmd::Motion(Pos::new(x, 0));
        let press = |down| Cmd::Button {
            button: BUTTON_LEFT,
            down,
        };
        let typed = |down| Cmd::Key { code: 30, down };
        assert_eq!(
            cmds.try_iter().collect::<Vec<_>>(),
            [
                Cmd::Enter { x: 5, y: 5 },
                motion(10),
                typed(true),
                motion(20),
                typed(false),
                motion(500),
                motion(510),
            ]
        );
        // The drag begins, and its buttons go in in order, each where it was
        // made: it drops where it was let go of.
        go.send(()).unwrap();
        for want in [
            press(true),
            motion(20),
            press(false),
            motion(500),
            press(true),
            motion(510),
            press(false),
            motion(510),
        ] {
            assert_eq!(cmds.recv_timeout(Duration::from_secs(10)).unwrap(), want);
        }
        conn.close();
        assert!(cmds.try_iter().next().is_none());
    }

    #[test]
    fn a_file_channel_opened_again_too_late_leaves_the_next_connections_alone() {
        use crate::cliplink::tests::{Boxed, FakeClipboard};
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let root = std::env::temp_dir().join(format!("floe-again-test-{}", std::process::id()));
        let link = Arc::new(ClipLink::start(Box::new(Boxed(FakeClipboard::default()))).unwrap());
        link.enable_files(root.clone());
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: Some(link),
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };

        let first = accept(&listener);
        let (files, raw) = answer_files(listener.accept().unwrap().0);
        raw.shutdown(Shutdown::Both).unwrap();
        drop((files, raw));
        // Opened again, but not answered before the next connection is there.
        let late = listener.accept().unwrap().0;
        drop(first);
        let _second = accept(&listener);
        let (_files, raw) = answer_files(listener.accept().unwrap().0);
        let (_late, late_raw) = answer_files(late);
        assert!(
            stays_open(&raw, Duration::from_secs(1)),
            "the late channel took the place of the connection's own"
        );
        assert!(!stays_open(&late_raw, Duration::from_secs(1)));

        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
        let _ = std::fs::remove_dir(&root);
    }

    #[test]
    fn a_new_screen_is_due_only_once_it_held() {
        let sized = |w, h| Screen::new(vec![Rect { x: 0, y: 0, w, h }]).unwrap();
        let (big, other) = (sized(3840, 2160), sized(1920, 1080));
        let secs = Duration::from_secs;
        let t = Instant::now();
        let mut s = Settle::new(screen());
        assert!(!s.due(t + SCREEN_SETTLE * 2, || false));
        s.changed(&big, t);
        assert!(!s.due(t, || false));
        assert!(!s.due(t + SCREEN_SETTLE - Duration::from_millis(1), || false));
        assert!(s.due(t + SCREEN_SETTLE, || false));
        // Back to the one the server has: nothing to send.
        s.changed(&screen(), t + secs(1));
        assert!(!s.due(t + SCREEN_SETTLE * 3, || false));
        // Each change starts the wait again.
        s.changed(&big, t + secs(2));
        s.changed(&other, t + secs(4));
        assert!(!s.due(t + secs(2) + SCREEN_SETTLE, || false));
        assert!(s.due(t + secs(4) + SCREEN_SETTLE, || false));
        // Not with a button held or a drag on its way, but not without end.
        assert!(!s.due(t + secs(4) + SCREEN_SETTLE, || true));
        assert!(!s.due(t + secs(3) + SCREEN_WAITS, || true));
        assert!(s.due(t + secs(4) + SCREEN_WAITS, || true));
    }

    #[test]
    fn a_screen_that_changes_for_a_moment_keeps_the_connection() {
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };
        let big = || {
            Screen::new(vec![Rect {
                x: 0,
                y: 0,
                w: 3840,
                h: 2160,
            }])
            .unwrap()
        };
        let mut conn = accept(&listener);
        // A monitor waking from sleep comes back at its own size for a moment.
        ev_tx.send(Event::Screen(big())).unwrap();
        thread::sleep(Duration::from_secs(1));
        ev_tx.send(Event::Screen(screen())).unwrap();
        let again = next_connection(&listener, &mut conn, SCREEN_SETTLE + Duration::from_secs(1));
        assert!(again.is_none(), "connected again for a passing change");

        // A change that holds reaches the server, as soon as it held.
        let changed = Instant::now();
        ev_tx.send(Event::Screen(big())).unwrap();
        let within = SCREEN_SETTLE + RECONNECT_DELAY + Duration::from_secs(2);
        let (_next, hello) =
            next_connection(&listener, &mut conn, within).expect("not connected again");
        let took = changed.elapsed();
        assert!(
            matches!(
                hello,
                Msg::Hello {
                    screen_w: 3840,
                    screen_h: 2160,
                    ..
                }
            ),
            "{hello:?}"
        );
        assert!(took >= SCREEN_SETTLE, "{took:?}");
        // Without the pause that follows a lost connection. `next_connection`
        // may take 0.6 s of this to look.
        assert!(took < SCREEN_SETTLE + RECONNECT_DELAY, "{took:?}");

        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn a_new_screen_waits_for_the_button_that_is_held() {
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };
        let big = || {
            Screen::new(vec![Rect {
                x: 0,
                y: 0,
                w: 3840,
                h: 2160,
            }])
            .unwrap()
        };
        let mut conn = accept(&listener);
        conn.send(&Msg::Enter { x: 5, y: 5 }).unwrap();
        let button = |down| Msg::Button { button: 1, down };
        conn.send(&button(true)).unwrap();
        ev_tx.send(Event::Screen(big())).unwrap();
        let within = SCREEN_SETTLE + Duration::from_secs(2);
        let again = next_connection(&listener, &mut conn, within);
        assert!(again.is_none(), "connected again with a button held");

        conn.send(&button(false)).unwrap();
        let (_next, hello) = next_connection(&listener, &mut conn, Duration::from_secs(3))
            .expect("not connected again");
        assert!(
            matches!(hello, Msg::Hello { screen_w: 3840, .. }),
            "{hello:?}"
        );

        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    /// The input helper holds the button, of which the server tells the user's
    /// Floe nothing: that one waits as well, and both connect again once the
    /// button is up.
    #[test]
    fn a_new_screen_waits_for_the_button_that_the_input_helper_holds() {
        struct Holds(Arc<AtomicBool>);
        impl Turn for Holds {
            fn mine(&self) -> bool {
                true
            }

            fn stays(&self) -> bool {
                true
            }

            fn button_held(&self) -> bool {
                self.0.load(Ordering::Acquire)
            }
        }
        let big = Screen::new(vec![Rect {
            x: 0,
            y: 0,
            w: 3840,
            h: 2160,
        }])
        .unwrap();
        let held = Arc::new(AtomicBool::new(true));
        let side = |helper: bool| {
            let (listener, _udp) = loopback_ports();
            let addr = listener.local_addr().unwrap();
            let (cmds, rx) = crate::inject::cmd_channel();
            let (ev_tx, ev_rx) = mpsc::channel();
            let cfg = ClientConfig {
                server: addr.into(),
                secret: "pw".into(),
                trust: pinned(),
                name: "test-desk".into(),
            };
            let (events, turn) = (ev_tx.clone(), Holds(held.clone()));
            let client = thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds,
                    direct: None,
                    clip: None,
                };
                let mode = Mode {
                    turn: &turn,
                    grace: TURN_GRACE,
                    drags: !helper,
                    helper,
                    proof: None,
                    remote: &|| false,
                };
                serve_with(&cfg, screen(), &inj, &Status::new(), &events, &ev_rx, &mode)
            });
            (listener, rx, ev_tx, client)
        };
        let (user, helper) = (side(false), side(true));
        let mut u = accept(&user.0);
        let mut h = accept(&helper.0);
        u.send(&Msg::Helper(HelperNote::On)).unwrap();
        u.send(&Msg::Helper(HelperNote::Here)).unwrap();
        h.send(&Msg::Enter { x: 5, y: 5 }).unwrap();
        let button = |down| Msg::Button { button: 1, down };
        h.send(&button(true)).unwrap();
        for s in [&user, &helper] {
            s.2.send(Event::Screen(big.clone())).unwrap();
        }
        let within = SCREEN_SETTLE + Duration::from_secs(2);
        thread::scope(|s| {
            for (side, conn) in [(&user.0, &mut u), (&helper.0, &mut h)] {
                s.spawn(move || {
                    let again = next_connection(side, conn, within);
                    assert!(again.is_none(), "connected again with a button held");
                });
            }
        });

        h.send(&button(false)).unwrap();
        held.store(false, Ordering::Release);
        let within = Duration::from_secs(3);
        thread::scope(|s| {
            for (side, conn) in [(&user.0, &mut u), (&helper.0, &mut h)] {
                s.spawn(move || {
                    let (_next, hello) =
                        next_connection(side, conn, within).expect("not connected again");
                    assert!(
                        matches!(hello, Msg::Hello { screen_w: 3840, .. }),
                        "{hello:?}"
                    );
                });
            }
        });
        for s in [user, helper] {
            s.2.send(Event::Stop).unwrap();
            assert!(s.3.join().unwrap().is_ok());
        }
    }

    #[test]
    fn a_server_of_another_version_shows_in_the_status_until_it_answers_in_this_one() {
        use std::io::{Read, Write};
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let status = Arc::new(Status::new());
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let (ev_tx, status) = (ev_tx.clone(), status.clone());
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &status, &ev_tx, &ev_rx)
            })
        };
        let wait_for = |what: &str, done: &dyn Fn(&proto::status::Snapshot) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let snap = status.snapshot();
                if done(&snap) {
                    return snap;
                }
                assert!(Instant::now() < deadline, "{what}: {snap:?}");
                thread::sleep(Duration::from_millis(20));
            }
        };
        // A newer server: it answers the hello with its own and hangs up.
        {
            let (mut s, _) = listener.accept().unwrap();
            let mut hello = [0u8; 38];
            s.read_exact(&mut hello).unwrap();
            let mut reply = b"FLOE".to_vec();
            reply.extend_from_slice(&(PROTOCOL_VERSION + 1).to_be_bytes());
            reply.extend_from_slice(&[0; 32]);
            s.write_all(&reply).unwrap();
        }
        let snap = wait_for("the mismatch", &|s| s.mismatch.is_some());
        let m = snap.mismatch.unwrap();
        assert_eq!(m.peer, addr.to_string());
        assert_eq!(m.theirs, PROTOCOL_VERSION + 1);
        assert!(m.newer());
        assert_eq!(snap.state, proto::status::LinkState::Error);

        // Updated: the next try gets through.
        let _conn = accept(&listener);
        let snap = wait_for("connected", &|s| !s.peer_apps.is_empty());
        assert_eq!(
            snap.peer_apps,
            [(addr.to_string(), proto::APP_VERSION.to_string())]
        );
        assert_eq!(snap.mismatch, None);
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    /// Forwards one connection to `to`, at most `rate` bytes per second each
    /// way, as a slow link does.
    fn slow_link(to: SocketAddr, rate: usize) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        thread::spawn(move || {
            let (a, _) = l.accept().unwrap();
            let b = TcpStream::connect(to).unwrap();
            let pump = |mut from: TcpStream, mut into: TcpStream| {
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
                        thread::sleep(Duration::from_millis(50));
                    }
                    let _ = into.shutdown(Shutdown::Both);
                    let _ = from.shutdown(Shutdown::Both);
                })
            };
            pump(a.try_clone().unwrap(), b.try_clone().unwrap());
            pump(b, a);
        });
        at
    }

    #[test]
    fn a_large_clipboard_copy_holds_up_no_pong() {
        use crate::cliplink::tests::{Boxed, FakeClipboard};
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let fake = FakeClipboard::default();
        let link = Arc::new(ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap());
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        // 15 MiB take about 4 s on this link.
        let cfg = ClientConfig {
            server: slow_link(addr, 4 << 20).into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: Some(link),
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };
        let mut server = accept(&listener);
        for _ in 0..500 {
            if fake.watcher.lock().unwrap().is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let big = vec![(clip::MIME_TEXT.to_owned(), vec![b'c'; 15 << 20])];
        let copying = {
            let (fake, big) = (fake.clone(), big.clone());
            thread::spawn(move || fake.change(big))
        };
        thread::sleep(Duration::from_millis(500));
        server.send(&Msg::Ping { t_us: 3 }).unwrap();
        let asked = Instant::now();
        let (mut pong_took, mut formats) = (None, None);
        let mut joiner = ClipJoiner::new();
        while pong_took.is_none() || formats.is_none() {
            let m = match server.recv().unwrap() {
                Msg::ClipPart {
                    seq,
                    offset,
                    total,
                    data,
                } => {
                    let len = data.len() as u32;
                    server.send(&Msg::ClipAck { len }).unwrap();
                    joiner.part(seq, offset, total, &data).unwrap()
                }
                m => Some(m),
            };
            match m {
                Some(Msg::Pong { t_us: 3 }) => pong_took = Some(asked.elapsed()),
                Some(Msg::ClipOffer { formats: f, .. }) => formats = Some(f),
                _ => {}
            }
        }
        let pong_took = pong_took.unwrap();
        eprintln!("Pong after {pong_took:?}");
        copying.join().unwrap();
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
        assert!(
            pong_took < Duration::from_millis(500),
            "Pong held up {pong_took:?}"
        );
        assert_eq!(formats.unwrap(), big);
    }

    #[test]
    fn a_server_that_says_nothing_fails_the_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Accepts and keeps the connection open without a word.
        let silent = thread::spawn(move || listener.accept().unwrap());
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, _ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let inj = InjectorHandle {
            cmds: cmd_tx.into(),
            direct: None,
            clip: None,
        };
        let (done_tx, done) = mpsc::channel();
        thread::spawn(move || {
            let started = Instant::now();
            let mode = Mode {
                turn: &Always,
                grace: TURN_GRACE,
                drags: true,
                helper: false,
                proof: None,
                remote: &|| false,
            };
            let failed = Connection::open(
                &cfg,
                reach(&cfg),
                &screen(),
                &inj,
                &no_sink(),
                &ev_tx,
                1,
                &mode,
            )
            .is_err();
            let _ = done_tx.send((failed, started.elapsed()));
        });
        let r = done.recv_timeout(HANDSHAKE_TIMEOUT * 2);
        let _server_side = silent.join();
        let (failed, took) = r.expect("the handshake is still waiting");
        assert!(failed);
        // A read timeout may end a little early on Windows.
        assert!(
            took >= HANDSHAKE_TIMEOUT - Duration::from_millis(100),
            "{took:?}"
        );
    }

    #[test]
    fn closing_a_connection_lets_go_of_a_silent_server_at_once() {
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, _ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let inj = InjectorHandle {
            cmds: cmd_tx.into(),
            direct: None,
            clip: None,
        };
        let mode = Mode {
            turn: &Always,
            grace: TURN_GRACE,
            drags: false,
            helper: false,
            proof: None,
            remote: &|| false,
        };
        let server = thread::spawn(move || accept(&listener));
        let conn = Connection::open(
            &cfg,
            reach(&cfg),
            &screen(),
            &inj,
            &no_sink(),
            &ev_tx,
            1,
            &mode,
        )
        .unwrap();
        // The server stays open and says nothing: the client's read waits
        // in the socket, and only the client ends it.
        let mut server = server.join().unwrap();
        thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        conn.close();
        let took = started.elapsed();
        assert!(took < Duration::from_secs(2), "close took {took:?}");
        // The server hears the end at once too.
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let heard = Instant::now();
        loop {
            match server.recv() {
                Ok(_) => {}
                Err(ProtoError::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    panic!("the server still hears the client");
                }
                Err(_) => break,
            }
        }
        assert!(heard.elapsed() < Duration::from_secs(2));
    }

    /// Datagrams that are not the server's keep coming to where the motion is
    /// taken: the keepalives still go out, and the connection closes at once.
    #[test]
    fn datagrams_of_others_hold_up_neither_the_keepalives_nor_the_end() {
        let (listener, udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, _ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let inj = InjectorHandle {
            cmds: cmd_tx.into(),
            direct: None,
            clip: None,
        };
        let mode = Mode {
            turn: &Always,
            grace: TURN_GRACE,
            drags: false,
            helper: false,
            proof: None,
            remote: &|| false,
        };
        let server = thread::spawn(move || accept(&listener));
        let conn = Connection::open(
            &cfg,
            reach(&cfg),
            &screen(),
            &inj,
            &no_sink(),
            &ev_tx,
            1,
            &mode,
        )
        .unwrap();
        let _server = server.join().unwrap();
        udp.set_read_timeout(Some(KEEPALIVE_EVERY * 2)).unwrap();
        let mut buf = [0; 2048];
        let (_, motion) = udp.recv_from(&mut buf).expect("the first keepalive");
        let over = Arc::new(AtomicBool::new(false));
        let other = thread::spawn({
            let over = over.clone();
            move || {
                let other = UdpSocket::bind("127.0.0.1:0").unwrap();
                while !over.load(Ordering::Relaxed) {
                    let _ = other.send_to(&[7; 40], motion);
                    thread::sleep(MOTION_POLL / 10);
                }
            }
        });
        // The ones that go out soon after one another, and the next one: all
        // of them before this side ends the connection, the server being silent.
        for _ in 0..=KEEPALIVE_FIRST.len() {
            let waited = Instant::now();
            while udp
                .recv_from(&mut buf)
                .unwrap_or_else(|e| panic!("no keepalive for {:?}: {e}", waited.elapsed()))
                .1
                != motion
            {}
        }
        let started = Instant::now();
        let closer = thread::spawn(move || conn.close());
        while !closer.is_finished() && started.elapsed() < KEEPALIVE_EVERY * 2 {
            thread::sleep(Duration::from_millis(5));
        }
        let took = started.elapsed();
        over.store(true, Ordering::Relaxed);
        other.join().unwrap();
        closer.join().unwrap();
        assert!(took < KEEPALIVE_EVERY, "close took {took:?}");
    }

    /// Runs `serve` with `cfg` on a thread of its own until a quit.
    fn serving(cfg: ClientConfig, status: Arc<Status>) -> JoinHandle<Result<(), ClientError>> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        thread::spawn(move || {
            let _commands = cmd_rx;
            let inj = InjectorHandle {
                cmds: cmd_tx.into(),
                direct: None,
                clip: None,
            };
            serve(&cfg, screen(), &inj, &status, &ev_tx, &ev_rx)
        })
    }

    /// The status once it says the server's identity changed.
    fn wait_changed(status: &Status) -> proto::status::Snapshot {
        let deadline = Instant::now() + RECONNECT_DELAY * 3;
        loop {
            let snap = status.snapshot();
            if snap.failure == Failure::ServerChanged {
                return snap;
            }
            assert!(Instant::now() < deadline, "not refused: {snap:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Lets another computer that holds the secret, with a key of its own,
    /// answer the client's next connection.
    fn impostor(listener: TcpListener) -> JoinHandle<()> {
        thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let other = proto::Identity::generate().unwrap();
            // Its side of the handshake goes through; the client goes away.
            assert!(Conn::server(s, "pw", &other).is_ok());
        })
    }

    #[test]
    fn a_server_that_proves_another_key_is_refused_and_shown() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fake = impostor(listener);
        let status = Arc::new(Status::new());
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = serving(cfg, status.clone());
        let snap = wait_changed(&status);
        assert_eq!(snap.state, proto::status::LinkState::Error);
        assert!(snap.error.contains("identity changed"), "{}", snap.error);
        fake.join().unwrap();
        status.request_quit();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn a_secret_alone_takes_the_first_server_and_then_only_it() {
        let dir = std::env::temp_dir().join(format!("floe-first-use-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let trust = proto::Trust::FirstUse(dir.join("known_servers"));
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let status = Arc::new(Status::new());
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: trust.clone(),
            name: "test-desk".into(),
        };
        let client = serving(cfg, status.clone());
        let conn = accept(&listener);
        // The key is noted on disk while the connection goes on.
        let deadline = Instant::now() + Duration::from_secs(60);
        while trust.expected("pw").unwrap().is_none() {
            assert!(Instant::now() < deadline, "the key was never noted");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            trust.expected("pw").unwrap(),
            Some(server_id().fingerprint())
        );
        // The server goes; another that holds the secret answers next.
        drop(conn);
        let fake = impostor(listener);
        let snap = wait_changed(&status);
        assert!(snap.error.contains("identity changed"), "{}", snap.error);
        fake.join().unwrap();
        // Still the first one noted.
        assert_eq!(
            trust.expected("pw").unwrap(),
            Some(server_id().fingerprint())
        );
        status.request_quit();
        assert!(client.join().unwrap().is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Notes of a key for the trust file named here wait for a go.
    static NOTES_HELD: Mutex<Vec<(std::path::PathBuf, mpsc::Receiver<()>)>> =
        Mutex::new(Vec::new());

    /// Holds the note of a key for `trust` if a test asked to.
    pub(super) fn held_note(trust: &proto::Trust) {
        let proto::Trust::FirstUse(path) = trust else {
            return;
        };
        let go = {
            let mut held = NOTES_HELD.lock().unwrap();
            let i = held.iter().position(|(p, _)| p == path);
            i.map(|i| held.remove(i).1)
        };
        if let Some(go) = go {
            let _ = go.recv();
        }
    }

    #[test]
    fn a_slow_note_of_the_first_key_holds_up_no_hello_and_the_next_connection_waits_for_it() {
        let dir = std::env::temp_dir().join(format!("floe-slow-note-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let trust = proto::Trust::FirstUse(dir.join("known_servers"));
        let (go, held) = mpsc::channel();
        NOTES_HELD
            .lock()
            .unwrap()
            .push((dir.join("known_servers"), held));
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let status = Arc::new(Status::new());
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: trust.clone(),
            name: "test-desk".into(),
        };
        let client = serving(cfg, status.clone());
        // The note of the key does not go on: the Hello comes all the same.
        let conn = accept(&listener);
        assert_eq!(trust.expected("pw").unwrap(), None);
        // The server goes; the client connects to another that holds the
        // secret while the note is still held.
        drop(conn);
        let (asked_tx, asked) = mpsc::channel();
        let fake = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            asked_tx.send(()).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
            let other = proto::Identity::generate().unwrap();
            let _ = Conn::server(s, "pw", &other);
        });
        asked
            .recv_timeout(Duration::from_secs(10))
            .expect("not connected again");
        // Noted only now: that connection waited for it, and refuses the other.
        go.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while trust.expected("pw").unwrap().is_none() {
            assert!(Instant::now() < deadline, "the key was never noted");
            thread::sleep(Duration::from_millis(10));
        }
        let snap = wait_changed(&status);
        assert!(snap.error.contains("identity changed"), "{}", snap.error);
        fake.join().unwrap();
        assert_eq!(
            trust.expected("pw").unwrap(),
            Some(server_id().fingerprint())
        );
        status.request_quit();
        assert!(client.join().unwrap().is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A PNG of `w` by `h` whose first `noisy` rows do not compress.
    fn picture(w: usize, h: usize, noisy: usize) -> Vec<u8> {
        let mut dib = Vec::with_capacity(40 + w * h * 4);
        dib.extend(40u32.to_le_bytes());
        dib.extend((w as i32).to_le_bytes());
        dib.extend((h as i32).to_le_bytes());
        dib.extend(1u16.to_le_bytes());
        dib.extend(32u16.to_le_bytes());
        dib.extend([0; 24]);
        let mut x = 1u32;
        for i in 0..w * h {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let p = if i < w * noisy { x | 0xFF00_0000 } else { !0 };
            dib.extend(p.to_le_bytes());
        }
        clip::bitmap::dib_to_png(&dib).unwrap()
    }

    #[test]
    fn a_key_does_not_wait_for_a_picture_before_it_to_be_taken_in() {
        use crate::cliplink::tests::{Boxed, FakeClipboard, hold_taking_in};
        let formats = vec![(clip::MIME_PNG.to_owned(), picture(640, 480, 3))];
        let hold = hold_taking_in(formats[0].1.len());
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let fake = FakeClipboard::default();
        let link = Arc::new(ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap());
        let (cmd_tx, cmds) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx.into(),
                    direct: None,
                    clip: Some(link),
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };
        let mut server = accept(&listener);
        server.send(&Msg::Enter { x: 1, y: 1 }).unwrap();
        let mut offer = ClipSender::new();
        offer.offer(1, formats.clone()).unwrap();
        while let Some(m) = offer.next() {
            server.send(&m).unwrap();
        }
        let key = Msg::Key {
            code: 30,
            down: true,
        };
        server.send(&key).unwrap();
        // The picture is not taken in until the key is here.
        loop {
            match cmds.recv_timeout(Duration::from_secs(10)) {
                Ok(Cmd::Key { .. }) => break,
                Ok(_) => {}
                Err(e) => panic!("the key waits for the picture: {e}"),
            }
        }
        assert!(fake.sets.lock().unwrap().is_empty());
        drop(hold);
        assert_eq!(fake.wait_sets(1), vec![formats]);
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
    }

    /// Measures how long keys take from the server to the injector while
    /// clipboards of the server's come in; run by hand, in release:
    /// `cargo test --release -p client keys_beside -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn keys_beside_a_clipboard_coming_in_measured() {
        use crate::cliplink::tests::{Boxed, FakeClipboard};
        struct Sink;
        impl dnd::sink::DragSink for Sink {
            fn begin(&mut self, _: Vec<std::path::PathBuf>) -> Result<(), String> {
                Ok(())
            }
            fn cancel(&mut self) {}
        }
        let (listener, _udp) = loopback_ports();
        let addr = listener.local_addr().unwrap();
        let fake = FakeClipboard::default();
        let link = Arc::new(ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap());
        let server = thread::spawn(move || accept(&listener));
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let (cmd_tx, cmds) = mpsc::channel();
        let (ev_tx, _ev_rx) = mpsc::channel();
        let inj = InjectorHandle {
            cmds: cmd_tx.into(),
            direct: None,
            clip: Some(link),
        };
        let mode = Mode {
            turn: &Always,
            grace: TURN_GRACE,
            drags: false,
            helper: false,
            proof: None,
            remote: &|| false,
        };
        let sink = Beginner::start(Arc::new(Mutex::new(Box::new(Sink)))).unwrap();
        let conn =
            Connection::open(&cfg, reach(&cfg), &screen(), &inj, &sink, &ev_tx, 1, &mode).unwrap();
        let (mut from, mut to) = server.join().unwrap().split();
        from.set_read_timeout(None).unwrap();
        let (acks_tx, acks) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(m) = from.recv() {
                if let Msg::ClipAck { len } = m {
                    let _ = acks_tx.send(len);
                }
            }
        });
        let (keys_tx, keys) = mpsc::channel();
        thread::spawn(move || {
            for c in cmds {
                if matches!(c, Cmd::Key { .. }) {
                    let _ = keys_tx.send(Instant::now());
                }
            }
        });
        to.send(&Msg::Enter { x: 1, y: 1 }).unwrap();
        let text = |len| vec![(clip::MIME_TEXT.to_owned(), vec![b'x'; len])];
        let png = |w, h, noisy| vec![(clip::MIME_PNG.to_owned(), picture(w, h, noisy))];
        let mut seq = 0;
        for (what, formats) in [
            ("nothing", Vec::new()),
            ("text of 100 B", text(100)),
            ("text of 60 KiB", text(60 << 10)),
            ("text of 1 MiB", text(1 << 20)),
            ("text of 4 MiB", text(4 << 20)),
            ("text of 15 MiB", text(15 << 20)),
            ("a plain 4K picture", png(3840, 2160, 0)),
            ("a picture of 1 MiB", png(1920, 1080, 180)),
            ("a picture of 4 MiB", png(2560, 1440, 540)),
            ("a picture of 15 MiB", png(3840, 2160, 940)),
        ] {
            let len = clip::offer_len(&formats);
            let mut sends = ClipSender::new();
            let (mut pressed, mut times, mut put) = (Vec::new(), Vec::new(), Vec::new());
            for _ in 0..10 {
                fake.sets.lock().unwrap().clear();
                let offered = Instant::now();
                if !formats.is_empty() {
                    seq += 1;
                    let mut made = ClipSender::new();
                    made.offer(seq, formats.clone()).unwrap();
                    sends.take_over(made);
                }
                // The keys until a little after it is there.
                let mut end = offered + Duration::from_secs(5);
                let mut is_in = formats.is_empty();
                if is_in {
                    end = offered + Duration::from_millis(150);
                }
                let mut due = offered;
                while Instant::now() < end {
                    if Instant::now() >= due {
                        pressed.push(Instant::now());
                        let down = pressed.len() % 2 == 1;
                        to.send(&Msg::Key { code: 30, down }).unwrap();
                        due += Duration::from_millis(1);
                    }
                    if !is_in && !fake.sets.lock().unwrap().is_empty() {
                        is_in = true;
                        put.push(offered.elapsed());
                        end = Instant::now() + Duration::from_millis(20);
                    }
                    acks.try_iter().for_each(|len| sends.acked(len));
                    match sends.next() {
                        Some(m) => to.send(&m).unwrap(),
                        None => thread::sleep(Duration::from_micros(50)),
                    }
                }
            }
            for at in &pressed {
                times.push(keys.recv_timeout(Duration::from_secs(5)).unwrap() - *at);
            }
            times.sort();
            put.sort();
            let n = times.len();
            println!(
                "{what} ({len} B): {n} keys, p50 {:?}, p99 {:?}, p99.9 {:?}, most {:?}; put after {:?}",
                times[n / 2],
                times[n * 99 / 100],
                times[n * 999 / 1000],
                times[n - 1],
                put.get(put.len() / 2)
            );
        }
        conn.end(true, false);
    }

    #[test]
    fn a_quit_ends_the_wait_for_a_screen() {
        let status = Arc::new(Status::new());
        let (events_tx, events) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let waiting = {
            let status = status.clone();
            thread::spawn(move || {
                let _ = done_tx.send(wait_screen(&events, &status).unwrap());
            })
        };
        assert!(done.recv_timeout(Duration::from_millis(300)).is_err());
        status.request_quit();
        assert_eq!(done.recv_timeout(Duration::from_secs(5)).unwrap(), None);
        waiting.join().unwrap();
        drop(events_tx);
    }

    /// Not a test of its own: a client whose server is off, run by the next
    /// one in a process of its own, for its log.
    #[test]
    #[ignore = "run by a_server_that_stays_off_is_logged_once"]
    fn connect_to_a_server_that_is_off() {
        // Held, as in the test of a failed connect.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let held = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _other_end = listener.accept().unwrap();
        drop(listener);
        let addr = held.local_addr().unwrap();
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr.into(),
            secret: "pw".into(),
            trust: pinned(),
            name: "test-desk".into(),
        };
        let stop = ev_tx.clone();
        thread::spawn(move || {
            // Three tries.
            thread::sleep(RECONNECT_DELAY * 2 + RECONNECT_DELAY / 2);
            let _ = stop.send(Event::Stop);
        });
        let inj = InjectorHandle {
            cmds: cmd_tx.into(),
            direct: None,
            clip: None,
        };
        serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx).unwrap();
    }

    #[test]
    fn a_server_that_stays_off_is_logged_once() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--ignored", "--nocapture"])
            .arg("session::tests::connect_to_a_server_that_is_off")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{log}");
        let tries = log.lines().filter(|l| l.contains("connecting to")).count();
        assert_eq!(tries, 1, "{log}");
    }
}
