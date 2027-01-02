//! Linux server (GNOME on Wayland): input capture through the InputCapture
//! portal and libei.
//!
//! One portal session lasts as long as the server: it is opened (and GNOME
//! may ask for permission) before the server listens, and opened again when
//! it ended and a capture is wanted ([`Sessions`]). While a client is
//! connected, pointer barriers lie on the configured edge of the desktop.
//! When the pointer pushes against one, the portal reports `Activated` and
//! from then on the compositor sends the local mouse and keyboard to the libei
//! socket instead of the desktop. Relative moves, buttons, wheel and keys go
//! through the same [`Engine`] as on Windows. When the virtual cursor crosses
//! back (or on Scroll Lock) the capture is released with the cursor put just
//! inside the edge it left by.
//!
//! The clipboard joins the same portal session when the portal grants it
//! (InputCapture version 2, GNOME 51 and later).
//!
//! Right after the input capture's session the server opens a RemoteDesktop
//! session (`remote_desktop`, one more dialog the first time) to put in the
//! press that starts a drop here of files dragged over from a client. The
//! release of that drag goes to the compositor, not to the capture: the
//! sink tells when its drag is over (`ServerSink::on_release`), and the
//! engine gets the release then.
//!
//! No program sees the keys of another here. Whether the keys are held that
//! the cursor crosses with ([`Cross::Held`]) KWin tells as a capture starts,
//! by the modifiers (`ei_keyboard.modifiers`); without them the capture is
//! let go of at once. Mutter tells nothing, and no desktop tells of other
//! keys: then the barriers are off, and the cursor stays. The hotkey to the
//! next screen comes from the portal while the cursor is here ([`Shortcut`]).
//! A capture starts at a barrier alone, so the pointer is pushed against one
//! for it, through the RemoteDesktop session.
//!
//! The capture thread sleeps in `poll` on the libei socket and on a [`Wake`]
//! that the portal's signals and the commands from other threads use, so it
//! does not wake up while nothing happens.

use std::cell::{Cell, OnceCell};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clip::portal::{PortalClipboard, Refresh};
use clip::{ClipError, Clipboard};
use proto::bus::Connection;
use proto::status::Status;
use proto::wake::Wake;
use proto::{
    BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, Cross, Crossing, Mods,
    Msg, SUBPIXELS,
};
use reis::PendingRequestResult;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent, EiEventConverter};
use zbus::OwnedObjectPath;

use crate::edge::{RETURN_INSET, Rect};
use crate::engine::{Engine, LeaveReason, Out};
use crate::layout::{self, Root};
use crate::mac_logic::source_size;
use crate::portal::{self, Attempt, Barrier, Portal, Signal};
use crate::remote_desktop::{self, Grant};
use crate::shortcut::Shortcut;
use crate::{
    CAPTURE_ASKING, Capture, CaptureEnd, CaptureParams, Event, MotionOut, ServerConfig,
    ServerError, Side, SinkSlot, serve, start_time,
};

/// How long input that arrives before the portal's `Activated` waits for it.
const ACTIVATION_WAIT: Duration = Duration::from_millis(50);
/// How long after a capture was let go of the moves that still came by it are
/// put in on the server ([`Late`]): later, the cursor would be seen to jump.
const LATE_MOST: Duration = Duration::from_millis(250);
/// How long the capture goes on for the click that has KWin count the buttons
/// as up (see [`Clicked`]).
const CLICK_WAIT: Duration = Duration::from_millis(500);
/// How long the capture is kept at most as a file drag comes back from a
/// client on KWin, from when its click was asked for ([`Kept`]).
const KEEP_MOST: Duration = Duration::from_millis(50);
/// How long the modifiers held may come after a capture started: KWin sends
/// them with it.
const MODIFIERS_WAIT: Duration = Duration::from_millis(50);
/// How long a push of the pointer may take to start a capture, before one
/// from elsewhere on the screen is tried.
const PUSH_WAIT: Duration = Duration::from_millis(200);
/// The pointer goes this far at once by a push alone, for as long as one may
/// take: Mutter hands the move that starts a capture on to it as well.
const PUSH_LEAST: f32 = 200.0;
/// The hotkey took the cursor back here with its keys still down: the desktop
/// may tell of it for this long, and again as they repeat.
const ECHO: Duration = Duration::from_millis(600);
/// Smooth scrolling (touchpads) in libei units per wheel notch.
const SCROLL_PER_NOTCH: f32 = 10.0;
const WHEEL_NOTCH: i32 = proto::WHEEL_DELTA;
const STATS_EVERY: Duration = Duration::from_secs(5);
/// How long the portal's `Closed` may come after libei failed: the
/// compositor hangs up on libei as it ends a session, before the portal says
/// so.
const CLOSED_WAIT: Duration = Duration::from_millis(500);
/// The least time from letting go of input that was captured with the
/// barriers down to doing so again (see `Capturer::caught`).
const CAUGHT_EVERY: Duration = Duration::from_secs(1);

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

/// Runs the server until a fatal error or a quit request. Blocks.
pub(crate) fn run(
    cfg: ServerConfig,
    watch: Arc<layout::Watch>,
    status: Arc<Status>,
) -> Result<(), ServerError> {
    start_time();
    let Some(first) = open_first(cfg.listen, &status, Backend::open)? else {
        return Ok(());
    };
    let sessions = Arc::new(Sessions::new(first, Arc::new(Backend::open)));
    let Some((listener, udp)) = crate::held_ports(cfg.listen, &status)? else {
        return Ok(());
    };
    log!("listening on {} (tcp+udp)", listener.local_addr()?);
    let (s1, s2) = (sessions.clone(), sessions);
    serve(
        listener,
        udp,
        &cfg,
        watch,
        status,
        move |p| s1.start_capture(p),
        move || s2.with(|b| b.open_clipboard()),
    )
}

/// What `open` comes to, once the ports on `listen` are known to be free:
/// without them the server cannot run, and it is started again every few
/// seconds, each time with a new session and maybe a dialog for nothing.
/// `None` once `status` was asked to quit.
fn open_first<B: Send>(
    listen: SocketAddr,
    status: &Status,
    open: impl FnOnce(Arc<Attempt>) -> Result<B, ServerError> + Send,
) -> Result<Option<B>, ServerError> {
    if !crate::try_ports(listen, status)? {
        return Ok(None);
    }
    open_unless(|| status.quit_requested(), open).transpose()
}

/// How often [`open_unless`] looks whether to call it off.
const QUIT_POLL: Duration = Duration::from_millis(100);

/// What `open` comes to, which may take as long as the user does to answer a
/// dialog; `None` once `quit` says so, with the dialog called off.
fn open_unless<B: Send>(
    quit: impl Fn() -> bool,
    open: impl FnOnce(Arc<Attempt>) -> Result<B, ServerError> + Send,
) -> Option<Result<B, ServerError>> {
    let attempt = Arc::new(Attempt::default());
    let (tx, rx) = mpsc::channel();
    let tried = attempt.clone();
    let opened = thread::scope(|s| {
        let t = s.spawn(move || {
            let _ = tx.send(open(tried));
        });
        loop {
            match rx.recv_timeout(QUIT_POLL) {
                Ok(r) => return r,
                Err(RecvTimeoutError::Timeout) => {
                    if quit() {
                        attempt.cancel();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => match t.join() {
                    Err(panic) => std::panic::resume_unwind(panic),
                    Ok(()) => unreachable!("it sends before it ends"),
                },
            }
        }
    });
    (!quit()).then_some(opened)
}

/// What [`Sessions`] keeps open: the portal session, or a test's.
trait Opened: Send + 'static {
    /// Why it ended, once it has.
    fn failed(&mut self) -> Option<String>;
    fn start_capture(&self, p: CaptureParams) -> Result<Box<dyn Capture>, ServerError>;
}

type Open<B> = Arc<dyn Fn(Arc<Attempt>) -> Result<B, ServerError> + Send + Sync>;

/// The portal session in use, opened again once it ended and a capture is
/// wanted. That may wait minutes for the user, so it goes on a thread of its
/// own; the hub is told once it is done ([`Event::CaptureAnswered`]).
///
/// Opening one may show the desktop's dialog. That happens at most once on
/// its own: whatever comes of it, the next one waits for a client to connect
/// or for a capture to have run for a while ([`CaptureParams::may_ask`]). A
/// try that failed before the dialog does not count.
struct Sessions<B> {
    slot: Arc<Mutex<Slot<B>>>,
    open: Open<B>,
}

struct Slot<B> {
    state: State<B>,
    /// The dialog may have been shown since a start last was allowed to.
    asked: bool,
}

enum State<B> {
    Open(B),
    Opening(Arc<Attempt>),
    /// Why the last try to open one failed, and whether it may have asked.
    Failed(String, bool),
    /// Ended or not opened, for this reason, which was told.
    Ended(String),
}

impl<B: Opened> Sessions<B> {
    fn new(first: B, open: Open<B>) -> Sessions<B> {
        Sessions {
            slot: Arc::new(Mutex::new(Slot {
                state: State::Open(first),
                asked: false,
            })),
            open,
        }
    }

    fn with<R>(&self, f: impl FnOnce(&B) -> Result<R, ClipError>) -> Result<R, ClipError> {
        match &crate::lock(&self.slot).state {
            State::Open(b) => f(b),
            _ => Err(ClipError::Portal("no input capture session is open".into())),
        }
    }

    fn start_capture(&self, p: CaptureParams) -> Result<Box<dyn Capture>, ServerError> {
        let mut slot = crate::lock(&self.slot);
        if p.may_ask {
            slot.asked = false;
        }
        let why = match &mut slot.state {
            State::Opening(_) => return Err(ServerError::CaptureHeld(CAPTURE_ASKING.into())),
            State::Failed(why, asked) if !p.may_ask => {
                let (why, asked) = (std::mem::take(why), *asked);
                slot.state = State::Ended(why.clone());
                return Err(if asked {
                    ServerError::CaptureHeld(why)
                } else {
                    ServerError::Capture(why)
                });
            }
            State::Open(b) => match b.failed() {
                None => return b.start_capture(p),
                Some(why) => why,
            },
            // A client that just connected is not told of a try before it.
            State::Failed(why, _) | State::Ended(why) => why.clone(),
        };
        if slot.asked {
            slot.state = State::Ended(why.clone());
            return Err(ServerError::CaptureHeld(why));
        }
        log!("no input capture session ({why}): opening another");
        // Drops the session that ended, and closes it with that.
        let attempt = Arc::new(Attempt::default());
        slot.state = State::Opening(attempt.clone());
        let (kept, open) = (Arc::downgrade(&self.slot), self.open.clone());
        let events = p.events.clone();
        let spawned = thread::Builder::new()
            .name("portal-open".into())
            .spawn(move || reopen(&kept, &open, attempt, &events));
        if let Err(e) = spawned {
            slot.state = State::Ended(why);
            return Err(e.into());
        }
        Err(ServerError::CaptureHeld(CAPTURE_ASKING.into()))
    }
}

/// The server ends: a dialog still up goes with it.
impl<B> Drop for Sessions<B> {
    fn drop(&mut self) {
        if let State::Opening(attempt) = &crate::lock(&self.slot).state {
            attempt.cancel();
        }
    }
}

/// Opens a session into `kept`, unless the server ended meanwhile: then it is
/// closed again.
fn reopen<B: Opened>(
    kept: &Weak<Mutex<Slot<B>>>,
    open: &Open<B>,
    attempt: Arc<Attempt>,
    events: &Sender<Event>,
) {
    let opened = open(attempt.clone());
    let Some(kept) = kept.upgrade() else {
        return;
    };
    let asked = attempt.asked();
    {
        let mut slot = crate::lock(&kept);
        slot.asked |= asked;
        slot.state = match opened {
            Ok(b) => State::Open(b),
            Err(ServerError::Capture(why)) => State::Failed(why, asked),
            Err(e) => State::Failed(e.to_string(), asked),
        };
    }
    let _ = events.send(Event::CaptureAnswered);
}

/// The capture's failure for `why`: held when the portal closed the session,
/// as when the user ends it.
fn failure(why: String) -> ServerError {
    if why == portal::CLOSED {
        ServerError::CaptureHeld(why)
    } else {
        ServerError::Capture(why)
    }
}

/// Longest the hub waits for a capture to start. The capture thread may be
/// in calls of the portal that do not answer for longer; the clients are
/// taken for gone when the hub does nothing for
/// [`crate::SILENCE_TIMEOUT`].
const START_WAIT: Duration = Duration::from_secs(2);

/// Where the capture thread says what came of a start. Either it does, or the
/// hub gives up waiting first: one of the two takes `settled`, so a capture
/// that starts too late is known to be nobody's.
struct Reply {
    tx: SyncSender<Result<(), String>>,
    settled: Arc<AtomicBool>,
}

/// The hub's end of a [`Reply`].
struct Starting {
    rx: Receiver<Result<(), String>>,
    settled: Arc<AtomicBool>,
}

impl Reply {
    fn new() -> (Reply, Starting) {
        let (tx, rx) = mpsc::sync_channel(1);
        let settled = Arc::new(AtomicBool::new(false));
        let starting = Starting {
            rx,
            settled: settled.clone(),
        };
        (Reply { tx, settled }, starting)
    }

    /// Whether it is still waited for.
    fn wanted(&self) -> bool {
        !self.settled.load(Ordering::Acquire)
    }

    /// Tells `r`; false when nobody waits for it any more.
    fn give(self, r: Result<(), String>) -> bool {
        !self.settled.swap(true, Ordering::AcqRel) && self.tx.send(r).is_ok()
    }
}

impl Starting {
    /// What the capture thread says within `limit`.
    fn wait(self, limit: Duration) -> Result<(), ServerError> {
        let r = match self.rx.recv_timeout(limit) {
            Err(RecvTimeoutError::Timeout) if !self.settled.swap(true, Ordering::AcqRel) => {
                return Err(ServerError::Capture(
                    "the portal does not answer: the input capture did not start".into(),
                ));
            }
            // Taken by the capture thread just now: it is about to tell.
            Err(RecvTimeoutError::Timeout) => self.rx.recv().ok(),
            r => r.ok(),
        };
        match r {
            Some(r) => r.map_err(failure),
            None => Err(ServerError::Capture(
                "the input capture thread ended".into(),
            )),
        }
    }
}

enum Cmd {
    Start(CaptureParams, Reply),
    Stop(SyncSender<()>),
}

/// The capture thread's commands, with what wakes it for them.
#[derive(Clone)]
struct Cmds {
    tx: Sender<Cmd>,
    wake: Arc<Wake>,
}

impl Cmds {
    fn send(&self, c: Cmd) -> Result<(), ()> {
        self.tx.send(c).map_err(|_| ())?;
        self.wake.wake();
        Ok(())
    }
}

/// The portal session and the thread that reads its libei socket.
struct Backend {
    cmds: Option<Cmds>,
    thread: Option<JoinHandle<String>>,
    /// The connection and session the clipboard joins, when granted.
    clipboard: Option<(Connection, OwnedObjectPath)>,
    /// Reads the clipboard again when a capture starts.
    refresh: Arc<Mutex<Option<Refresh>>>,
}

impl Backend {
    fn open(attempt: Arc<Attempt>) -> Result<Backend, ServerError> {
        let token_file = portal::default_token_file();
        let portal = Portal::open(token_file.as_deref(), attempt, |m| log!("{m}"))
            .map_err(ServerError::Capture)?;
        log!(
            "input capture portal version {}, clipboard access {}",
            portal.version(),
            if portal.clipboard_enabled() {
                "granted"
            } else {
                "not granted"
            }
        );
        let clipboard = portal
            .clipboard_enabled()
            .then(|| (portal.connection().clone(), portal.path()));
        let fd = portal.connect_to_eis().map_err(ServerError::Capture)?;
        // Nothing is captured until a client is connected.
        let _ = portal.disable();
        crate::remote_desktop::open();
        let refresh: Arc<Mutex<Option<Refresh>>> = Arc::default();
        let wake = portal.waker();
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let refreshed = refresh.clone();
        let woken = wake.clone();
        let thread = thread::Builder::new()
            .name("capture".into())
            .spawn(move || {
                proto::prio::raise_current_thread("capture");
                let connected = ei::Context::new(UnixStream::from(fd))
                    .map_err(|e| format!("libei: {e}"))
                    .and_then(|ctx| {
                        let resp = reis::handshake::ei_handshake_blocking(
                            &ctx,
                            "floe",
                            ei::handshake::ContextType::Receiver,
                        )
                        .map_err(|e| format!("libei handshake: {e}"))?;
                        Ok((ctx, resp))
                    });
                let (ctx, resp) = match connected {
                    Ok(c) => {
                        let _ = ready_tx.send(Ok(()));
                        c
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.clone()));
                        return e;
                    }
                };
                let conv = EiEventConverter::new(&ctx, resp);
                let mut c = Capturer::new(portal, ctx, conv, refreshed);
                let why = c.run(&rx, &woken);
                log!("input capture ended: {why}");
                why
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => log!("libei connected"),
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(ServerError::Capture(e));
            }
            Err(_) => {
                let _ = thread.join();
                return Err(ServerError::Capture(
                    "the input capture thread ended".into(),
                ));
            }
        }
        Ok(Backend {
            cmds: Some(Cmds { tx, wake }),
            thread: Some(thread),
            clipboard,
            refresh,
        })
    }

    fn open_clipboard(&self) -> Result<Box<dyn Clipboard + Send>, ClipError> {
        let Some((conn, path)) = &self.clipboard else {
            return Err(ClipError::Portal(
                "the input capture session has no clipboard access".into(),
            ));
        };
        let cb = PortalClipboard::attach(conn.clone(), path.clone())?;
        *self.refresh.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb.refresher());
        Ok(Box::new(cb))
    }
}

impl Opened for Backend {
    fn failed(&mut self) -> Option<String> {
        if self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
            return None;
        }
        let why = self.thread.take().and_then(|t| t.join().ok());
        Some(why.unwrap_or_else(|| "the input capture thread ended".into()))
    }

    fn start_capture(&self, p: CaptureParams) -> Result<Box<dyn Capture>, ServerError> {
        if p.may_ask {
            crate::remote_desktop::may_ask();
        }
        let cmds = self.cmds.clone().expect("set until drop");
        let (reply, starting) = Reply::new();
        cmds.send(Cmd::Start(p, reply))
            .map_err(|_| ServerError::Capture("the input capture thread ended".into()))?;
        starting.wait(START_WAIT)?;
        Ok(Box::new(LinuxCapture::new(cmds)))
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        // The capture thread stops once it sees the commands end.
        if let Some(c) = self.cmds.take() {
            let wake = c.wake.clone();
            drop(c);
            wake.wake();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Longest the hub waits for a capture to stop. What is held on the client is
/// let go of first; the rest are calls of the portal, which the capture thread
/// goes on with when it does not answer. The next capture starts after them.
const STOP_WAIT: Duration = Duration::from_secs(1);

struct LinuxCapture {
    cmds: Cmds,
    /// When it was asked to stop, and where it says that it did.
    asked: OnceCell<(Instant, Receiver<()>)>,
    done: Cell<bool>,
}

impl LinuxCapture {
    fn new(cmds: Cmds) -> LinuxCapture {
        LinuxCapture {
            cmds,
            asked: OnceCell::new(),
            done: Cell::new(false),
        }
    }

    fn ask(&self) -> &(Instant, Receiver<()>) {
        self.asked.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel(1);
            // With the capture thread gone, `rx` sees its end.
            let _ = self.cmds.send(Cmd::Stop(tx));
            (Instant::now(), rx)
        })
    }
}

impl Capture for LinuxCapture {
    fn ask_to_stop(&self) {
        self.ask();
    }

    fn stopped(&self) -> bool {
        let (at, done) = self.ask();
        if done.try_recv() != Err(TryRecvError::Empty) {
            self.done.set(true);
        }
        self.done.get() || at.elapsed() >= STOP_WAIT
    }

    fn stop(self: Box<Self>) {
        let (at, done) = self.ask();
        let left = STOP_WAIT.saturating_sub(at.elapsed());
        if !self.done.get() && done.recv_timeout(left) == Err(RecvTimeoutError::Timeout) {
            log!("the portal does not answer: not waited for the input capture to stop");
        }
    }
}

/// When input that came with the barriers down was last let go of, or the
/// capture stopped (see [`Capturer::caught`]).
#[derive(Default)]
struct Caught(Option<Instant>);

impl Caught {
    /// The capture stopped at `now`: what it still sends is not caught.
    fn stopped(&mut self, now: Instant) {
        self.0 = Some(now);
    }

    /// Whether input that came at `now` is to be let go of, which it then
    /// is: not within [`CAUGHT_EVERY`] of the last time, or of the stop.
    fn due(&mut self, now: Instant) -> bool {
        if self.0.is_some_and(|t| now < t + CAUGHT_EVERY) {
            return false;
        }
        self.0 = Some(now);
        true
    }
}

/// evdev button code to the protocol's `BUTTON_*`.
fn proto_button(code: u32) -> Option<u8> {
    Some(match code {
        BTN_LEFT => BUTTON_LEFT,
        BTN_RIGHT => BUTTON_RIGHT,
        BTN_MIDDLE => BUTTON_MIDDLE,
        BTN_SIDE => BUTTON_BACK,
        BTN_EXTRA => BUTTON_FORWARD,
        _ => return None,
    })
}

/// The buttons whose bits are set in `buttons` (bit `n`: button `n`).
fn held(buttons: u32) -> impl Iterator<Item = u8> {
    (0..u32::BITS as u8).filter(move |b| buttons & (1u32 << b) != 0)
}

/// Turns fractional libei amounts into whole units, keeping the remainder.
#[derive(Debug, Default, Clone, Copy)]
struct Accum {
    x: f32,
    y: f32,
}

impl Accum {
    /// Adds (dx, dy) scaled by `per_unit` and takes out the whole units.
    fn take(&mut self, dx: f32, dy: f32, per_unit: f32) -> (i32, i32) {
        self.x += dx / per_unit;
        self.y += dy / per_unit;
        let (ix, iy) = (self.x.trunc(), self.y.trunc());
        self.x -= ix;
        self.y -= iy;
        (ix as i32, iy as i32)
    }
}

/// libei scroll (positive = down/right, 120 per notch) to the protocol's
/// wheel (positive dy = up, positive dx = right).
fn proto_wheel(discrete_dx: i32, discrete_dy: i32) -> (i32, i32) {
    (discrete_dx, discrete_dy.saturating_neg())
}

/// The client connected now and what the capture keeps for it.
struct Active {
    engine: Engine,
    motion: MotionOut,
    events: Sender<Event>,
    /// Tells the hub that the capture is over, unless the hub stopped it.
    end: CaptureEnd,
    /// The clients next to the server, and the monitors (zones) as the
    /// portal gave them when the barriers were placed.
    roots: Vec<Root>,
    zones: Vec<Rect>,
    barriers: Vec<Barrier>,
    /// Whether the barriers are up.
    enabled: bool,
    /// The capture the portal reported last, while the engine is remote.
    activation: Option<u32>,
    /// The modifiers held, as told since the last capture ended.
    mods: Option<Mods>,
    /// A capture that waits for them.
    reached: Option<Reached>,
    /// The pointer is pushed against a barrier for the hotkey.
    push: Option<Push>,
    /// When a push started a capture: its own move is not the user's.
    pushed: Option<Instant>,
    /// When a capture was let go of at once: input of it may still come.
    refused: Option<Instant>,
    moves: Accum,
    scroll: Accum,
    /// The current libei frame had a discrete scroll; its smooth scroll is
    /// the same wheel turn and is dropped.
    frame_discrete: bool,
    frame_scroll: (f32, f32),
    /// Where a file drag that comes over from a client is dropped.
    sink: SinkSlot,
    /// The buttons that hold a drag of the sink.
    sunk: Sunk,
    clicked: Clicked,
    kept: Option<Kept>,
    /// How far the pointer moved since the click was asked for, which the
    /// cursor has yet to follow.
    slid: (f32, f32),
    /// The moves of a capture that was let go of, on their way by then.
    late: Option<Late>,
    /// The keys (evdev codes) that went down since then and are no one's so
    /// far ([`typed_to_no_one`]), in order.
    typed: Vec<u32>,
    /// See [`WentUp`].
    went_up: WentUp,
}

/// A capture that was let go of with the cursor put `at` there. Until the
/// desktop does so, which libei tells (`StopEmulating`), moves still come here
/// and not to its cursor.
struct Late {
    at: (i32, i32),
    by: (f32, f32),
    until: Instant,
}

impl Late {
    fn new(at: (i32, i32)) -> Late {
        Late {
            at,
            by: (0.0, 0.0),
            until: Instant::now() + LATE_MOST,
        }
    }
}

/// A capture that started at `pt` on the edge of the monitor `zone`.
struct Reached {
    id: Option<u32>,
    pt: (i32, i32),
    zone: Rect,
    /// How long it waits for the modifiers.
    until: Instant,
}

/// The pushes of the pointer against a barrier (see [`push_steps`]).
struct Push {
    /// The hotkey is still down.
    held: bool,
    tried: usize,
    /// When the next one goes, or it is given up on.
    until: Instant,
}

/// The moves for the push number `tried` against the edge on `side` of the
/// desktop `desk`; none after the last. Where the pointer is nobody tells,
/// and not all of an edge may be next to it where monitors differ in size: it
/// goes straight to the edge first, then along either end of it.
fn push_steps(side: Side, desk: Rect, tried: usize) -> Option<Vec<(i32, i32)>> {
    let (w, h) = (2 * desk.width(), 2 * desk.height());
    let (out, along) = match side {
        Side::Left => ((-w, 0), (0, h)),
        Side::Right => ((w, 0), (0, h)),
        Side::Top => ((0, -h), (w, 0)),
        Side::Bottom => ((0, h), (w, 0)),
    };
    Some(match tried {
        0 => vec![out],
        1 => vec![along, out],
        2 => vec![(-along.0, -along.1), out],
        _ => return None,
    })
}

/// Whether the barriers are to be up for crossing as `c` says, without the
/// hotkey: with keys held only where the desktop tells them, `blind` when it
/// does not.
fn edges_open(c: Crossing, blind: bool) -> bool {
    match c.cross {
        Cross::Free => true,
        Cross::Held(keys) => !blind && keys.key.is_none(),
        Cross::HotkeyOnly => false,
    }
}

/// The modifiers in the xkb mask `bits`.
fn mods_of_xkb(bits: u32) -> Mods {
    [
        (1, Mods::SHIFT),
        (1 << 2, Mods::CTRL),
        (1 << 3, Mods::ALT),
        (1 << 6, Mods::META),
    ]
    .into_iter()
    .filter(|(bit, _)| bits & bit != 0)
    .fold(Mods::NONE, |mods, (_, m)| mods.with(m))
}

/// The bounding box of `zones` and `z`.
fn desk_of(z: Rect, zones: &[Rect]) -> Rect {
    zones.iter().fold(z, |d, m| Rect {
        left: d.left.min(m.left),
        top: d.top.min(m.top),
        right: d.right.max(m.right),
        bottom: d.bottom.max(m.bottom),
    })
}

/// The buttons that hold a drag of the sink, whose release the capture does
/// not see.
#[derive(Default)]
struct Sunk {
    /// The copy id of the drag started last.
    drag: u64,
    /// Bit `n`: button `n`.
    buttons: u32,
}

impl Sunk {
    fn start(&mut self, drag: u64, buttons: u32) {
        self.drag = drag;
        self.buttons |= buttons;
    }

    /// The buttons that go up as `drag` is over: none when a newer one came
    /// since.
    fn over(&mut self, drag: u64) -> u32 {
        if drag == self.drag {
            std::mem::take(&mut self.buttons)
        } else {
            0
        }
    }
}

/// The click of each button held as a file drag comes back from a client.
///
/// KWin counts those buttons down, whose presses came while captured, and
/// keeps the pointer where it was until they go up: the drag surface would
/// not get it. It drops a release from a device that did not press that
/// button (`org_kde_kwin_fake_input` in 6.6), so they are clicked. That goes
/// in while the input is still captured: KWin counts it and gives it to the
/// capture, not to the window the pointer is on. What is to be done as the
/// cursor comes back waits until the capture saw it, [`CLICK_WAIT`] at most.
#[derive(Default)]
struct Clicked {
    /// Button and whether down, in the order they come.
    left: VecDeque<(u8, bool)>,
    /// Until when what is to be done waits, if it does.
    until: Option<Instant>,
    /// When the click was asked for, once the capture saw all of it.
    seen: Option<Instant>,
}

impl Clicked {
    fn wait(&mut self, buttons: u32, until: Instant) {
        self.left = held(buttons)
            .flat_map(|b| [(b, true), (b, false)])
            .collect();
        self.until = Some(until);
        self.seen = None;
    }

    /// Whether the capture got `button` from there and not from the user.
    fn takes(&mut self, button: u8, down: bool) -> bool {
        let ours = self.left.front() == Some(&(button, down));
        if ours {
            self.left.pop_front();
            if self.left.is_empty() {
                self.seen = self.until.and_then(|t| t.checked_sub(CLICK_WAIT));
            }
        }
        ours
    }

    /// No click comes now: what is to be done waits no more, and `flush`
    /// goes on without one.
    fn give_up(&mut self) {
        self.left.clear();
        self.until.get_or_insert_with(Instant::now);
    }

    fn waits(&self, now: Instant) -> bool {
        !self.left.is_empty() && self.until.is_some_and(|t| now < t)
    }
}

/// The capture that goes on after the cursor came back from a client with a
/// file drag, on KWin. A button-up is known only to who gets it: the capture
/// while it goes on, the drag's surface once that is under the cursor, and
/// nobody in between. The surface comes under the cursor while the capture
/// goes on, but a press put in then goes to the capture. So the capture is
/// kept until the drag's press is to go in (`sink::Keeps`), which is once
/// its surface is there, or until [`KEEP_MOST`] after the click.
struct Kept {
    until: Instant,
    /// When the click was asked for.
    since: Instant,
    /// The capture, and where it was to put the cursor.
    id: u32,
    warp: (i32, i32),
}

/// evdev codes of the keys the desktop keeps count of itself while the
/// capture goes on, and acts on: the modifiers and the locks, and Escape,
/// whose going up ends a drag.
const KEPT_BY_DESKTOP: [u32; 12] = [1, 29, 42, 54, 56, 58, 69, 70, 97, 100, 125, 126];

/// The keys (evdev codes) that were down as a capture began and went up while
/// it went on: the capture got that, and KWin tells the window they went down
/// in nothing of it, which has them down until they are pressed again. Once
/// the capture is over they are pressed and let go of there through the
/// RemoteDesktop session, where there is one: KWin tells no window of a key
/// going down that it has down already, and tells it of the key going up.
/// Its own device may not let go of a key it did not press.
#[derive(Default)]
struct WentUp(Vec<u32>);

/// Ctrl, Shift and Alt, left and right: the keys held while the cursor goes
/// over. Pressed once more where the desktop did have them up, they do
/// nothing; a letter would be typed, and the Windows key opens the launcher.
const GIVEN_BACK: [u32; 6] = [29, 97, 42, 54, 56, 100];

impl WentUp {
    /// The key `code` went `down` or up while the cursor was on a client, and
    /// the engine `took` it for that one or did not: one that it did not take
    /// going up was pressed here before.
    fn key(&mut self, code: u32, down: bool, took: bool) {
        self.0.retain(|&c| c != code);
        if !down && !took && GIVEN_BACK.contains(&code) {
            self.0.push(code);
        }
    }

    /// The capture is over: the desktop hears of them, and none is left.
    fn give_back(&mut self) {
        let now = Instant::now();
        for code in self.0.drain(..) {
            remote_desktop::tap(code, now);
        }
    }
}

/// Whether the key with evdev `code`, which the capture got while the cursor
/// was back on the server already, is lost: it went down, the engine did not
/// take it, and the desktop does not count it. KWin gives neither it nor its
/// going up to a window then.
fn typed_to_no_one(code: u32, down: bool, taken: bool) -> bool {
    down && !taken && !KEPT_BY_DESKTOP.contains(&code)
}

/// Where the cursor goes that was to go to `warp` and moved by `slid` since,
/// on the monitors `zones`: as far that way as `warp`'s monitor goes, where
/// there is none.
fn slid_to(warp: (i32, i32), slid: (f32, f32), zones: &[Rect]) -> (i32, i32) {
    let to = (
        warp.0.saturating_add(slid.0.round() as i32),
        warp.1.saturating_add(slid.1.round() as i32),
    );
    let holds = |z: &Rect, p: (i32, i32)| {
        (z.left..z.right).contains(&p.0) && (z.top..z.bottom).contains(&p.1)
    };
    if zones.iter().any(|z| holds(z, to)) {
        return to;
    }
    match zones.iter().find(|z| holds(z, warp)) {
        Some(z) => (
            to.0.clamp(z.left, (z.right - 1).max(z.left)),
            to.1.clamp(z.top, (z.bottom - 1).max(z.top)),
        ),
        None => warp,
    }
}

/// The buttons of the drag that starts here once `out` is carried out.
fn comes_back(out: &[Out]) -> Option<u32> {
    out.iter().find_map(|o| match o {
        Out::SinkStart { buttons, .. } => Some(*buttons),
        _ => None,
    })
}

/// How far the cursor, put `at` there, goes on for moves `by` that much: not
/// onto a border, where they might start a capture.
fn late_by(at: (i32, i32), by: (f32, f32), zones: &[Rect]) -> (i32, i32) {
    let (x, y) = slid_to(at, by, zones);
    let Some(z) = zones
        .iter()
        .find(|z| (z.left..z.right).contains(&x) && (z.top..z.bottom).contains(&y))
    else {
        return (0, 0);
    };
    let off = |to: i32, at: i32, from: i32, end: i32| {
        let (first, last) = (from + RETURN_INSET, end - 1 - RETURN_INSET);
        to.max(first.min(at)).min(last.max(at))
    };
    (
        off(x, at.0, z.left, z.right) - at.0,
        off(y, at.1, z.top, z.bottom) - at.1,
    )
}

#[derive(Default)]
struct Stats {
    moves: u64,
    keys: u64,
    buttons: u64,
    early: u64,
}

impl Stats {
    fn is_empty(&self) -> bool {
        (self.moves | self.keys | self.buttons | self.early) == 0
    }
}

struct Capturer {
    portal: Portal,
    ctx: ei::Context,
    conv: EiEventConverter,
    active: Option<Active>,
    out: Vec<Out>,
    stats: Stats,
    stats_at: Instant,
    /// The portal lets the session read the clipboard only while it
    /// captures, so a change made before is read again on entering.
    refresh: Arc<Mutex<Option<Refresh>>>,
    /// The sink's drags that ended, and how (see `ServerSink::on_release`),
    /// and where the sink tells it.
    released: Receiver<(u64, bool)>,
    released_tx: Sender<(u64, bool)>,
    shortcut: Shortcut,
    /// How the cursor crosses, as last acted on ([`Capturer::follow_crossing`]).
    crossing: Option<Crossing>,
    /// The desktop did not tell the modifiers held.
    blind: bool,
    /// When the hotkey took the cursor back here (see [`ECHO`]).
    hopped: Option<Instant>,
    /// See [`Capturer::caught`].
    caught: Caught,
}

impl Capturer {
    fn new(
        portal: Portal,
        ctx: ei::Context,
        conv: EiEventConverter,
        refresh: Arc<Mutex<Option<Refresh>>>,
    ) -> Capturer {
        let (released_tx, released) = mpsc::channel();
        let wake = portal.waker();
        let shortcut = Shortcut::new(wake.clone());
        crate::crossing::on_change(Box::new(move || wake.wake()));
        Capturer {
            portal,
            ctx,
            conv,
            refresh,
            released,
            released_tx,
            shortcut,
            crossing: None,
            blind: false,
            hopped: None,
            active: None,
            out: Vec::new(),
            caught: Caught::default(),
            stats: Stats::default(),
            stats_at: Instant::now(),
        }
    }

    /// Runs until the commands end or the portal or libei fails; returns why.
    /// Sleeps on the libei socket and `wake`, which the portal's signals
    /// and the commands wake.
    fn run(&mut self, cmds: &Receiver<Cmd>, wake: &Wake) -> String {
        loop {
            loop {
                match cmds.try_recv() {
                    // One that nobody waits for any more is not started.
                    Ok(Cmd::Start(p, reply)) if reply.wanted() => {
                        let r = self.start(p);
                        if !reply.give(r) {
                            self.stop();
                        }
                    }
                    Ok(Cmd::Start(..)) => {}
                    Ok(Cmd::Stop(reply)) => {
                        self.stop();
                        let _ = reply.send(());
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.stop();
                        return "stopped".into();
                    }
                }
            }
            if let Err(why) = self.signals(Duration::ZERO) {
                return self.fail(why);
            }
            while let Ok((drag, dropped)) = self.released.try_recv() {
                self.sink_released(drag, dropped);
            }
            if self.stats.is_empty() {
                // The window of the next statistics starts with their first input.
                self.stats_at = Instant::now();
            }
            if let Err(why) = self.read_ei() {
                return self.fail(why);
            }
            while let Some(down) = self.shortcut.told() {
                if down {
                    self.hotkey();
                } else if let Some(a) = &mut self.active {
                    a.engine.hotkey_told_up();
                    if let Some(p) = &mut a.push {
                        p.held = false;
                    }
                }
            }
            self.files_told();
            self.look_at_waits();
            if let Err(why) = self.follow_crossing() {
                return self.fail(why);
            }
            // The newest position goes out once the input read so far is handled.
            if let Some(a) = &mut self.active {
                a.motion.flush();
            }
            self.log_stats();
            let timeout = (!self.stats.is_empty() && proto::status::verbose())
                .then(|| STATS_EVERY.saturating_sub(self.stats_at.elapsed()));
            let timeout = [timeout, self.due_in()].into_iter().flatten().min();
            if let Err(e) = wake.wait(self.ctx.as_fd(), timeout) {
                return self.fail(format!("libei poll: {e}"));
            }
        }
    }

    fn start(&mut self, p: CaptureParams) -> Result<(), String> {
        self.stop();
        let roots = p.engine.roots();
        let mut motion = p.motion;
        // This loop reads the input itself: positions go out from here.
        motion.set_direct();
        if let Some(sink) = crate::lock(&p.sink).clone() {
            let tx = self.released_tx.clone();
            let wake = self.portal.waker();
            sink.on_release(Box::new(move |drag, dropped| {
                let _ = tx.send((drag, dropped));
                wake.wake();
            }));
        }
        let mut engine = p.engine;
        let wake = self.portal.waker();
        engine.wake_with(move || wake.wake());
        let mut a = Active {
            engine,
            motion,
            events: p.events,
            end: p.end,
            sink: p.sink,
            sunk: Sunk::default(),
            clicked: Clicked::default(),
            kept: None,
            slid: (0.0, 0.0),
            late: None,
            typed: Vec::new(),
            went_up: WentUp::default(),
            roots,
            zones: Vec::new(),
            barriers: Vec::new(),
            enabled: true,
            activation: None,
            mods: None,
            reached: None,
            push: None,
            pushed: None,
            refused: None,
            moves: Accum::default(),
            scroll: Accum::default(),
            frame_discrete: false,
            frame_scroll: (0.0, 0.0),
        };
        (a.zones, a.barriers) = self.place_barriers(&a.roots, true)?;
        a.engine.set_monitors(&a.zones);
        log!("input capture started");
        self.active = Some(a);
        // Asked for again if the desktop ended it, or acted on for the first
        // time.
        self.crossing = None;
        Ok(())
    }

    /// Acts on a change of how the cursor crosses: the hotkey the desktop
    /// tells of, and whether the barriers are up.
    fn follow_crossing(&mut self) -> Result<(), String> {
        let Some(a) = &mut self.active else {
            return Ok(());
        };
        let now = a.engine.crossing();
        if self.crossing != Some(now) {
            self.crossing = Some(now);
            self.shortcut.set(now.next_screen);
            if let Cross::Held(keys) = now.cross
                && !edges_open(now, self.blind)
            {
                log!(
                    "this desktop does not tell Floe whether {keys} is held: the cursor does \
                     not leave at the edges"
                );
            }
        }
        let wanted = edges_open(now, self.blind)
            || a.push.is_some()
            || a.reached.is_some()
            || a.engine.is_remote();
        if wanted == a.enabled {
            return Ok(());
        }
        a.enabled = wanted;
        if wanted {
            return self.replace_barriers(false);
        }
        if let Err(e) = self.portal.take_down() {
            log!("disabling the input capture: {e}");
        }
        Ok(())
    }

    /// Places the barriers again, on the monitors as they are now.
    fn replace_barriers(&mut self, tell: bool) -> Result<(), String> {
        let Some(a) = &self.active else {
            return Ok(());
        };
        let roots = a.roots.clone();
        let (zones, barriers) = match self.place_barriers(&roots, tell) {
            Ok(placed) => placed,
            Err(why) => {
                // The session is kept, unless it is what ended: the hub
                // starts a capture on it again with no dialog.
                let why = self.fail(why);
                return if why == portal::CLOSED {
                    Err(why)
                } else {
                    log!("placing the barriers: {why}");
                    Ok(())
                };
            }
        };
        if let Some(a) = &mut self.active {
            a.engine.set_monitors(&zones);
            a.zones = zones;
            a.barriers = barriers;
        }
        Ok(())
    }

    /// The desktop says that the hotkey was pressed. On a client its keys come
    /// with the rest, and the engine acts on them.
    fn hotkey(&mut self) {
        let now = Instant::now();
        let Some(a) = &mut self.active else {
            return;
        };
        if a.engine.is_remote() || a.push.is_some() {
            return;
        }
        if self.hopped.is_some_and(|t| now < t + ECHO) {
            self.hopped = Some(now);
            return;
        }
        if !a.engine.may_leave_by_hotkey(&mut self.out) {
            return;
        }
        if remote_desktop::pointer() != Grant::Yes {
            log!(
                "the hotkey needs the remote desktop permission of your desktop, to bring the \
                 pointer to the edge"
            );
            remote_desktop::need();
            return;
        }
        a.push = Some(Push {
            held: true,
            tried: 0,
            until: now,
        });
        // The barriers go up first (`follow_crossing`), then the pointer.
    }

    /// Goes on with what waited long enough: the next push for the hotkey, or
    /// a capture whose modifiers nobody told.
    fn look_at_waits(&mut self) {
        let now = Instant::now();
        let Some(a) = &mut self.active else {
            return;
        };
        if a.reached.as_ref().is_some_and(|r| now >= r.until) {
            self.blind = true;
            // Said, and the barriers taken down, by `follow_crossing`.
            self.crossing = None;
            self.refuse();
            return;
        }
        if a.clicked.until.is_some_and(|t| now >= t) {
            log!("file drag from a client: its button could not be counted up");
            self.flush();
            return;
        }
        if (a.kept.as_ref()).is_some_and(|k| now >= k.until || crate::sink::KEEPS.asked()) {
            self.let_go_of_kept();
            return;
        }
        if !a.enabled {
            return;
        }
        let Some(push) = a.push.as_mut().filter(|p| now >= p.until) else {
            return;
        };
        let steps = (a.barriers.first()).and_then(|b| {
            let side = (a.roots.iter().map(|r| r.side)).find(|s| {
                portal::barriers_for(*s, &a.zones)
                    .iter()
                    .any(|o| o.position == b.position)
            })?;
            push_steps(side, desk_of(b.zone, &a.zones), push.tried)
        });
        push.tried += 1;
        push.until = now + PUSH_WAIT;
        match steps {
            Some(steps) => remote_desktop::push(steps),
            None => {
                a.push = None;
                log!("the hotkey did not start a capture: the pointer reached no edge");
            }
        }
    }

    /// How long until [`Capturer::look_at_waits`] has something to do.
    fn due_in(&self) -> Option<Duration> {
        let a = self.active.as_ref()?;
        let reached = a.reached.as_ref().map(|r| r.until);
        let push = a.push.as_ref().map(|p| p.until);
        let kept = a.kept.as_ref().map(|k| k.until);
        let due = [reached, push, a.clicked.until, kept]
            .into_iter()
            .flatten()
            .min()?;
        Some(due.saturating_duration_since(Instant::now()))
    }

    /// Lets go of the capture that was kept for a drag's surface ([`Kept`]),
    /// the cursor put where the pointer went meanwhile.
    fn let_go_of_kept(&mut self) {
        if let Some(a) = &mut self.active
            && let Some(k) = a.kept.take()
        {
            let (x, y) = slid_to(k.warp, std::mem::take(&mut a.slid), &a.zones);
            log!(
                "file drag from a client: the capture went on for {:.1} ms; server cursor at ({x}, {y})",
                k.since.elapsed().as_micros() as f64 / 1000.0
            );
            match (self.portal).release(Some(k.id), Some((f64::from(x), f64::from(y)))) {
                Ok(()) => a.late = Some(Late::new((x, y))),
                Err(e) => log!("releasing the capture: {e}"),
            }
            a.went_up.give_back();
            // Typed to the capture, with the cursor here already: they go
            // in now, each once and let go of at once.
            let typed = std::mem::take(&mut a.typed);
            if !typed.is_empty() {
                log!(
                    "file drag from a client: {} key(s) pressed while the capture went on go in now",
                    typed.len()
                );
            }
            let now = Instant::now();
            for code in typed {
                remote_desktop::tap(code, now);
            }
        }
        crate::sink::KEEPS.free();
    }

    /// The desktop let go of the capture: what moved until then ([`Late`]) goes
    /// in on the server, should the cursor still be there, as the desktop would
    /// have moved it. It gave the moves accelerated, and takes them as they are.
    /// Never asks for the permission: without it they are lost.
    fn put_in_late(&mut self) {
        let Some(a) = &mut self.active else {
            return;
        };
        let Some(l) = a.late.take().filter(|l| Instant::now() < l.until) else {
            return;
        };
        if a.engine.is_remote() || a.reached.is_some() {
            return;
        }
        let (dx, dy) = late_by(l.at, l.by, &a.zones);
        if (dx, dy) != (0, 0) && remote_desktop::pointer() == Grant::Yes {
            remote_desktop::nudge(dx, dy, l.until);
        }
    }

    /// The capture that was kept ([`Kept`]) is over on its own.
    fn kept_is_over(&mut self) {
        if let Some(a) = &mut self.active
            && a.kept.take().is_some()
        {
            a.typed.clear();
            a.went_up.give_back();
            crate::sink::KEEPS.free();
        }
    }

    /// Lets go of the capture that waits for the modifiers, the pointer where
    /// it is.
    fn refuse(&mut self) {
        if let Some(a) = &mut self.active
            && let Some(r) = a.reached.take()
        {
            a.mods = None;
            a.refused = Some(Instant::now());
            let _ = self.portal.release(r.id, None);
        }
    }

    /// The capture `r` goes on to a client if the engine lets it.
    fn enter(&mut self, r: Reached) {
        let Some(a) = &mut self.active else {
            return;
        };
        if let Some(mods) = a.mods.take() {
            a.engine.sync_mods(mods);
        }
        let entered = if let Some(push) = a.push.take() {
            a.pushed = Some(Instant::now());
            a.engine.hotkey_told(push.held, &mut self.out)
        } else {
            let desk = desk_of(r.zone, &a.zones);
            let hits = layout::probe(&a.roots, r.pt, desk, &a.zones, || Some(r.zone));
            a.engine.on_local_move(&hits, &mut self.out)
        };
        if entered {
            a.activation = r.id;
            self.flush();
        } else {
            self.out.clear();
            a.reached = Some(r);
            self.refuse();
        }
    }

    /// Puts barriers on the desktop edges the clients in `roots` are next to
    /// and enables the capture. Returns the zones and the barriers placed.
    /// `tell` logs them.
    fn place_barriers(
        &mut self,
        roots: &[Root],
        tell: bool,
    ) -> Result<(Vec<Rect>, Vec<Barrier>), String> {
        let (zones, zone_set) = self.portal.zones()?;
        let mut sides: Vec<Side> = roots.iter().map(|r| r.side).collect();
        sides.dedup();
        let mut barriers: Vec<Barrier> = Vec::new();
        for side in sides {
            for mut b in portal::barriers_for(side, &zones) {
                if barriers.iter().any(|o| o.position == b.position) {
                    continue;
                }
                b.id = barriers.len() as u32 + 1;
                barriers.push(b);
            }
        }
        if barriers.is_empty() {
            return Err(format!("no monitor edge next to a client ({zones:?})"));
        }
        let failed = self.portal.set_barriers(&barriers, zone_set)?;
        barriers.retain(|b| !failed.contains(&b.id));
        if barriers.is_empty() {
            return Err(format!("the portal refused every barrier ({failed:?})"));
        }
        for z in zones.iter().filter(|_| tell) {
            log!(
                "monitor ({}, {}) {}x{}",
                z.left,
                z.top,
                z.width(),
                z.height()
            );
        }
        for b in barriers.iter().filter(|_| tell) {
            log!("barrier {} at {:?}", b.id, b.position);
        }
        if !failed.is_empty() {
            log!("the portal refused barriers {failed:?}");
        }
        self.portal.enable()?;
        Ok((zones, barriers))
    }

    /// Ends the capture for `why`, told to the hub; returns what the reason
    /// turned out to be. The input is let go of first, then the portal's
    /// `Closed` is waited for a little: it says that `why` only followed from
    /// the session being ended.
    fn fail(&mut self, why: String) -> String {
        if let Some(a) = &mut self.active {
            a.engine.release(&mut self.out);
            self.flush();
        }
        self.kept_is_over();
        let why = if why == portal::CLOSED || self.closing() {
            portal::CLOSED.into()
        } else {
            why
        };
        if let Some(a) = &mut self.active {
            a.end.because(failure(why.clone()));
        }
        self.stop();
        why
    }

    /// Whether the portal closed the session, or does within [`CLOSED_WAIT`].
    fn closing(&mut self) -> bool {
        let until = Instant::now() + CLOSED_WAIT;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match self.portal.next_signal(left) {
                Ok(Some(Signal::Closed)) => return true,
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return false,
            }
        }
    }

    /// Leaves remote mode, if in it, and disables the capture.
    fn stop(&mut self) {
        let Some(a) = &mut self.active else {
            return;
        };
        let was_remote = a.engine.is_remote();
        a.engine.release(&mut self.out);
        a.clicked.give_up();
        self.flush();
        self.let_go_of_kept();
        if let Some(a) = &self.active
            && let Some(sink) = crate::lock(&a.sink).clone()
        {
            sink.stop();
        }
        if let Err(e) = self.portal.take_down() {
            log!("disabling the input capture: {e}");
        }
        self.active = None;
        self.caught.stopped(Instant::now());
        if was_remote {
            log!("input capture stopped while remote, local input released");
        } else {
            log!("input capture stopped");
        }
    }

    /// Handles the portal's signals, waiting at most `wait` for the first one.
    fn signals(&mut self, mut wait: Duration) -> Result<(), String> {
        while let Some(s) = self.portal.next_signal(wait)? {
            wait = Duration::ZERO;
            self.signal(s)?;
        }
        Ok(())
    }

    fn signal(&mut self, s: Signal) -> Result<(), String> {
        if matches!(s, Signal::Activated { .. }) {
            // Another capture: the one kept is over.
            self.kept_is_over();
        }
        if matches!(s, Signal::Activated { .. } | Signal::Deactivated { .. })
            && let Some(a) = &mut self.active
        {
            // The capture that was to see a click is over.
            a.clicked.left.clear();
            if a.clicked.until.is_some() {
                self.flush();
            }
        }
        let Some(a) = &mut self.active else {
            if let Signal::Activated { id, .. } = s {
                // No client: give the pointer back at once.
                let _ = self.portal.release(id, None);
            }
            if s == Signal::Closed {
                return Err(portal::CLOSED.into());
            }
            return Ok(());
        };
        match s {
            Signal::Activated {
                id,
                cursor,
                barrier,
            } => {
                let b = barrier
                    .and_then(|n| a.barriers.iter().find(|b| b.id == n))
                    .or(a.barriers.first())
                    .copied();
                let Some(b) = b else {
                    let _ = self.portal.release(id, None);
                    return Ok(());
                };
                let (x, y) = cursor.map_or_else(
                    || {
                        let p = b.position;
                        ((p.0 + p.2) / 2, (p.1 + p.3) / 2)
                    },
                    |(x, y)| (x.round() as i32, y.round() as i32),
                );
                a.moves = Accum::default();
                a.scroll = Accum::default();
                if a.engine.is_remote() {
                    a.activation = id;
                    return Ok(());
                }
                // Onto the edge of the barrier's monitor, where the probe
                // looks for a border with a client next to it.
                let z = b.zone;
                let reached = Reached {
                    id,
                    pt: (x.clamp(z.left, z.right - 1), y.clamp(z.top, z.bottom - 1)),
                    zone: z,
                    until: Instant::now() + MODIFIERS_WAIT,
                };
                let held = matches!(a.engine.crossing().cross, Cross::Held(_));
                if held && a.push.is_none() && a.mods.is_none() {
                    a.reached = Some(reached);
                } else {
                    self.enter(reached);
                }
            }
            Signal::Deactivated { id } => {
                if a.reached.as_ref().is_some_and(|r| r.id == id) {
                    a.reached = None;
                }
                if (a.kept.as_ref()).is_some_and(|k| id.is_none() || id == Some(k.id)) {
                    self.kept_is_over();
                    return Ok(());
                }
                if a.engine.is_remote() && (id.is_none() || id == a.activation) {
                    // The compositor ended the capture on its own.
                    a.activation = None;
                    log!("the compositor ended the capture");
                    a.went_up.give_back();
                    a.engine.release(&mut self.out);
                    self.flush();
                }
            }
            // KWin says so of barriers taken down here too.
            Signal::Disabled if !a.enabled => {}
            Signal::Disabled | Signal::ZonesChanged => {
                log!("{s:?}: placing the barriers again");
                self.kept_is_over();
                let Some(a) = &mut self.active else {
                    return Ok(());
                };
                if a.engine.is_remote() {
                    a.engine.release(&mut self.out);
                    self.flush();
                }
                if let Some(a) = &mut self.active {
                    a.reached = None;
                    a.enabled = true;
                }
                self.replace_barriers(true)?;
            }
            Signal::Closed => return Err(portal::CLOSED.into()),
        }
        Ok(())
    }

    /// The sink's `drag` is over (see `ServerSink::on_release`): its
    /// buttons went up where the capture does not see them. Called off
    /// first when it did not drop.
    fn sink_released(&mut self, drag: u64, dropped: bool) {
        let Some(a) = &mut self.active else {
            return;
        };
        let buttons = a.sunk.over(drag);
        if buttons == 0 {
            return;
        }
        let sink = crate::lock(&a.sink).clone();
        if !dropped && let Some(sink) = &sink {
            sink.escape();
        }
        for button in held(buttons) {
            if a.engine.is_remote() {
                // The cursor left: the sink only lets go of the press.
                if let Some(sink) = &sink {
                    sink.up(button);
                }
            } else {
                a.engine.on_button(button, false, &mut self.out);
            }
        }
        self.flush();
    }

    /// Carries a file drag over that was reported just after the cursor went
    /// to a client, with no input since (see [`Engine::files_told`]). No
    /// button is seen here before that, so none stops the cursor at an edge.
    fn files_told(&mut self) {
        if let Some(a) = &mut self.active {
            a.engine.files_told(&mut self.out);
            if !self.out.is_empty() {
                self.flush();
            }
        }
    }

    /// Carries out queued outputs, unless a click goes first (see
    /// [`Clicked`]).
    fn flush(&mut self) {
        let Some(a) = &mut self.active else {
            self.out.clear();
            return;
        };
        let now = Instant::now();
        if a.clicked.waits(now) {
            return;
        }
        let clicked = a.clicked.until.take().is_some();
        if !clicked
            && remote_desktop::on_kwin()
            && remote_desktop::pointer() == Grant::Yes
            && a.activation.is_some()
            && let Some(buttons) = comes_back(&self.out)
            && crate::lock(&a.sink).is_some()
        {
            a.clicked.wait(buttons, now + CLICK_WAIT);
            a.slid = (0.0, 0.0);
            a.typed.clear();
            for button in held(buttons) {
                // One that late might come after the capture.
                remote_desktop::click(button, now + CLICK_WAIT / 2);
            }
            return;
        }
        // With the click seen in time, the capture goes on for the drag.
        let keep = (a.clicked.seen.take())
            .filter(|t| clicked && now < *t + KEEP_MOST)
            .filter(|_| comes_back(&self.out).is_some() && crate::lock(&a.sink).is_some());
        let mut unsunk = None;
        for out in self.out.drain(..) {
            if !matches!(out, Out::Motion(..)) {
                // Motion so far goes out before what follows it.
                a.motion.flush();
            }
            match out {
                Out::Send(msg) => {
                    a.motion.put(msg, &a.events);
                }
                Out::Motion(x, y, frac) => a.motion.send(x, y, frac),
                Out::Target(id) => {
                    let _ = a.events.send(Event::Target(id));
                    a.motion.select(id);
                }
                Out::Entered { client, server } => {
                    let enter = Msg::Enter {
                        x: client.0,
                        y: client.1,
                    };
                    a.motion.put(enter, &a.events);
                    log!(
                        "enter: server ({}, {}) -> client ({}, {})",
                        server.0,
                        server.1,
                        client.0,
                        client.1
                    );
                    if let Some((w, h)) = source_size(&a.zones, server) {
                        a.engine.set_source_size(w, h);
                    }
                    if let Some(r) = &*self.refresh.lock().unwrap_or_else(|e| e.into_inner()) {
                        r.refresh();
                    }
                    // A drop the sink still holds would land on the server
                    // wherever the cursor is when its files come.
                    if let Some(sink) = crate::lock(&a.sink).clone() {
                        sink.leave();
                    }
                }
                Out::Left { reason, warp } => {
                    a.mods = None;
                    if reason == LeaveReason::Hotkey {
                        self.hopped = Some(Instant::now());
                    }
                    a.motion.put(Msg::Leave, &a.events);
                    log!(
                        "leave ({reason:?}): server cursor at ({}, {})",
                        warp.0,
                        warp.1
                    );
                    // After Deactivated the activation is gone already.
                    match (a.activation.take(), keep) {
                        (Some(id), Some(since)) => {
                            let wake = self.portal.waker();
                            crate::sink::KEEPS.keep(Box::new(move || wake.wake()));
                            a.kept = Some(Kept {
                                until: since + KEEP_MOST,
                                since,
                                id,
                                warp,
                            });
                        }
                        (Some(id), None) => {
                            match (self.portal)
                                .release(Some(id), Some((f64::from(warp.0), f64::from(warp.1))))
                            {
                                Ok(()) => a.late = Some(Late::new(warp)),
                                Err(e) => log!("releasing the capture: {e}"),
                            }
                            a.went_up.give_back();
                        }
                        (None, _) => {}
                    }
                }
                Out::SinkStart { id, names, buttons } => {
                    a.sunk.start(id, buttons);
                    match crate::lock(&a.sink).clone() {
                        Some(sink) => sink.start(id, names, buttons),
                        None => unsunk = Some(id),
                    }
                }
                Out::SinkUp(button) => {
                    // Let go of here already: the cursor went over to a
                    // client with it held.
                    a.sunk.buttons &= !(1u32 << button);
                    if let Some(sink) = crate::lock(&a.sink).clone() {
                        sink.up(button);
                    }
                }
            }
        }
        if let Some(drag) = unsunk {
            // Nothing drops here: the buttons count as up at once.
            self.sink_released(drag, false);
        }
    }

    fn read_ei(&mut self) -> Result<(), String> {
        // Ok(0) is "nothing to read"; the end of the socket is an error.
        self.ctx.read().map_err(|e| format!("libei: {e}"))?;
        while let Some(r) = self.ctx.pending_event() {
            match r {
                PendingRequestResult::Request(ev) => self
                    .conv
                    .handle_event(ev)
                    .map_err(|e| format!("libei protocol: {e}"))?,
                PendingRequestResult::ParseError(e) => return Err(format!("libei parse: {e}")),
                PendingRequestResult::InvalidObject(_) => {}
            }
        }
        while let Some(ev) = self.conv.next_event() {
            self.ei_event(ev)?;
        }
        let _ = self.ctx.flush();
        Ok(())
    }

    /// Input that comes before the portal's `Activated` was seen waits a
    /// little for it, so the first moves of a capture are not lost. Not what
    /// still comes by the one before ([`Late`]).
    fn await_activation(&mut self) -> Result<(), String> {
        let waiting = self.active.as_ref().is_some_and(|a| {
            !a.engine.is_remote()
                && a.reached.is_none()
                && a.late.as_ref().is_none_or(|l| Instant::now() >= l.until)
                && a.refused.is_none_or(|t| t.elapsed() >= ACTIVATION_WAIT)
        });
        if !waiting {
            return Ok(());
        }
        self.stats.early += 1;
        let deadline = Instant::now() + ACTIVATION_WAIT;
        while (self.active.as_ref()).is_some_and(|a| !a.engine.is_remote() && a.reached.is_none()) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match self.portal.next_signal(left)? {
                Some(s) => self.signal(s)?,
                None => break,
            }
        }
        Ok(())
    }

    /// Whether the barriers are down, with nothing of a capture still to
    /// come.
    fn down(&self) -> bool {
        self.active.as_ref().is_none_or(|a| {
            !a.enabled
                && !a.engine.is_remote()
                && a.reached.is_none()
                && a.kept.is_none()
                && a.push.is_none()
                && a.clicked.until.is_none()
                && a.late.as_ref().is_none_or(|l| Instant::now() >= l.until)
        })
    }

    /// Input came with the barriers down: the desktop has them up and
    /// captures, though it was told not to, and tells nothing of it. Where
    /// taking them down failed (the KDE portal leaves them up at `Disable`,
    /// see [`Portal::take_down`]) the mouse and the keyboard were caught
    /// there for good. The input is let go of and the barriers are taken
    /// down once more, at most every [`CAUGHT_EVERY`]: what a capture that
    /// just stopped still sends is not that.
    fn caught(&mut self) {
        if !self.caught.due(Instant::now()) {
            return;
        }
        log!("input was captured with the barriers down: let go of, and they are taken down again");
        if let Err(e) = self.portal.release(None, None) {
            log!("letting go of the input: {e}");
        }
        if let Err(e) = self.portal.take_down() {
            log!("disabling the input capture: {e}");
        }
    }

    fn ei_event(&mut self, ev: EiEvent) -> Result<(), String> {
        let input = matches!(
            ev,
            EiEvent::PointerMotion(_)
                | EiEvent::Button(_)
                | EiEvent::ScrollDelta(_)
                | EiEvent::ScrollDiscrete(_)
                | EiEvent::KeyboardKey(_)
        );
        if let EiEvent::Button(b) = &ev
            && let Some(a) = &mut self.active
            && let Some(button) = proto_button(b.button)
            && (a.clicked).takes(button, b.state == ei::button::ButtonState::Press)
        {
            if a.clicked.left.is_empty() && a.clicked.until.is_some() {
                self.flush();
            }
            return Ok(());
        }
        if input && self.down() {
            self.caught();
        }
        if input
            && (self.active.as_ref()).is_none_or(|a| a.clicked.until.is_none() && a.kept.is_none())
        {
            self.await_activation()?;
        }
        match ev {
            EiEvent::SeatAdded(s) => {
                s.seat.bind_capabilities(
                    DeviceCapability::Pointer
                        | DeviceCapability::PointerAbsolute
                        | DeviceCapability::Button
                        | DeviceCapability::Scroll
                        | DeviceCapability::Keyboard,
                );
            }
            EiEvent::DeviceAdded(d) => {
                let dev = &d.device;
                let caps: Vec<&str> = [
                    (DeviceCapability::Pointer, "pointer"),
                    (DeviceCapability::PointerAbsolute, "absolute"),
                    (DeviceCapability::Button, "button"),
                    (DeviceCapability::Scroll, "scroll"),
                    (DeviceCapability::Keyboard, "keyboard"),
                ]
                .into_iter()
                .filter(|(c, _)| dev.has_capability(*c))
                .map(|(_, n)| n)
                .collect();
                log!(
                    "libei device \"{}\" [{}]",
                    dev.name().unwrap_or("?"),
                    caps.join(" ")
                );
            }
            EiEvent::Disconnected(d) => {
                return Err(format!(
                    "libei disconnected: {:?}{}",
                    d.reason,
                    d.explanation.map(|e| format!(" ({e})")).unwrap_or_default()
                ));
            }
            EiEvent::DeviceStopEmulating(e) => {
                if e.device.has_capability(DeviceCapability::Pointer) {
                    self.put_in_late();
                }
            }
            EiEvent::PointerMotion(m) => {
                if let Some(a) = &mut self.active {
                    if let Some(l) = &mut a.late {
                        l.by.0 += m.dx;
                        l.by.1 += m.dy;
                    }
                    if a.clicked.until.is_some() || a.kept.is_some() {
                        a.slid.0 += m.dx;
                        a.slid.1 += m.dy;
                    }
                    if let Some(at) = a.pushed {
                        if at.elapsed() >= PUSH_WAIT {
                            a.pushed = None;
                        } else if m.dx.abs().max(m.dy.abs()) >= PUSH_LEAST {
                            return Ok(());
                        }
                    }
                    let (dx, dy) = a.moves.take(m.dx, m.dy, 1.0 / SUBPIXELS as f32);
                    if dx != 0 || dy != 0 {
                        self.stats.moves += 1;
                        a.engine.on_fine_motion(dx, dy, &mut self.out);
                    }
                }
            }
            EiEvent::Button(b) => {
                if let Some(a) = &mut self.active
                    && let Some(button) = proto_button(b.button)
                {
                    self.stats.buttons += 1;
                    let down = b.state == ei::button::ButtonState::Press;
                    a.engine.on_button(button, down, &mut self.out);
                }
            }
            EiEvent::ScrollDiscrete(s) => {
                if let Some(a) = &mut self.active {
                    a.frame_discrete = true;
                    let (dx, dy) = proto_wheel(s.discrete_dx, s.discrete_dy);
                    a.engine.on_wheel(dx, dy, &mut self.out);
                }
            }
            EiEvent::ScrollDelta(s) => {
                if let Some(a) = &mut self.active {
                    a.frame_scroll.0 += s.dx;
                    a.frame_scroll.1 += s.dy;
                }
            }
            EiEvent::Frame(_) => {
                if let Some(a) = &mut self.active {
                    let (sx, sy) = std::mem::take(&mut a.frame_scroll);
                    if !std::mem::take(&mut a.frame_discrete) && (sx != 0.0 || sy != 0.0) {
                        let notch = SCROLL_PER_NOTCH / WHEEL_NOTCH as f32;
                        let (dx, dy) = a.scroll.take(sx, sy, notch);
                        let (dx, dy) = proto_wheel(dx, dy);
                        if dx != 0 || dy != 0 {
                            a.engine.on_wheel(dx, dy, &mut self.out);
                        }
                    }
                }
            }
            EiEvent::KeyboardModifiers(m) => {
                if let Some(a) = &mut self.active {
                    let mods = mods_of_xkb(m.depressed);
                    if a.engine.is_remote() {
                        a.engine.sync_mods(mods);
                    } else {
                        a.mods = Some(mods);
                        if let Some(r) = a.reached.take() {
                            self.enter(r);
                        }
                    }
                }
            }
            EiEvent::KeyboardKey(k) => {
                if let Some(a) = &mut self.active {
                    self.stats.keys += 1;
                    let down = k.state == ei::keyboard::KeyState::Press;
                    // libei keys are evdev codes, which `Msg::Key` carries as is.
                    let remote = a.engine.is_remote();
                    let taken = a.engine.on_evdev_key(k.key, down, &mut self.out);
                    if remote && remote_desktop::on_kwin() {
                        a.went_up.key(k.key, down, taken);
                    }
                    let waits = a.clicked.until.is_some() || a.kept.is_some();
                    if waits && typed_to_no_one(k.key, down, taken) && !a.typed.contains(&k.key) {
                        a.typed.push(k.key);
                    }
                }
            }
            _ => {}
        }
        self.flush();
        Ok(())
    }

    fn log_stats(&mut self) {
        if self.stats_at.elapsed() < STATS_EVERY {
            return;
        }
        let s = std::mem::take(&mut self.stats);
        if (s.moves | s.keys | s.buttons) != 0 && proto::status::verbose() {
            log!(
                "captured: {} moves, {} keys, {} buttons, {} before activation",
                s.moves,
                s.keys,
                s.buttons,
                s.early
            );
        }
        self.stats_at = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_comes_back_waits_for_its_click_and_for_no_other() {
        let mut c = Clicked::default();
        let now = Instant::now();
        assert!(!c.takes(1, true) && !c.waits(now));
        c.wait(1 << 1 | 1 << 2, now + CLICK_WAIT);
        assert!(!c.takes(1, false), "the user lets go before it");
        assert!(c.takes(1, true) && c.takes(1, false) && c.takes(2, true));
        assert!(!c.takes(1, true), "the user's");
        assert!(c.waits(now) && !c.waits(now + CLICK_WAIT));
        assert_eq!(c.seen, None);
        assert!(c.takes(2, false) && !c.waits(now));
        assert_eq!(c.seen, Some(now), "the capture may go on for the drag");
        c.wait(1 << 1, now + CLICK_WAIT);
        assert_eq!(c.seen, None);
        c.give_up();
        assert_eq!(c.seen, None, "not seen: the button may be down still");
        let start = Out::SinkStart {
            id: 7,
            names: Vec::new(),
            buttons: 2,
        };
        assert_eq!(comes_back(&[Out::SinkUp(1), start]), Some(2));
        assert_eq!(comes_back(&[Out::SinkUp(1)]), None);
    }

    #[test]
    fn a_key_pressed_while_the_capture_goes_on_is_typed_after_it_unless_the_desktop_has_it() {
        const KEY_A: u32 = 30;
        assert!(typed_to_no_one(KEY_A, true, false));
        assert!(!typed_to_no_one(KEY_A, false, false), "its going up");
        assert!(!typed_to_no_one(KEY_A, true, true), "the engine's");
        // Escape, Ctrl, Shift, Alt, Meta, and the locks.
        for code in [1, 29, 42, 54, 56, 97, 100, 125, 126, 58, 69, 70] {
            assert!(!typed_to_no_one(code, true, false), "{code}");
        }
    }

    #[test]
    fn the_cursor_goes_where_the_pointer_went_while_the_capture_went_on() {
        let zone = |left| Rect {
            left,
            top: 0,
            right: left + 1920,
            bottom: 1080,
        };
        let zones = [zone(0), zone(1920)];
        assert_eq!(slid_to((1917, 500), (0.0, 0.0), &zones), (1917, 500));
        assert_eq!(slid_to((1917, 500), (-40.4, 12.6), &zones), (1877, 513));
        assert_eq!(slid_to((1917, 500), (10.0, 0.0), &zones), (1927, 500));
        // Not off the monitors.
        assert_eq!(slid_to((3837, 500), (10.0, -900.0), &zones), (3839, 0));
        assert_eq!(slid_to((2, 1075), (-10.0, 30.0), &zones[..1]), (0, 1079));
        assert_eq!(slid_to((5000, 500), (1.0, 1.0), &zones), (5000, 500));
    }

    #[test]
    fn late_moves_take_the_cursor_on_but_not_onto_a_border() {
        let zones = [
            Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            Rect {
                left: 1920,
                top: 0,
                right: 3840,
                bottom: 1080,
            },
        ];
        let at = (1917, 500);
        assert_eq!(late_by(at, (-9.0, 2.0), &zones[..1]), (-9, 2));
        assert_eq!(late_by(at, (-0.4, 0.4), &zones[..1]), (0, 0));
        // Back toward the client that it came from: it stays where it is.
        assert_eq!(late_by(at, (40.0, 7.0), &zones[..1]), (0, 7));
        // Further than the monitor goes: short of the other border.
        assert_eq!(late_by(at, (-5000.0, 900.0), &zones[..1]), (-1915, 577));
        // From one that was put right at a border, no nearer to it.
        assert_eq!(late_by((1919, 500), (3.0, 0.0), &zones[..1]), (0, 0));
        // To the monitor beside.
        assert_eq!(late_by(at, (40.0, 0.0), &zones), (40, 0));
        assert_eq!(late_by((5000, 500), (-3.0, 0.0), &zones), (0, 0));
    }

    #[test]
    fn the_barriers_are_up_only_where_the_cursor_may_cross_them() {
        let of = |cross| Crossing {
            cross,
            next_screen: None,
        };
        let held = |keys: &str| of(Cross::Held(keys.parse().unwrap()));
        assert!(edges_open(of(Cross::Free), true));
        assert!(!edges_open(of(Cross::HotkeyOnly), false));
        assert!(edges_open(held("ctrl"), false));
        assert!(!edges_open(held("ctrl"), true));
        // Only modifiers are told.
        assert!(!edges_open(held("ctrl+space"), false));
    }

    #[test]
    fn the_pointer_is_pushed_out_from_wherever_it_is() {
        let desk = Rect {
            left: -1920,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let of = |side, tried| push_steps(side, desk, tried);
        assert_eq!(of(Side::Right, 0), Some(vec![(7680, 0)]));
        assert_eq!(of(Side::Right, 1), Some(vec![(0, 2160), (7680, 0)]));
        assert_eq!(of(Side::Right, 2), Some(vec![(0, -2160), (7680, 0)]));
        assert_eq!(of(Side::Right, 3), None);
        assert_eq!(of(Side::Top, 0), Some(vec![(0, -2160)]));
        assert_eq!(of(Side::Left, 0), Some(vec![(-7680, 0)]));
        assert_eq!(of(Side::Bottom, 1), Some(vec![(7680, 0), (0, 2160)]));
    }

    #[test]
    fn keys_that_went_up_during_a_capture_and_were_down_before_it_are_kept_for_its_end() {
        let mut w = WentUp::default();
        // Pressed on a client and let go of there: the client's.
        w.key(30, true, true);
        w.key(30, false, true);
        assert!(w.0.is_empty());
        // Down before the capture: its going up is all the capture gets.
        w.key(29, false, false);
        w.key(42, false, false);
        assert_eq!(w.0, [29, 42]);
        // Pressed again meanwhile, it is down here as the desktop has it.
        w.key(29, true, true);
        assert_eq!(w.0, [42]);
        w.key(29, false, true);
        assert_eq!(w.0, [42]);
        // Told twice, it is let go of once.
        w.key(42, false, false);
        assert_eq!(w.0, [42]);
        // Not a key that does something when it is pressed once more.
        w.key(125, false, false);
        w.key(31, false, false);
        assert_eq!(w.0, [42]);
        w.give_back();
        assert!(w.0.is_empty());
    }

    #[test]
    fn the_modifiers_are_read_from_the_xkb_mask() {
        assert_eq!(mods_of_xkb(0), Mods::NONE);
        // Caps Lock and Num Lock count for nothing.
        assert_eq!(mods_of_xkb(0x02 | 0x10), Mods::NONE);
        assert_eq!(
            mods_of_xkb(0x01 | 0x04 | 0x08 | 0x40),
            Mods::SHIFT
                .with(Mods::CTRL)
                .with(Mods::ALT)
                .with(Mods::META)
        );
    }

    #[test]
    fn a_drag_told_as_over_late_leaves_the_buttons_of_a_newer_one() {
        let mut s = Sunk::default();
        s.start(1, 0b10);
        assert_eq!(s.over(1), 0b10);
        s.start(2, 0b10);
        assert_eq!(s.over(1), 0);
        assert_eq!(s.over(2), 0b10);
        assert_eq!(s.over(2), 0);
    }

    #[test]
    fn a_closed_session_is_held_and_another_failure_is_not() {
        assert!(matches!(
            failure(portal::CLOSED.into()),
            ServerError::CaptureHeld(_)
        ));
        // A step that shows no dialog timing out is not the user's doing.
        for why in ["libei: broken pipe", "no answer from the portal"] {
            assert!(matches!(failure(why.into()), ServerError::Capture(_)));
        }
    }

    /// A portal session that is over from the start, or one that starts
    /// captures.
    struct FakeSession {
        over: bool,
    }

    struct Started;

    impl Capture for Started {
        fn stop(self: Box<Self>) {}
    }

    impl Opened for FakeSession {
        fn failed(&mut self) -> Option<String> {
            self.over.then(|| "libei disconnected".into())
        }

        fn start_capture(&self, _: CaptureParams) -> Result<Box<dyn Capture>, ServerError> {
            Ok(Box::new(Started))
        }
    }

    fn params(events: &Sender<Event>) -> CaptureParams {
        let plan = layout::Plan::new(vec![crate::Placement::unnamed(Side::Right)]).unwrap();
        let live = Arc::new(layout::Live::new(plan.len()));
        CaptureParams {
            engine: Engine::new(layout::Shared {
                plan: Arc::new(plan),
                live,
            }),
            motion: MotionOut::start(Arc::default(), Arc::default()).unwrap(),
            events: events.clone(),
            sink: SinkSlot::default(),
            end: CaptureEnd {
                run: 1,
                events: events.clone(),
                why: None,
            },
            may_ask: false,
            drag: crate::drag::DragState::new(),
        }
    }

    fn answered(rx: &Receiver<Event>) {
        loop {
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                Event::CaptureAnswered => return,
                Event::CaptureEnded(..) => {}
                _ => panic!("another event"),
            }
        }
    }

    /// What a dialog, or a try before one, comes to.
    #[derive(Clone, Copy)]
    enum Comes {
        /// Fails before the dialog.
        NoBus,
        /// The dialog, then this failure.
        Fails(&'static str),
        /// The dialog, then a session that ends as soon as it is used.
        Dies,
    }

    /// Does as the hub does after a session ended, on a clock of its own, for
    /// a day with no client connecting, then once as one connects. Returns
    /// how often it was opened, and how often with a dialog, before that and
    /// in all.
    fn a_day_of(comes: Comes) -> [(u32, u32); 2] {
        use std::sync::atomic::{AtomicU32, Ordering};
        let (tries, dialogs) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
        let (t, d) = (tries.clone(), dialogs.clone());
        let s = Sessions::new(
            FakeSession { over: true },
            Arc::new(move |attempt: Arc<Attempt>| {
                t.fetch_add(1, Ordering::AcqRel);
                if let Comes::NoBus = comes {
                    return Err(ServerError::Capture("session bus: gone".into()));
                }
                attempt.asking();
                d.fetch_add(1, Ordering::AcqRel);
                match comes {
                    Comes::Fails(why) => Err(ServerError::Capture(why.into())),
                    _ => Ok(FakeSession { over: true }),
                }
            }),
        );
        let (tx, rx) = mpsc::channel();
        let mut now = Instant::now();
        let mut r = crate::Recovery::default();
        r.started(now);
        r.failed(&ServerError::Capture("libei disconnected".into()), now);
        let run = |r: &mut crate::Recovery, now: &mut Instant| {
            let end = *now + Duration::from_secs(24 * 3600);
            while let Some(t) = r.next.filter(|t| *t < end) {
                *now = t.max(*now);
                let mut p = params(&tx);
                p.may_ask = std::mem::take(&mut r.may_ask);
                let why = s.start_capture(p).err().expect("no session holds");
                let opening = matches!(&why, ServerError::CaptureHeld(w) if w == CAPTURE_ASKING);
                r.failed(&why, *now);
                if opening {
                    answered(&rx);
                    r.answered(*now);
                }
            }
            *now = end;
            (
                tries.load(Ordering::Acquire),
                dialogs.load(Ordering::Acquire),
            )
        };
        let alone = run(&mut r, &mut now);
        r.joined(now);
        [alone, run(&mut r, &mut now)]
    }

    #[test]
    fn the_dialog_comes_back_at_most_once_until_a_client_connects() {
        for why in [
            "Start: cancelled by the user",
            "Start: the portal ended the request (2)",
            "no answer from the portal",
            "the session was granted capabilities 0x2, keyboard and pointer are needed",
            "ConnectToEIS: org.freedesktop.DBus.Error.Failed: no",
            "libei handshake: broken pipe",
        ] {
            assert_eq!(a_day_of(Comes::Fails(why)), [(1, 1), (2, 2)], "{why}");
        }
        assert_eq!(a_day_of(Comes::Dies), [(1, 1), (2, 2)]);
    }

    #[test]
    fn a_client_that_connects_after_an_unanswered_dialog_gets_another() {
        let dialogs = Arc::new(Mutex::new(0));
        let shown = dialogs.clone();
        let s = Sessions::new(
            FakeSession { over: true },
            Arc::new(move |attempt: Arc<Attempt>| {
                attempt.asking();
                *crate::lock(&shown) += 1;
                Err(ServerError::Capture("no answer from the portal".into()))
            }),
        );
        let (tx, rx) = mpsc::channel();
        assert!(s.start_capture(params(&tx)).is_err());
        // No client is there to start a capture for as it fails.
        answered(&rx);
        assert_eq!(*crate::lock(&dialogs), 1);
        let mut p = params(&tx);
        p.may_ask = true;
        assert!(matches!(
            s.start_capture(p),
            Err(ServerError::CaptureHeld(why)) if why == CAPTURE_ASKING
        ));
        answered(&rx);
        assert_eq!(*crate::lock(&dialogs), 2);
    }

    #[test]
    fn the_first_dialog_is_called_off_on_a_quit() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let quit = AtomicBool::new(false);
        let asked = open_unless(
            || quit.load(Ordering::Acquire),
            |attempt| {
                quit.store(true, Ordering::Release);
                let end = Instant::now() + Duration::from_secs(5);
                while !attempt.cancelled() {
                    assert!(Instant::now() < end, "not called off");
                    thread::sleep(Duration::from_millis(5));
                }
                Err::<(), _>(ServerError::Capture("called off".into()))
            },
        );
        assert!(asked.is_none());
        assert!(matches!(open_unless(|| false, |_| Ok(7)), Some(Ok(7))));
        assert!(matches!(
            open_unless(|| false, |_| Err::<(), _>(ServerError::Unsupported)),
            Some(Err(ServerError::Unsupported))
        ));
    }

    #[test]
    fn no_session_is_opened_while_the_ports_cannot_be_had() {
        let status = Status::new();
        // Nothing binds a link-local address without its interface, whatever
        // the system's settings (`ip_nonlocal_bind`).
        let none = "[fe80::1]:0".parse().unwrap();
        let mut asked = false;
        let r = open_first(none, &status, |_| {
            asked = true;
            Ok(())
        });
        assert!(r.is_err());
        assert!(!asked, "a session was opened for a server that cannot run");
    }

    /// A port nothing gets that asks the system for any port: the `n`th, by
    /// this process, of those outside `any`, the range the system gives out
    /// for a bind to port 0 and for a connection (all of them when that
    /// leaves too few).
    fn port_of_its_own(any: (u16, u16), n: u16) -> u16 {
        let (first, count) = [
            (1024, any.0.saturating_sub(1025)),
            (any.1, u16::MAX - any.1),
        ]
        .into_iter()
        .map(|(before, count)| (u32::from(before) + 1, u32::from(count)))
        .max_by_key(|r| r.1)
        .filter(|r| r.1 >= 1000)
        .unwrap_or((1025, 64510));
        let nth = std::process::id()
            .wrapping_mul(7919)
            .wrapping_add(u32::from(n) * 101);
        (first + nth % count) as u16
    }

    #[test]
    fn a_port_of_its_own_is_one_the_system_gives_to_nobody() {
        for n in 0..2000 {
            let p = port_of_its_own((32768, 60999), n);
            assert!((1025..32768).contains(&p), "{p}");
            let p = port_of_its_own((1024, 49151), n);
            assert!(p > 49151, "{p}");
            assert!(port_of_its_own((1024, 65535), n) > 1024);
        }
        let near = |n| port_of_its_own((32768, 60999), n);
        assert_ne!(near(0), near(1));
    }

    #[test]
    fn a_client_is_refused_while_the_first_session_is_opened() {
        let status = Status::new();
        // Whatever binds port 0 while the ports are let go of here (most
        // tests do, on this address or on all of them) would take the
        // client, as would the client itself, connecting from the port it
        // connects to: so a port the system does not give out.
        let any = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
            .ok()
            .and_then(|s| {
                let mut ends = s.split_whitespace().map(str::parse);
                Some((ends.next()?.ok()?, ends.next()?.ok()?))
            })
            .unwrap_or((32768, 60999));
        // Something else may have it, or its UDP port, or take either.
        let (addr, r) = (0..20)
            .find_map(|n| {
                let addr = SocketAddr::from(([127, 0, 0, 1], port_of_its_own(any, n)));
                let free = std::net::TcpListener::bind(addr).ok()?;
                let udp = std::net::UdpSocket::bind(addr);
                drop((free, udp.ok()?));
                let r = open_first(addr, &status, |_| {
                    Ok(std::net::TcpStream::connect(addr).map(|_| ()))
                });
                let taken = matches!(&r, Err(ServerError::Port { source, .. })
                    if source.kind() == std::io::ErrorKind::AddrInUse);
                // Something else listened there for a moment: with the ports of
                // the server held, each of them would take the client.
                let taken = taken || matches!(&r, Ok(Some(Ok(()))));
                (!taken).then_some((addr, r))
            })
            .expect("a port nothing else has");
        let refused = r.unwrap().unwrap().unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
        // And the ports are there to be bound after it.
        assert!(crate::bind_ports(addr, &status).unwrap().is_some());
    }

    #[test]
    fn a_session_that_fails_before_the_dialog_is_tried_again_on_its_own() {
        let [alone, joined] = a_day_of(Comes::NoBus);
        assert_eq!(alone, (crate::CAPTURE_RETRY.len() as u32, 0));
        assert_eq!(joined, (alone.0 + 1, 0));
    }

    #[test]
    fn a_session_that_ended_is_opened_again_for_the_next_capture() {
        let (tx, rx) = mpsc::channel();
        let s = Sessions::new(
            FakeSession { over: true },
            Arc::new(|_| Ok(FakeSession { over: false })),
        );
        // The hub is not kept waiting while the desktop asks.
        assert!(matches!(
            s.start_capture(params(&tx)),
            Err(ServerError::CaptureHeld(_))
        ));
        answered(&rx);
        assert!(s.start_capture(params(&tx)).is_ok());
    }

    #[test]
    fn a_dialog_still_up_as_the_server_ends_is_called_off() {
        let (tx, _rx) = mpsc::channel();
        let (up, seen) = mpsc::channel();
        let up = Mutex::new(up);
        let s = Sessions::new(
            FakeSession { over: true },
            Arc::new(move |attempt: Arc<Attempt>| {
                crate::lock(&up).send(attempt.clone()).unwrap();
                let end = Instant::now() + Duration::from_secs(5);
                while !attempt.cancelled() && Instant::now() < end {
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(FakeSession { over: false })
            }),
        );
        assert!(s.start_capture(params(&tx)).is_err());
        let attempt = seen.recv().unwrap();
        assert!(!attempt.cancelled());
        drop(s);
        assert!(attempt.cancelled());
    }

    /// With the barriers left up by a desktop, the input it captures comes
    /// for as long as the cursor is pushed against one: it is let go of once
    /// a second at most, and not for what a capture that just stopped still
    /// sends.
    #[test]
    fn caught_input_is_let_go_of_once_a_second_and_not_right_after_a_stop() {
        let t = Instant::now();
        let mut c = Caught::default();
        assert!(c.due(t));
        assert!(!c.due(t + CAUGHT_EVERY / 2));
        assert!(!c.due(t + CAUGHT_EVERY - Duration::from_millis(1)));
        assert!(c.due(t + CAUGHT_EVERY));
        assert!(!c.due(t + CAUGHT_EVERY + Duration::from_millis(10)));
        let stop = t + CAUGHT_EVERY * 5;
        c.stopped(stop);
        assert!(!c.due(stop + Duration::from_millis(300)));
        assert!(c.due(stop + CAUGHT_EVERY));
    }

    #[test]
    fn evdev_buttons_map_to_protocol_buttons() {
        assert_eq!(proto_button(BTN_LEFT), Some(BUTTON_LEFT));
        assert_eq!(proto_button(BTN_RIGHT), Some(BUTTON_RIGHT));
        assert_eq!(proto_button(BTN_MIDDLE), Some(BUTTON_MIDDLE));
        assert_eq!(proto_button(BTN_SIDE), Some(BUTTON_BACK));
        assert_eq!(proto_button(BTN_EXTRA), Some(BUTTON_FORWARD));
        assert_eq!(proto_button(0x115), None);
    }

    #[test]
    fn held_buttons_are_read_off_their_bits() {
        assert_eq!(held(0).count(), 0);
        let b: Vec<u8> = held((1 << BUTTON_LEFT) | (1 << BUTTON_FORWARD)).collect();
        assert_eq!(b, [BUTTON_LEFT, BUTTON_FORWARD]);
        assert_eq!(held(1 << 31).collect::<Vec<_>>(), [31]);
    }

    #[test]
    fn wheel_down_in_libei_is_negative_in_the_protocol() {
        assert_eq!(proto_wheel(0, 120), (0, -120));
        assert_eq!(proto_wheel(-120, -240), (-120, 240));
    }

    #[test]
    fn fractions_add_up_to_whole_units() {
        let mut a = Accum::default();
        assert_eq!(a.take(0.4, -0.4, 1.0), (0, 0));
        assert_eq!(a.take(0.4, -0.4, 1.0), (0, 0));
        assert_eq!(a.take(0.4, -0.4, 1.0), (1, -1));
        assert_eq!(a.take(2.5, 0.0, 1.0), (2, 0));
        // 10 smooth units are one notch of 120.
        let mut s = Accum::default();
        let per = SCROLL_PER_NOTCH / WHEEL_NOTCH as f32;
        assert_eq!(s.take(0.0, 10.0, per), (0, 120));
        assert_eq!(s.take(0.0, -5.0, per), (0, -60));
    }

    #[test]
    fn a_portal_that_hangs_does_not_hold_up_the_hub() {
        let (tx, rx) = mpsc::channel();
        let wake = Arc::new(Wake::new().unwrap());
        let capture = || {
            Box::new(LinuxCapture::new(Cmds {
                tx: tx.clone(),
                wake: wake.clone(),
            }))
        };
        let (done, ended) = mpsc::channel();
        // Nobody takes the command.
        let c = capture();
        c.ask_to_stop();
        assert!(!c.stopped());
        let hung = capture();
        drop(tx);
        thread::scope(|s| {
            s.spawn(|| {
                hung.stop();
                done.send(()).unwrap();
            });
            let r = ended.recv_timeout(STOP_WAIT * 5);
            // Asked once, however often it is looked at.
            let asked: Vec<Cmd> = rx.try_iter().collect();
            assert_eq!((r, asked.len()), (Ok(()), 2));
            assert!(c.stopped());
            for cmd in asked {
                if let Cmd::Stop(reply) = cmd {
                    // Nobody waits for that of the first any more.
                    let _ = reply.send(());
                }
            }
        });
        c.stop();
    }

    /// While the capture thread is in a call of the portal, and gets to the
    /// start only after the hub gave up on it.
    #[test]
    fn a_start_the_portal_holds_up_is_given_up_on_and_belongs_to_nobody() {
        let (tx, rx) = mpsc::channel();
        let wake = Arc::new(Wake::new().unwrap());
        let b = Backend {
            cmds: Some(Cmds { tx, wake }),
            thread: None,
            clipboard: None,
            refresh: Arc::default(),
        };
        let (events, _ended) = mpsc::channel();
        let (done, started) = mpsc::channel();
        thread::scope(|s| {
            s.spawn(move || {
                let r = b.start_capture(params(&events)).map(|_| ());
                done.send(r).unwrap();
            });
            let r = started.recv_timeout(START_WAIT * 5);
            let Ok(Cmd::Start(_p, reply)) = rx.try_recv() else {
                panic!("not asked to start");
            };
            assert!(matches!(r, Ok(Err(ServerError::Capture(_)))), "{r:?}");
            assert!(!reply.wanted());
            assert!(!reply.give(Ok(())));
        });
    }

    #[test]
    fn a_start_is_the_hubs_or_nobodys_however_close_the_limit() {
        const LIMIT: Duration = Duration::from_millis(1);
        let mut kept = 0;
        for i in 0..400 {
            let (reply, starting) = Reply::new();
            let t = thread::spawn(move || {
                thread::sleep(LIMIT * 2 * i / 400);
                reply.give(Ok(()))
            });
            let got = starting.wait(LIMIT).is_ok();
            assert_eq!(got, t.join().unwrap());
            kept += u32::from(got);
        }
        assert!(kept > 0);
        let (reply, starting) = Reply::new();
        drop(reply);
        assert!(starting.wait(START_WAIT).is_err());
    }

    #[test]
    fn a_capture_that_stops_is_waited_for_no_longer() {
        let (tx, rx) = mpsc::channel();
        let wake = Arc::new(Wake::new().unwrap());
        let c = Box::new(LinuxCapture::new(Cmds { tx, wake }));
        assert!(!c.stopped());
        let Ok(Cmd::Stop(reply)) = rx.try_recv() else {
            panic!("not asked to stop");
        };
        reply.send(()).unwrap();
        assert!(c.stopped());
        let begun = Instant::now();
        c.stop();
        assert!(begun.elapsed() < STOP_WAIT / 2);
    }
}
