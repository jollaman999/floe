//! One RemoteDesktop portal session with the keyboard and the pointer
//! (GNOME, KDE Plasma), for what the server puts in on its own desktop:
//! Escape to end KWin's drag of files that crossed to a client
//! (`drag_escape`), the button press that starts a drag of files that came
//! over from a client (`sink`, see `dnd::sink_wayland`), and the push against
//! an edge that starts a capture for the hotkey (`linux`).
//!
//! It is opened once, on a thread of its own, right after the input
//! capture's session ([`open`]), so its dialog comes next to the input
//! capture's: opening it at the first drag would put the dialog up while
//! the cursor is on a client. `persist_mode` 2, with the restore token kept
//! in `remote-desktop-token`: the desktop asks once. Refused or
//! unavailable: logged once, and drags go on as before (no Escape after a
//! drag to a client, no drop of a client's files here).
//!
//! A session that ends later (the portal closes it, a call fails, the bus
//! goes) is opened again the next time it is needed: a client reports a
//! file drag at its border ([`need`]), a drag comes here, an Escape is due,
//! or the call that failed was one. The desktop's dialog comes back that way
//! at most once until a client connects or a session has run for a while,
//! and never after the user refused (see [`Retry`]).
//!
//! They go in through `NotifyKeyboardKeycode`, `NotifyPointerButton` and
//! `NotifyPointerMotion`, in the order asked for.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use proto::bus::{Connection, Messages};
use proto::{BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT};
use zbus::connection::Builder;
use zbus::{Message, OwnedObjectPath, Variant};

use crate::portal::{
    self, Attempt, CALL_WAIT, DIALOG_WAIT, Dict, PERSIST_UNTIL_REVOKED, PORTAL, PORTAL_PATH,
    REQUEST,
};
use crate::{CAPTURE_ASK, CAPTURE_ASK_MAX, CAPTURE_RETRY, CAPTURE_STEADY};

const REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
const SESSION: &str = "org.freedesktop.portal.Session";
const DEVICE_KEYBOARD: u32 = 1;
const DEVICE_POINTER: u32 = 2;
/// The evdev code of Escape (`KEY_ESC`).
const KEY_ESC: i32 = 1;
/// An Escape asked for longer ago than this is dropped: the drag it was
/// for may be gone, and the key would reach the focused program.
const STALE: Duration = Duration::from_millis(500);
const TOKEN_FILE: &str = "remote-desktop-token";

/// How long a call of the portal may take: the usual limit on D-Bus.
const METHOD_WAIT: Duration = Duration::from_secs(25);
/// How long [`button`] waits to hear how it went.
const BUTTON_WAIT: Duration = Duration::from_secs(1);
/// How long a drag that comes here waits for a session that is being opened
/// again; with the saved permission that takes no dialog.
const REOPEN_WAIT: Duration = Duration::from_millis(500);
const CLOSED: &str = "the portal closed the remote desktop session";

/// What the session thread is asked to do, or told.
enum Req {
    /// Escape, asked for at that time.
    Escape(Instant),
    /// Presses and lets go of the key with this evdev code, asked for then.
    Tap(Instant, i32),
    /// A mouse button, by evdev code. `told` hears how it went.
    Button {
        code: u32,
        down: bool,
        told: Option<Told>,
    },
    /// The pointer by these steps, asked for at that time.
    Push(Instant, Vec<(i32, i32)>),
    /// The pointer by that much, if it goes by that time.
    Nudge(Instant, (i32, i32)),
    /// The session will be needed: see [`need`].
    Need,
    /// See [`may_ask`].
    MayAsk,
    /// Session number `0` ended, for this reason.
    Over(u64, String),
}

/// Who waits for a button, until then: a press is not put in after that.
struct Told {
    until: Instant,
    tx: SyncSender<Result<(), String>>,
}

/// What the session can put in, shared with who asks for it.
struct Shared {
    /// See [`Grant`].
    granted: AtomicU8,
    /// Told when `granted` changes (see [`on_answer`]).
    answered: Mutex<Option<Box<dyn Fn() + Send>>>,
}

/// The thread that holds the session, once started.
static WORKER: OnceLock<Handle> = OnceLock::new();
static SHARED: Shared = Shared::new();

const OPENING: u8 = 0;
const OFF: u8 = 1;
/// Added to `OFF`: the bits of what was granted.
const KEYBOARD: u8 = 2;
const POINTER: u8 = 4;
/// Added to those: the session ended and is opened again when needed.
const ENDED: u8 = 8;
/// Being opened again.
const REOPENING: u8 = 16;

/// Whether the session can put in a kind of input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Grant {
    /// Not opened, or its dialog is still up.
    Pending,
    Yes,
    /// It could, but the session ended: it is opened again when needed.
    Ended,
    /// Refused, not granted, or the session failed.
    No,
}

/// Opens the session the first time in this process, which may show the
/// desktop's dialog. Returns at once.
pub(crate) fn open() {
    WORKER.get_or_init(|| Handle::start(&SHARED, open_portal));
}

/// Calls `f` whenever what the session can put in changes: the dialog was
/// answered, or the session ended. In place of what was given before.
pub(crate) fn on_answer(f: Box<dyn Fn() + Send>) {
    *crate::lock(&SHARED.answered) = Some(f);
}

/// Whether mouse buttons can be put in.
pub(crate) fn pointer() -> Grant {
    SHARED.grant(POINTER)
}

/// [`pointer`] for a drag that comes here now: a session that ended is
/// opened again, and one being opened again is waited for up to
/// [`REOPEN_WAIT`].
pub(crate) fn pointer_now() -> Grant {
    WORKER.get().map_or_else(pointer, Handle::pointer_now)
}

/// The session may be needed soon: opened again, if it ended. Returns at
/// once.
pub(crate) fn need() {
    if let Some(w) = WORKER.get() {
        w.need();
    }
}

/// A client of the layout connected, or an input capture ran for a while
/// (`CaptureParams::may_ask`): the desktop may ask the user again, unless
/// that is too soon (see [`Retry::allow`]).
pub(crate) fn may_ask() {
    #[cfg(test)]
    crate::lock(&MAY_ASKS).push(thread::current().id());
    if let Some(w) = WORKER.get() {
        w.send(Req::MayAsk);
    }
}

/// The threads that called [`may_ask`].
#[cfg(test)]
pub(crate) static MAY_ASKS: Mutex<Vec<thread::ThreadId>> = Mutex::new(Vec::new());

/// Presses and lets go of Escape, unless more than [`STALE`] passed since
/// `at` by the time it goes. Does nothing without the keyboard.
pub(crate) fn escape(at: Instant) {
    if let Some(w) = WORKER.get() {
        w.send(Req::Escape(at));
    }
}

/// Presses and lets go of the key with the evdev `code`, unless more than
/// [`STALE`] passed since `at` by the time it goes. Does nothing without the
/// keyboard, or with no session open.
pub(crate) fn tap(code: u32, at: Instant) {
    if let (Some(w), Ok(code)) = (WORKER.get(), i32::try_from(code)) {
        w.send(Req::Tap(at, code));
    }
}

/// Puts mouse `button` (`proto::BUTTON_*`) in down or up; an error when it
/// did not go in. Waits for the portal, [`BUTTON_WAIT`] at most.
pub(crate) fn button(button: u8, down: bool) -> Result<(), String> {
    match WORKER.get() {
        Some(w) => w.button(button, down),
        None => Err("the remote desktop session is not open yet".into()),
    }
}

/// Lets go of mouse `button` without waiting to hear how it went.
pub(crate) fn let_go(button: u8) {
    if let Some(w) = WORKER.get() {
        w.let_go(button);
    }
}

/// Clicks mouse `button` without waiting to hear how it went, unless the
/// press has not gone in by `until`.
pub(crate) fn click(button: u8, until: Instant) {
    if let Some(w) = WORKER.get() {
        w.click(button, until);
    }
}

/// Whether the desktop is KDE Plasma.
pub(crate) fn on_kwin() -> bool {
    static KWIN: OnceLock<bool> = OnceLock::new();
    *KWIN.get_or_init(|| kde(&std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default()))
}

/// [`on_kwin`], by its `XDG_CURRENT_DESKTOP`.
pub(crate) fn kde(desktop: &str) -> bool {
    desktop.split(':').any(|d| d.eq_ignore_ascii_case("KDE"))
}

/// Moves the pointer by each of `steps` in turn, unless more than [`STALE`]
/// passed by the time they go.
pub(crate) fn push(steps: Vec<(i32, i32)>) {
    if let Some(w) = WORKER.get() {
        w.send(Req::Push(Instant::now(), steps));
    }
}

/// Moves the pointer by (dx, dy), unless that is not done `until` then. Does
/// nothing with no session open, and opens none again when it fails: the
/// desktop might ask the user for that.
pub(crate) fn nudge(dx: i32, dy: i32, until: Instant) {
    if let Some(w) = WORKER.get() {
        w.send(Req::Nudge(until, (dx, dy)));
    }
}

impl Shared {
    const fn new() -> Shared {
        Shared {
            granted: AtomicU8::new(OPENING),
            answered: Mutex::new(None),
        }
    }

    fn grant(&self, what: u8) -> Grant {
        grant(self.granted.load(Ordering::Acquire), what)
    }

    /// Sets `granted` and tells [`on_answer`]'s of a change.
    fn set(&self, g: u8) {
        if self.granted.swap(g, Ordering::AcqRel) != g
            && let Some(f) = &*crate::lock(&self.answered)
        {
            f();
        }
    }
}

fn grant(state: u8, what: u8) -> Grant {
    match state {
        OPENING | REOPENING => Grant::Pending,
        s if s & what == 0 => Grant::No,
        s if s & ENDED != 0 => Grant::Ended,
        _ => Grant::Yes,
    }
}

/// The session thread, as the rest of the server reaches it.
struct Handle {
    tx: Sender<Req>,
    shared: &'static Shared,
}

impl Handle {
    /// Starts the thread, which opens its sessions with `open`.
    fn start(shared: &'static Shared, open: Open) -> Handle {
        let (tx, rx) = mpsc::channel();
        let me = tx.clone();
        if let Err(e) = thread::Builder::new()
            .name("remote-desktop".into())
            .spawn(move || work(open, shared, &me, &rx))
        {
            log!("no remote desktop session: {e}");
            shared.set(OFF);
        }
        Handle { tx, shared }
    }

    fn send(&self, req: Req) {
        let _ = self.tx.send(req);
    }

    fn need(&self) {
        if self.shared.grant(POINTER) == Grant::Ended {
            self.send(Req::Need);
        }
    }

    fn pointer_now(&self) -> Grant {
        self.need();
        let until = Instant::now() + REOPEN_WAIT;
        loop {
            let state = self.shared.granted.load(Ordering::Acquire);
            let wait = state == REOPENING || state & ENDED != 0;
            if !wait || Instant::now() >= until {
                return grant(state, POINTER);
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn button(&self, button: u8, down: bool) -> Result<(), String> {
        let code =
            evdev_button(button).ok_or_else(|| format!("no evdev code for button {button}"))?;
        match self.shared.grant(POINTER) {
            Grant::Yes => {}
            Grant::Pending => return Err("the remote desktop session is not open yet".into()),
            Grant::Ended => return Err("the remote desktop session ended".into()),
            Grant::No => return Err("no remote desktop session with the pointer".into()),
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let told = Some(Told {
            until: Instant::now() + BUTTON_WAIT,
            tx,
        });
        self.send(Req::Button { code, down, told });
        rx.recv_timeout(BUTTON_WAIT).unwrap_or_else(|_| {
            if down {
                // It may still go in: not to stay down then.
                self.let_go(button);
            }
            Err("the remote desktop portal does not answer".into())
        })
    }

    fn click(&self, button: u8, until: Instant) {
        if let Some(code) = evdev_button(button) {
            let (tx, _) = mpsc::sync_channel(1);
            self.send(Req::Button {
                code,
                down: true,
                told: Some(Told { until, tx }),
            });
            self.let_go(button);
        }
    }

    fn let_go(&self, button: u8) {
        if let Some(code) = evdev_button(button) {
            self.send(Req::Button {
                code,
                down: false,
                told: None,
            });
        }
    }
}

/// `proto::BUTTON_*` to its evdev code.
fn evdev_button(button: u8) -> Option<u32> {
    Some(match button {
        BUTTON_LEFT => 0x110,
        BUTTON_RIGHT => 0x111,
        BUTTON_MIDDLE => 0x112,
        BUTTON_BACK => 0x113,
        BUTTON_FORWARD => 0x114,
        _ => return None,
    })
}

/// Whether an Escape asked for `age` ago is still to be sent.
fn fresh(age: Duration) -> bool {
    age <= STALE
}

/// [`Shared::granted`] for the `devices` a session was granted.
fn granted(devices: u32) -> u8 {
    let mut g = OFF;
    if devices & DEVICE_KEYBOARD != 0 {
        g |= KEYBOARD;
    }
    if devices & DEVICE_POINTER != 0 {
        g |= POINTER;
    }
    g
}

/// When to open a session again that ended, as `crate::Recovery` has it for
/// the input capture: a try that fails before the dialog is followed by
/// another ever later, and not for ever. The dialog may come up once; after
/// that a client has to connect, later after each one in a row, whether the
/// session runs then or not, or a session has to have run for
/// [`CAPTURE_STEADY`]. One the user refused is the last.
#[derive(Debug, Default)]
struct Retry {
    /// The dialog may have been shown since the user last may be asked.
    asked: bool,
    refused: bool,
    /// Only [`Retry::allow`] lets another try go.
    held: bool,
    /// How often in a row the dialog was held back or allowed again, and
    /// until when a client connecting does not allow it.
    holds: u32,
    ask_after: Option<Instant>,
    /// Tries in a row that failed before the dialog, and when the next may go.
    tries: usize,
    next: Option<Instant>,
    /// Since when the session runs.
    started: Option<Instant>,
}

impl Retry {
    fn opened(&mut self, now: Instant) {
        self.started = Some(now);
        self.next = None;
    }

    fn ended(&mut self, now: Instant) {
        if let Some(t) = self.started.take()
            && now.saturating_duration_since(t) >= CAPTURE_STEADY
        {
            *self = Retry::default();
        }
        if self.asked {
            self.hold(now);
        }
    }

    /// A try failed for `why`.
    fn failed(&mut self, why: &str, now: Instant) {
        self.refused = portal::cancelled(why);
        if self.asked {
            self.hold(now);
            return;
        }
        self.next = CAPTURE_RETRY.get(self.tries).map(|d| now + *d);
        self.tries += 1;
        self.held = self.next.is_none();
    }

    fn hold(&mut self, now: Instant) {
        self.held = true;
        self.wait(now);
    }

    /// A client connecting allows no dialog for a while from now on.
    fn wait(&mut self, now: Instant) {
        let wait = CAPTURE_ASK.saturating_mul(4u32.saturating_pow(self.holds));
        self.holds = self.holds.saturating_add(1);
        self.ask_after = Some(now + wait.min(CAPTURE_ASK_MAX));
    }

    /// The user may be asked again, unless that is too soon.
    fn allow(&mut self, now: Instant) {
        if self.ask_after.is_some_and(|t| now < t) {
            return;
        }
        if self.held {
            self.held = false;
            self.next = None;
        } else if self.asked {
            // The session runs, and may end right after.
            self.wait(now);
        }
        self.asked = false;
    }

    /// Whether the next need may open a session, now or a little later.
    fn hopeful(&self) -> bool {
        !self.refused && !self.held
    }

    fn due(&self, now: Instant) -> bool {
        self.hopeful() && self.next.is_none_or(|t| now >= t)
    }
}

/// What a session puts in.
trait Inputs {
    /// Presses and lets go of the key with the evdev `code`.
    fn tap(&self, code: i32) -> Result<(), String>;
    /// Puts the button with evdev `code` in.
    fn button(&self, code: u32, down: bool) -> Result<(), String>;
    /// Moves the pointer by (dx, dy) pixels.
    fn motion(&self, dx: i32, dy: i32) -> Result<(), String>;
}

/// Opens session number `0`; its end is told as [`Req::Over`]. Returns it
/// with the devices granted.
type Open = fn(u64, &Attempt, &Sender<Req>) -> Result<(Box<dyn Inputs>, u32), String>;

fn open_portal(
    run: u64,
    attempt: &Attempt,
    events: &Sender<Req>,
) -> Result<(Box<dyn Inputs>, u32), String> {
    let conn = Connection::open(Builder::session().method_timeout(METHOD_WAIT))
        .map_err(|e| format!("session bus: {e}"))?;
    let token_file = portal::state_file(TOKEN_FILE);
    let (session, devices) = Session::open(conn, token_file.as_deref(), run, attempt, events)?;
    Ok((Box::new(session), devices))
}

/// The session thread's own.
struct Worker {
    open: Open,
    shared: &'static Shared,
    me: Sender<Req>,
    session: Option<Box<dyn Inputs>>,
    /// Counts the sessions, to tell the end of this one.
    run: u64,
    /// What the last session was granted (see [`granted`]).
    granted: u8,
    retry: Retry,
}

fn work(open: Open, shared: &'static Shared, me: &Sender<Req>, asked: &Receiver<Req>) {
    let mut w = Worker {
        open,
        shared,
        me: me.clone(),
        session: None,
        run: 0,
        granted: OFF,
        retry: Retry::default(),
    };
    if let Err(e) = w.start(&Attempt::default()) {
        shared.set(OFF);
        log!(
            "no remote desktop session ({e}): a drag of files from a client is not dropped \
             here, and a drag that crossed to a client is not ended with Escape here"
        );
        return;
    }
    while let Ok(req) = asked.recv() {
        w.handle(req);
    }
}

impl Worker {
    /// Opens a session.
    fn start(&mut self, attempt: &Attempt) -> Result<(), String> {
        self.run += 1;
        let (session, devices) = (self.open)(self.run, attempt, &self.me)?;
        self.session = Some(session);
        self.retry.opened(Instant::now());
        let g = granted(devices);
        self.granted = g;
        self.shared.set(g);
        log!(
            "remote desktop session open (keyboard {}, pointer {})",
            g & KEYBOARD != 0,
            g & POINTER != 0
        );
        if g & POINTER == 0 {
            log!(
                "file drag: no pointer granted: a drag of files from a client is not dropped here"
            );
        }
        Ok(())
    }

    fn handle(&mut self, req: Req) {
        match req {
            Req::Escape(at) => {
                if self.granted & KEYBOARD == 0 || !fresh(at.elapsed()) {
                    return;
                }
                self.reopen();
                let Some(session) = self.session.as_ref().filter(|_| fresh(at.elapsed())) else {
                    return;
                };
                match session.tap(KEY_ESC) {
                    Ok(()) => log!("file drag: Escape pressed to end the drag on the server"),
                    Err(e) => {
                        drop(self.ended(&e));
                        self.reopen();
                    }
                }
            }
            Req::Tap(at, code) => {
                let Some(session) = &self.session else { return };
                if self.granted & KEYBOARD == 0 || !fresh(at.elapsed()) {
                    return;
                }
                if let Err(e) = session.tap(code) {
                    drop(self.ended(&e));
                    self.reopen();
                }
            }
            Req::Button { code, down, told } => {
                if down && told.as_ref().is_some_and(|t| Instant::now() >= t.until) {
                    return;
                }
                let put = match &self.session {
                    Some(s) if self.granted & POINTER != 0 => s.button(code, down),
                    _ => {
                        if let Some(t) = told {
                            let _ = t.tx.send(Err("the remote desktop session ended".into()));
                        }
                        return;
                    }
                };
                // Who asked sees that the session ended once it hears so.
                let over = put.as_ref().err().map(|e| self.ended(e));
                if let Some(t) = told {
                    let _ = t.tx.send(put);
                }
                if over.is_some() {
                    drop(over);
                    self.reopen();
                }
            }
            Req::Push(at, steps) => {
                let Some(s) = &self.session else { return };
                if self.granted & POINTER == 0 || !fresh(at.elapsed()) {
                    return;
                }
                if let Err(e) = steps.iter().try_for_each(|(dx, dy)| s.motion(*dx, *dy)) {
                    drop(self.ended(&e));
                    self.reopen();
                }
            }
            Req::Nudge(until, (dx, dy)) => {
                let Some(s) = &self.session else { return };
                if self.granted & POINTER == 0 || Instant::now() >= until {
                    return;
                }
                if let Err(e) = s.motion(dx, dy) {
                    drop(self.ended(&e));
                }
            }
            Req::Need => self.reopen(),
            Req::MayAsk => {
                self.retry.allow(Instant::now());
                if self.session.is_none() {
                    self.tell_ended();
                }
            }
            Req::Over(run, why) => {
                if run == self.run && self.session.is_some() {
                    drop(self.ended(&why));
                }
            }
        }
    }

    /// The session ended, for `why`. After a call that failed, which shows
    /// it is needed, [`Worker::reopen`] goes next. Returns it for the caller
    /// to drop: that closes it, which may take a while with a portal that
    /// hangs.
    fn ended(&mut self, why: &str) -> Option<Box<dyn Inputs>> {
        let over = self.session.take();
        self.retry.ended(Instant::now());
        self.tell_ended();
        log!(
            "remote desktop session: {why}: {}",
            if self.retry.hopeful() {
                "opened again when it is needed"
            } else {
                "not opened again until a client connects"
            }
        );
        over
    }

    /// Tells what may come of a need now that there is no session.
    fn tell_ended(&self) {
        self.shared.set(if self.retry.hopeful() {
            self.granted | ENDED
        } else {
            OFF
        });
    }

    /// Opens a session in place of the one that ended, if it may.
    fn reopen(&mut self) {
        if self.session.is_some() || !self.retry.due(Instant::now()) {
            return;
        }
        self.shared.set(REOPENING);
        let attempt = Attempt::default();
        let opened = self.start(&attempt);
        self.retry.asked |= attempt.asked();
        if let Err(e) = opened {
            self.retry.failed(&e, Instant::now());
            self.tell_ended();
            log!("no remote desktop session ({e})");
        }
    }
}

/// A bus connection of a session's own, closed when dropped: that ends the
/// thread that reads its signals ([`signals`]), which holds it too.
struct Bus(Connection);

impl std::ops::Deref for Bus {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.0
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.0.clone().close();
    }
}

/// A RemoteDesktop session. Dropping it closes it.
struct Session {
    conn: Bus,
    path: OwnedObjectPath,
}

impl Session {
    /// Opens it with the keyboard and the pointer; returns it with the
    /// devices granted.
    fn open(
        conn: Connection,
        token_file: Option<&Path>,
        run: u64,
        attempt: &Attempt,
        events: &Sender<Req>,
    ) -> Result<(Session, u32), String> {
        let conn = Bus(conn);
        let handle: Arc<Mutex<String>> = Arc::default();
        let responses = signals(&conn, handle.clone(), run, events.clone())?;
        let token = |n: u32| format!("floe_remote_{}_{run}_{n}", std::process::id());

        let options: HashMap<&str, Variant> = HashMap::from([
            ("handle_token", token(1).into()),
            ("session_handle_token", token(2).into()),
        ]);
        let reply = conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            "CreateSession",
            &(options,),
        );
        let results = finish(&conn, &responses, "CreateSession", reply, CALL_WAIT)?;
        let path = portal::dict_str(&results, "session_handle")
            .ok_or_else(|| "CreateSession: no session_handle".to_string())
            .and_then(|p| {
                OwnedObjectPath::try_from(p).map_err(|e| format!("session handle: {e}"))
            })?;
        *crate::lock(&handle) = path.to_string();
        let session = Session { conn, path };

        let restore = token_file.and_then(portal::load_token);
        let mut options: HashMap<&str, Variant> = HashMap::from([
            ("handle_token", token(3).into()),
            ("types", (DEVICE_KEYBOARD | DEVICE_POINTER).into()),
            ("persist_mode", PERSIST_UNTIL_REVOKED.into()),
        ]);
        if let Some(t) = &restore {
            options.insert("restore_token", t.as_str().into());
        }
        let reply = session.conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            "SelectDevices",
            &(&session.path, options),
        );
        finish(&session.conn, &responses, "SelectDevices", reply, CALL_WAIT)?;

        log!(
            "{}",
            if restore.is_some() {
                "opening the remote desktop session (to drop files dragged from a client, and \
                 Escape after a drag to a client) with the saved permission"
            } else {
                "opening a remote desktop session to drop files dragged from a client here and \
                 to press Escape after a drag to a client: allow it in the dialog your desktop \
                 shows"
            }
        );
        let options: HashMap<&str, Variant> = HashMap::from([("handle_token", token(4).into())]);
        attempt.asking();
        let reply = session.conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            "Start",
            &(&session.path, "", options),
        );
        let started = finish(&session.conn, &responses, "Start", reply, DIALOG_WAIT);
        let results = match started {
            Ok(r) => r,
            Err(e) => {
                if let Some(p) = token_file {
                    let _ = portal::forget_token(p);
                }
                return Err(e);
            }
        };
        let devices = portal::dict_u32(&results, "devices").unwrap_or(0);
        if let Some(p) = token_file {
            // A permission saved for the keyboard alone (an older Floe) is
            // asked for again next time, with the pointer.
            let token = portal::dict_str(&results, "restore_token")
                .filter(|_| restore.is_none() || devices & DEVICE_POINTER != 0);
            let saved = match token {
                Some(t) => portal::save_token(p, &t),
                None => portal::forget_token(p),
            };
            if let Err(e) = saved {
                log!("restore token {}: {e}", p.display());
            }
        }
        if devices & (DEVICE_KEYBOARD | DEVICE_POINTER) == 0 {
            return Err(format!(
                "the session was granted devices {devices:#x}, without the keyboard or the pointer"
            ));
        }
        Ok((session, devices))
    }
}

impl Inputs for Session {
    fn tap(&self, code: i32) -> Result<(), String> {
        for state in [1u32, 0] {
            let none: HashMap<&str, Variant> = HashMap::new();
            self.conn
                .call_method(
                    Some(PORTAL),
                    PORTAL_PATH,
                    Some(REMOTE_DESKTOP),
                    "NotifyKeyboardKeycode",
                    &(&self.path, none, code, state),
                )
                .map_err(portal::call_err("NotifyKeyboardKeycode"))?;
        }
        Ok(())
    }

    fn button(&self, code: u32, down: bool) -> Result<(), String> {
        let none: HashMap<&str, Variant> = HashMap::new();
        self.conn
            .call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(REMOTE_DESKTOP),
                "NotifyPointerButton",
                &(&self.path, none, code as i32, u32::from(down)),
            )
            .map(|_| ())
            .map_err(portal::call_err("NotifyPointerButton"))
    }

    fn motion(&self, dx: i32, dy: i32) -> Result<(), String> {
        let none: HashMap<&str, Variant> = HashMap::new();
        self.conn
            .call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(REMOTE_DESKTOP),
                "NotifyPointerMotion",
                &(&self.path, none, f64::from(dx), f64::from(dy)),
            )
            .map(|_| ())
            .map_err(portal::call_err("NotifyPointerMotion"))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.conn.call_method(
            Some(PORTAL),
            self.path.as_str(),
            Some(SESSION),
            "Close",
            &(),
        );
    }
}

/// What the portal says to who opens a session.
enum Said {
    /// The `Response` of a request: its path, code and results.
    Response(String, u32, Dict),
    Closed,
}

/// The portal's `Response` signals, and `Closed` of the session with the
/// path in `handle`, read on a thread of their own from before the first
/// call, so a quick one is not missed. That thread tells `events` too when
/// session number `run` is over: closed, or the bus connection lost.
fn signals(
    conn: &Connection,
    handle: Arc<Mutex<String>>,
    run: u64,
    events: Sender<Req>,
) -> Result<Receiver<Said>, String> {
    let iter = Messages::signals_of(conn, PORTAL, PORTAL_PATH, 16).map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("remote-desktop-signals".into())
        .spawn(move || {
            for m in iter {
                let Ok(m) = m else { break };
                let h = m.header();
                let (Some(path), Some(iface), Some(member)) = (h.path(), h.interface(), h.member())
                else {
                    continue;
                };
                match (iface.as_str(), member.as_str()) {
                    (REQUEST, "Response") => {
                        if let Ok((code, results)) = m.body().deserialize::<(u32, Dict)>() {
                            // Nobody waits for one once the session is open.
                            let _ = tx.send(Said::Response(path.to_string(), code, results));
                        }
                    }
                    (SESSION, "Closed") if path.as_str() == *crate::lock(&handle) => {
                        let _ = tx.send(Said::Closed);
                        let _ = events.send(Req::Over(run, CLOSED.into()));
                        return;
                    }
                    _ => {}
                }
            }
            let _ = events.send(Req::Over(run, "session bus connection lost".into()));
        })
        .map_err(|e| e.to_string())?;
    Ok(rx)
}

/// Waits for the `Response` to a method that answered with a Request handle.
fn finish(
    conn: &Connection,
    responses: &Receiver<Said>,
    method: &str,
    reply: zbus::Result<Message>,
    wait: Duration,
) -> Result<Dict, String> {
    let request = portal::request_of(reply.map_err(portal::call_err(method))?)?;
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match responses.recv_timeout(left) {
            Ok(Said::Response(path, code, results)) if path == request => {
                portal::check_code(method, code)?;
                return Ok(results);
            }
            Ok(Said::Closed) => return Err(CLOSED.into()),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {
                let _ =
                    conn.call_method(Some(PORTAL), request.as_str(), Some(REQUEST), "Close", &());
                return Err(format!("{method}: no answer from the portal"));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err("session bus connection lost".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::bus::block_on;
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use zbus::message::Type;

    #[test]
    fn an_escape_asked_for_long_ago_is_dropped() {
        assert!(fresh(Duration::ZERO));
        assert!(fresh(STALE));
        assert!(!fresh(STALE + Duration::from_millis(1)));
        assert!(!fresh(Duration::from_secs(300)));
    }

    #[test]
    fn what_was_granted_is_told_apart() {
        let both = granted(DEVICE_KEYBOARD | DEVICE_POINTER);
        assert_eq!(grant(both, KEYBOARD), Grant::Yes);
        assert_eq!(grant(both, POINTER), Grant::Yes);
        let keys = granted(DEVICE_KEYBOARD);
        assert_eq!(grant(keys, KEYBOARD), Grant::Yes);
        assert_eq!(grant(keys, POINTER), Grant::No);
        let pointer = granted(DEVICE_POINTER | 4);
        assert_eq!(grant(pointer, KEYBOARD), Grant::No);
        assert_eq!(grant(pointer, POINTER), Grant::Yes);
        // Refused or failed.
        assert_eq!(grant(OFF, POINTER), Grant::No);
        assert_eq!(grant(granted(0), KEYBOARD), Grant::No);
        // Not open yet.
        assert_eq!(grant(OPENING, POINTER), Grant::Pending);
        assert_eq!(grant(OPENING, KEYBOARD), Grant::Pending);
        assert_eq!(grant(REOPENING, POINTER), Grant::Pending);
        // Ended: what was granted may come back, and nothing else.
        assert_eq!(grant(keys | ENDED, KEYBOARD), Grant::Ended);
        assert_eq!(grant(keys | ENDED, POINTER), Grant::No);
    }

    #[test]
    fn the_dialog_comes_back_at_most_once_until_a_client_connects() {
        let mut now = Instant::now();
        let mut r = Retry::default();
        r.opened(now);
        r.ended(now);
        assert!(r.due(now));
        // Opened again, which may have shown the dialog, and ended at once.
        r.asked = true;
        r.opened(now);
        r.ended(now);
        assert!(!r.hopeful() && !r.due(now + CAPTURE_ASK_MAX));
        // A client that connects at once does not bring it back.
        r.allow(now + CAPTURE_ASK - Duration::from_millis(1));
        assert!(!r.hopeful());
        now += CAPTURE_ASK;
        r.allow(now);
        assert!(r.due(now));
        // Nobody answered: longer before the next.
        r.asked = true;
        r.failed("Start: no answer from the portal", now);
        r.allow(now + CAPTURE_ASK * 4 - Duration::from_millis(1));
        assert!(!r.hopeful());
        now += CAPTURE_ASK * 4;
        r.allow(now);
        assert!(r.due(now));
        // One that ran for a while was fine.
        r.asked = true;
        r.opened(now);
        now += CAPTURE_STEADY;
        r.ended(now);
        assert!(r.due(now) && !r.asked && r.holds == 0);
        // A client that connects while a session runs lets the next one ask,
        // and one right after it does not once more.
        r.asked = true;
        r.opened(now);
        r.allow(now);
        r.ended(now);
        assert!(r.due(now));
        r.asked = true;
        r.opened(now);
        r.allow(now + CAPTURE_ASK - Duration::from_millis(1));
        r.ended(now);
        assert!(!r.hopeful());
        r.allow(now + CAPTURE_ASK * 4 - Duration::from_millis(1));
        assert!(!r.hopeful());
        now += CAPTURE_ASK * 4;
        r.allow(now);
        assert!(r.due(now));
        // The user said no.
        r.asked = true;
        r.failed(&portal::check_code("Start", 1).unwrap_err(), now);
        r.allow(now + CAPTURE_ASK_MAX);
        assert!(!r.hopeful() && !r.due(now + CAPTURE_ASK_MAX));
    }

    #[test]
    fn a_session_that_fails_before_the_dialog_is_tried_ever_later_and_not_for_ever() {
        let mut now = Instant::now();
        let mut r = Retry::default();
        r.opened(now);
        r.ended(now);
        for wait in CAPTURE_RETRY {
            assert!(r.due(now));
            r.failed("session bus: gone", now);
            assert!(r.hopeful() && !r.due(now + wait - Duration::from_millis(1)));
            now += wait;
        }
        r.failed("session bus: gone", now);
        assert!(!r.hopeful());
        r.allow(now);
        assert!(r.due(now));
    }

    /// A desktop portal on a bus of its own.
    struct FakePortal {
        daemon: std::process::Child,
        address: String,
        bus: Connection,
        /// What is wrong with the answer to `CreateSession`.
        create: Arc<Mutex<Create>>,
        /// `NotifyPointerButton` fails.
        failing: Arc<AtomicBool>,
        /// What it was called with: the member and, for a button, its state.
        calls: Receiver<(String, u32)>,
        started: Arc<AtomicU32>,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Create {
        Fine,
        Refused,
        NoHandle,
        BadHandle,
    }

    /// The address of the [`FakePortal`]'s bus a [`Handle`] opens its
    /// sessions on, which only one test uses.
    static BUS: OnceLock<String> = OnceLock::new();

    fn session_path(n: u32) -> String {
        format!("/org/freedesktop/portal/desktop/session/{n}")
    }

    fn connect(address: &str) -> Connection {
        Connection::open(Builder::address(address).method_timeout(METHOD_WAIT)).unwrap()
    }

    impl FakePortal {
        /// `None` where there is no `dbus-daemon`.
        fn start() -> Option<FakePortal> {
            use std::io::{BufRead, BufReader};
            let mut daemon = match std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(std::process::Stdio::piped())
                .spawn()
            {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("no dbus-daemon here ({e}): not looked at");
                    return None;
                }
            };
            let mut address = String::new();
            BufReader::new(daemon.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap();
            let address = address.trim().to_owned();
            let bus = connect(&address);
            block_on(bus.inner().request_name(PORTAL)).unwrap();
            let failing = Arc::new(AtomicBool::new(false));
            let started = Arc::new(AtomicU32::new(0));
            let (told, calls) = mpsc::channel();
            let create = Arc::new(Mutex::new(Create::Fine));
            let creates = create.clone();
            let (served, fails, starts) = (bus.clone(), failing.clone(), started.clone());
            // Listens before anyone can call.
            let heard = Messages::all(&served.clone());
            thread::spawn(move || {
                let mut requests = 0;
                let mut sessions = 0;
                for m in heard.flatten() {
                    let h = m.header();
                    if h.message_type() != Type::MethodCall {
                        continue;
                    }
                    let member = h.member().unwrap().to_string();
                    let mut state = 0;
                    if member == "NotifyPointerButton" {
                        type Args = (OwnedObjectPath, Dict, i32, u32);
                        (_, _, _, state) = m.body().deserialize::<Args>().unwrap();
                    }
                    // Before the answer: who called looks once it is there.
                    if told.send((member.clone(), state)).is_err() {
                        return;
                    }
                    let how = *crate::lock(&creates);
                    match member.as_str() {
                        "CreateSession" if how == Create::Refused => {
                            block_on(served.inner().reply_error(
                                &h,
                                "org.freedesktop.DBus.Error.Failed",
                                &"no",
                            ))
                            .unwrap()
                        }
                        "CreateSession" | "SelectDevices" | "Start" => {
                            requests += 1;
                            sessions += u32::from(member == "CreateSession");
                            starts.fetch_add(u32::from(member == "Start"), Ordering::AcqRel);
                            let request =
                                format!("/org/freedesktop/portal/desktop/request/{requests}");
                            let path = OwnedObjectPath::try_from(request.as_str()).unwrap();
                            block_on(served.inner().reply(&h, &path)).unwrap();
                            let mut results: HashMap<&str, Variant> = HashMap::from([
                                ("session_handle", session_path(sessions).into()),
                                ("devices", (DEVICE_KEYBOARD | DEVICE_POINTER).into()),
                            ]);
                            match how {
                                Create::NoHandle => drop(results.remove("session_handle")),
                                Create::BadHandle => {
                                    results.insert("session_handle", "not a path".into());
                                }
                                _ => {}
                            }
                            let to = h.sender().cloned();
                            block_on(served.inner().emit_signal(
                                to,
                                path,
                                REQUEST,
                                "Response",
                                &(0u32, results),
                            ))
                            .unwrap();
                        }
                        "NotifyPointerButton" => {
                            if fails.load(Ordering::Acquire) {
                                block_on(served.inner().reply_error(
                                    &h,
                                    "org.freedesktop.DBus.Error.Failed",
                                    &"no",
                                ))
                                .unwrap();
                            } else {
                                block_on(served.inner().reply(&h, &())).unwrap();
                            }
                        }
                        _ => block_on(served.inner().reply(&h, &())).unwrap(),
                    }
                }
            });
            Some(FakePortal {
                daemon,
                address,
                bus,
                create,
                failing,
                calls,
                started,
            })
        }

        fn close_session(&self, n: u32) {
            block_on(self.bus.inner().emit_signal(
                None::<zbus::names::BusName>,
                session_path(n),
                SESSION,
                "Closed",
                &(Dict::new(),),
            ))
            .unwrap();
        }

        /// The states of the buttons put in since the last look.
        fn buttons(&self) -> Vec<u32> {
            self.calls
                .try_iter()
                .filter(|(m, _)| m == "NotifyPointerButton")
                .map(|(_, s)| s)
                .collect()
        }

        fn starts(&self) -> u32 {
            self.started.load(Ordering::Acquire)
        }
    }

    impl Drop for FakePortal {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    fn becomes(h: &Handle, want: Grant) {
        let end = Instant::now() + Duration::from_secs(5);
        while h.shared.grant(POINTER) != want {
            let now = h.shared.grant(POINTER);
            assert!(Instant::now() < end, "{now:?}, not {want:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_session_that_ended_is_told_and_opened_again_when_needed() {
        let Some(portal) = FakePortal::start() else {
            return;
        };
        BUS.set(portal.address.clone()).unwrap();
        static OURS: Shared = Shared::new();
        let h = Handle::start(&OURS, |run, attempt, events| {
            let (s, devices) =
                Session::open(connect(BUS.get().unwrap()), None, run, attempt, events)?;
            Ok((Box::new(s), devices))
        });
        becomes(&h, Grant::Yes);
        assert_eq!(h.button(BUTTON_LEFT, true), Ok(()));
        assert_eq!(h.button(BUTTON_LEFT, false), Ok(()));
        assert_eq!(portal.buttons(), [1, 0]);

        // Closed: nothing is opened before it is needed.
        portal.close_session(1);
        becomes(&h, Grant::Ended);
        assert!(h.button(BUTTON_LEFT, true).is_err());
        thread::sleep(Duration::from_millis(200));
        assert_eq!(portal.starts(), 1);
        assert_eq!(h.pointer_now(), Grant::Yes);
        assert_eq!(portal.starts(), 2);
        assert_eq!(h.button(BUTTON_LEFT, true), Ok(()));
        assert_eq!(h.button(BUTTON_LEFT, false), Ok(()));
        // The end of a session before says nothing of this one.
        portal.close_session(1);

        // A client connected since: a call that fails is told, and another
        // session is there for the next.
        h.send(Req::MayAsk);
        portal.failing.store(true, Ordering::Release);
        let e = h.button(BUTTON_LEFT, true).unwrap_err();
        assert!(e.starts_with("NotifyPointerButton: "), "{e}");
        portal.failing.store(false, Ordering::Release);
        assert_eq!(h.pointer_now(), Grant::Yes);
        assert_eq!(portal.starts(), 3);
        assert_eq!(h.button(BUTTON_LEFT, true), Ok(()));

        // That one ends right away: no more, however often one is needed.
        portal.close_session(3);
        becomes(&h, Grant::No);
        for _ in 0..3 {
            assert_eq!(h.pointer_now(), Grant::No);
            h.send(Req::Need);
            h.send(Req::Escape(Instant::now()));
        }
        thread::sleep(Duration::from_millis(200));
        assert_eq!(portal.starts(), 3);
    }

    /// The files `pid` has open.
    fn open_files(pid: u32) -> usize {
        std::fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .count()
    }

    /// The threads of this process that read a session's signals.
    fn signal_threads() -> usize {
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .flatten()
            .filter_map(|t| std::fs::read_to_string(t.path().join("comm")).ok())
            .filter(|name| name.trim_end() == "remote-desktop-")
            .count()
    }

    #[test]
    fn a_session_that_does_not_open_leaves_no_connection_and_no_thread() {
        const TRIES: usize = 20;
        let Some(portal) = FakePortal::start() else {
            return;
        };
        let (events, _over) = mpsc::channel();
        let open = || {
            let conn = connect(&portal.address);
            Session::open(conn, None, 1, &Attempt::default(), &events)
        };
        // The bus has one file for each connection to it. The threads are of
        // the other tests too: fewer of them than there are tries here.
        let bus = portal.daemon.id();
        let (files, threads) = (open_files(bus), signal_threads());
        for (how, why) in [
            (Create::Refused, "CreateSession: "),
            (Create::NoHandle, "CreateSession: no session_handle"),
            (Create::BadHandle, "session handle: "),
            (Create::Fine, ""),
        ] {
            *crate::lock(&portal.create) = how;
            for _ in 0..TRIES {
                match open() {
                    Ok(_) => assert!(how == Create::Fine),
                    Err(e) => assert!(how != Create::Fine && e.starts_with(why), "{e}"),
                }
            }
            let end = Instant::now() + Duration::from_secs(5);
            loop {
                let (f, t) = (open_files(bus), signal_threads());
                if f <= files && t < threads + TRIES / 2 {
                    break;
                }
                assert!(
                    Instant::now() < end,
                    "{why:?}: files {files} -> {f}, threads {threads} -> {t}"
                );
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn a_press_that_goes_unanswered_is_told_and_let_go_of() {
        static OURS: Shared = Shared::new();
        static PUT: Mutex<Vec<bool>> = Mutex::new(Vec::new());
        /// Takes longer over a press than its caller waits.
        struct Slow;
        impl Inputs for Slow {
            fn tap(&self, _: i32) -> Result<(), String> {
                Ok(())
            }
            fn motion(&self, _: i32, _: i32) -> Result<(), String> {
                Ok(())
            }
            fn button(&self, _: u32, down: bool) -> Result<(), String> {
                if down {
                    thread::sleep(BUTTON_WAIT + Duration::from_millis(300));
                }
                crate::lock(&PUT).push(down);
                Ok(())
            }
        }
        let h = Handle::start(&OURS, |_, _, _| Ok((Box::new(Slow), DEVICE_POINTER)));
        becomes(&h, Grant::Yes);
        assert!(h.button(BUTTON_LEFT, true).is_err());
        // One given up on before its turn does not go in.
        assert!(h.button(BUTTON_LEFT, false).is_ok());
        assert_eq!(*crate::lock(&PUT), [true, false, false]);
    }

    #[test]
    fn a_nudge_goes_in_in_time_and_opens_no_session_when_it_fails() {
        static OURS: Shared = Shared::new();
        static PUT: Mutex<Vec<(i32, i32)>> = Mutex::new(Vec::new());
        static OPENED: AtomicU8 = AtomicU8::new(0);
        struct Moves;
        impl Inputs for Moves {
            fn tap(&self, _: i32) -> Result<(), String> {
                Ok(())
            }
            fn motion(&self, dx: i32, dy: i32) -> Result<(), String> {
                crate::lock(&PUT).push((dx, dy));
                if dx < 0 { Ok(()) } else { Err("gone".into()) }
            }
            fn button(&self, _: u32, _: bool) -> Result<(), String> {
                Ok(())
            }
        }
        let h = Handle::start(&OURS, |_, _, _| {
            OPENED.fetch_add(1, Ordering::AcqRel);
            Ok((Box::new(Moves), DEVICE_POINTER))
        });
        becomes(&h, Grant::Yes);
        let now = Instant::now();
        h.send(Req::Nudge(now, (-1, 0)));
        h.send(Req::Nudge(now + BUTTON_WAIT, (-3, 1)));
        h.send(Req::Nudge(now + BUTTON_WAIT, (4, 0)));
        becomes(&h, Grant::Ended);
        h.send(Req::Nudge(now + BUTTON_WAIT, (-5, 0)));
        thread::sleep(Duration::from_millis(200));
        assert_eq!(*crate::lock(&PUT), [(-3, 1), (4, 0)]);
        assert_eq!(OPENED.load(Ordering::Acquire), 1);
    }

    #[test]
    fn a_click_goes_in_unless_it_is_too_late() {
        static OURS: Shared = Shared::new();
        static PUT: Mutex<Vec<(u32, bool)>> = Mutex::new(Vec::new());
        struct Puts;
        impl Inputs for Puts {
            fn tap(&self, _: i32) -> Result<(), String> {
                Ok(())
            }
            fn motion(&self, _: i32, _: i32) -> Result<(), String> {
                Ok(())
            }
            fn button(&self, code: u32, down: bool) -> Result<(), String> {
                crate::lock(&PUT).push((code, down));
                Ok(())
            }
        }
        let h = Handle::start(&OURS, |_, _, _| Ok((Box::new(Puts), DEVICE_POINTER)));
        becomes(&h, Grant::Yes);
        let now = Instant::now();
        for (until, want) in [(now + BUTTON_WAIT, &[true, false][..]), (now, &[false])] {
            h.click(BUTTON_LEFT, until);
            // Waits its turn behind them.
            h.button(BUTTON_RIGHT, false).unwrap();
            let put: Vec<_> = crate::lock(&PUT).drain(..).collect();
            let left: Vec<bool> = (put.iter().filter(|p| p.0 == 0x110)).map(|p| p.1).collect();
            assert_eq!(left, want);
        }
    }

    #[test]
    fn buttons_map_to_evdev_codes() {
        assert_eq!(evdev_button(BUTTON_LEFT), Some(0x110));
        assert_eq!(evdev_button(BUTTON_RIGHT), Some(0x111));
        assert_eq!(evdev_button(BUTTON_MIDDLE), Some(0x112));
        assert_eq!(evdev_button(BUTTON_BACK), Some(0x113));
        assert_eq!(evdev_button(BUTTON_FORWARD), Some(0x114));
        assert_eq!(evdev_button(0), None);
    }
}
