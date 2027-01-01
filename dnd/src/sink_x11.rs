//! File drag sink in an X11 session: an XDND drag source of Floe's own.
//!
//! [`X11Sink::begin`] maps an `InputOnly` override-redirect window over the
//! whole screen and returns once the cursor is on it (a busy X server may take
//! a while to map it, so the wait for the pointer counts from the map:
//! [`SHOW_WAIT`], then [`READY_WAIT`]); the drag's button-down is
//! injected after that (`press_after_begin`), so it lands on that window and
//! the automatic grab that comes with it is Floe's. The window then moves
//! off screen (it stays mapped: the grab lasts while it is viewable) and the
//! drag runs the XDND protocol toward the window under the pointer as the
//! injected pointer moves: `XdndEnter`, `XdndPosition` (one at a time, each
//! answered by `XdndStatus`), `XdndLeave`. Floe owns the `XdndSelection` and
//! hands out the `text/uri-list` of the dragged paths. The injected
//! button-up drops (`XdndDrop`) when the window under the pointer accepted
//! the drag, and then waits for its `XdndFinished`; a cancelled drag sends
//! `XdndLeave` and lets the button-up through without a drop.
//!
//! A target may decline the first position only because it has not read the
//! list yet: it asks for it then (GTK 3, as Files of GNOME 40 does), and
//! would take the next one. None comes while the cursor rests, so the drag
//! asks it once more where it is after handing it the list, and again at the
//! button-up when its last answer was no ([`Drag::ask_again`]). A button-up
//! waits for the answer, for up to [`STATUS_WAIT`]; the clicks after it wait
//! with it ([`DragSink::ending`]).
//!
//! A copy still coming in drops at once (`begin_streamed`): the drag
//! carries its files as mounted by [`crate::stream_linux`], which the target
//! reads as they come.
//!
//! On a server ([`X11Sink::grabbing`]) the drag's button is down already
//! when the drag begins: the capture swallowed its press while the cursor
//! was on a client. So the window stays off screen and the drag grabs the
//! pointer at once instead of waiting for a press on it. The press the core
//! puts in after `begin` ([`XtestButtons`]) does not keep the button down
//! past the real button-up (seen on Xorg 21.1), so the real button-up ends
//! the drag. For a copy that is not all in then, the `XdndDrop` waits
//! instead: it goes once the files are in ([`DragSink::files_in`], or the
//! core letting the drop go, [`DragSink::dropped`]), and an `XdndLeave` goes
//! when the core calls the drag off. The grab ends with that button-up, not
//! with the drag: the user clicks elsewhere while the target copies. The
//! file list is handed out at once all the same: no target copies the files
//! before the drop, and one that reads the list as the drag comes over (Qt)
//! gives up on a list that does not come in a few seconds, and declines the
//! drag then. A target waits for the drop as long as it takes.
//!
//! [`format_uri_list`] is shared with the Wayland sink.

use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use proto::wake::Wake;
use x11rb::connection::Connection;
use x11rb::protocol::Event as XEvent;
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::Log;
use crate::sink::{DragSink, Kept, Landing, Lease, Taking};
use crate::stream::Feed;
use crate::stream_linux::{CalledOff, Mount};

/// Longest wait for the X server to map the drag window (its first answer
/// after the map), counted from the start of the drag thread.
const SHOW_WAIT: Duration = Duration::from_secs(5);
/// Longest wait for the drag window to be under the cursor once it is
/// mapped, or for the pointer grab.
const READY_WAIT: Duration = Duration::from_secs(2);
/// Longest wait for the button-down after `begin`.
const PRESS_WAIT: Duration = Duration::from_secs(5);
/// How long after the press put in was told of the X server has it at most.
const PRESS_LANDS: Duration = Duration::from_millis(20);
/// Longest wait for an `XdndStatus` before the drop is decided anyway.
const STATUS_WAIT: Duration = Duration::from_secs(1);
/// Longest wait for the button-up after a cancel.
const RELEASE_WAIT: Duration = Duration::from_secs(3);
/// How often the drag asks for the pointer while another client holds it, for
/// the first [`GRAB_SOON`], and after that. No event tells of it let go of
/// (none with the pointer over the root window, seen on Xvfb). The capture
/// that hands it over does so within a few milliseconds.
const GRAB_EACH: Duration = Duration::from_micros(500);
const GRAB_LATER: Duration = Duration::from_millis(10);
const GRAB_SOON: Duration = Duration::from_millis(50);
/// How often the drag thread looks at what neither an event nor a command
/// tells of: that the drag is called off, and the waits that end.
const POLL: Duration = Duration::from_millis(20);
/// The same once it dropped, when no wait is left.
const DROPPED_POLL: Duration = Duration::from_millis(500);
/// Where the drag window is once it need not be under the cursor, across and
/// down.
const OFF_SCREEN: i16 = -64;
/// XDND protocol version spoken.
const XDND_VERSION: u32 = 5;
/// `Button1Mask` to `Button3Mask` of a key-button mask.
const BUTTON_MASKS: [(u8, u16); 3] = [(1, 1 << 8), (2, 1 << 9), (3, 1 << 10)];

/// `paths` as a `text/uri-list` (RFC 2483): `file://` URIs with every byte
/// outside the unreserved set and `/` escaped, each line ending in CRLF.
pub fn format_uri_list(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for p in paths {
        out.push_str("file://");
        for &b in p.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
                out.push(char::from(b));
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out.push_str("\r\n");
    }
    out
}

/// The commands for a drag thread, which waits on the socket of its display:
/// each wakes it, as does the end of them.
pub(crate) struct Cmds<T> {
    tx: Option<Sender<T>>,
    wake: Arc<Wake>,
}

/// The sending end, and what the thread reads from and waits with.
type CmdEnds<T> = (Cmds<T>, Receiver<T>, Arc<Wake>);

impl<T> Cmds<T> {
    /// With what the thread reads them from, and waits with.
    pub(crate) fn new() -> Result<CmdEnds<T>, String> {
        let wake = Arc::new(Wake::new().map_err(|e| format!("cannot wake the drag thread: {e}"))?);
        let (tx, rx) = mpsc::channel();
        let cmds = Cmds {
            tx: Some(tx),
            wake: wake.clone(),
        };
        Ok((cmds, rx, wake))
    }

    pub(crate) fn send(&self, cmd: T) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
            self.wake.wake();
        }
    }
}

impl<T> Drop for Cmds<T> {
    fn drop(&mut self) {
        // Before the wake: the thread is to find that none comes any more.
        self.tx = None;
        self.wake.wake();
    }
}

/// What `cancel` tells the drag thread.
enum Cmd {
    Cancel,
    /// The button-down went in.
    Pressed,
    /// The files are in: a drop that waits goes.
    Ready,
}

/// The X11 drag sink; see the module comment.
pub struct X11Sink {
    log: Log,
    /// The drag going on, until it ends or is cancelled.
    cmds: Option<Cmds<Cmd>>,
    /// Copies still coming in can be mounted to drop at once.
    streams: bool,
    /// The drag grabs the pointer instead of waiting for its press.
    grab: bool,
    /// Where the thread of the drag begun last keeps its lease.
    kept: Option<Arc<Kept>>,
    /// The mount of the drag begun last, while it may be called off.
    mount: Option<CalledOff>,
    /// What the target under the pointer said last of the drag begun last.
    taking: Option<Arc<Taking>>,
    /// Set once the drag begun next is called off ([`DragSink::watch`]).
    off: Arc<AtomicBool>,
    /// Hung up on once the drag begun last dropped or is not to.
    decided: Option<Receiver<()>>,
    held: PointerHeld,
}

/// Whether a drag of a sink holds the pointer grab: from before it asks for
/// it until the X server let go of it.
#[derive(Clone, Default)]
pub struct PointerHeld(Arc<AtomicUsize>);

impl PointerHeld {
    pub fn now(&self) -> bool {
        self.0.load(Ordering::SeqCst) != 0
    }

    fn hold(&self) -> Holding {
        self.0.fetch_add(1, Ordering::SeqCst);
        Holding(self.clone())
    }
}

/// Counted in its [`PointerHeld`] until dropped.
struct Holding(PointerHeld);

impl Drop for Holding {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl X11Sink {
    pub fn new(log: Log) -> X11Sink {
        X11Sink {
            log,
            cmds: None,
            streams: crate::stream_linux::ready(log),
            grab: false,
            kept: None,
            mount: None,
            taking: None,
            off: Arc::default(),
            decided: None,
            held: PointerHeld::default(),
        }
    }

    /// Whether a drag of this sink, one that began [`X11Sink::grabbing`],
    /// holds the pointer.
    pub fn pointer_held(&self) -> PointerHeld {
        self.held.clone()
    }

    /// A sink whose drags begin with their button down already (see the
    /// module comment).
    pub fn grabbing(log: Log) -> X11Sink {
        X11Sink {
            grab: true,
            ..X11Sink::new(log)
        }
    }
}

/// The lowest of buttons 1 to 3 down in `mask` (a key-button mask).
fn held_button(mask: u16) -> Option<u8> {
    BUTTON_MASKS
        .iter()
        .find(|(_, m)| mask & m != 0)
        .map(|(b, _)| *b)
}

/// Puts mouse buttons in through XTEST, for the press and the button-up
/// the drag core holds back on a server.
#[derive(Clone)]
pub struct XtestButtons {
    conn: Arc<RustConnection>,
    root: u32,
}

impl XtestButtons {
    /// Opens the display in `DISPLAY`.
    pub fn open() -> Result<XtestButtons, String> {
        let (conn, screen) =
            RustConnection::connect(None).map_err(|e| format!("cannot open the X display: {e}"))?;
        let root = conn.setup().roots[screen].root;
        Ok(XtestButtons {
            conn: Arc::new(conn),
            root,
        })
    }

    /// Puts `button` (`proto::BUTTON_*`) in down or up.
    pub fn put(&self, button: u8, down: bool) -> Result<(), String> {
        let detail = match button {
            proto::BUTTON_LEFT => 1,
            proto::BUTTON_MIDDLE => 2,
            proto::BUTTON_RIGHT => 3,
            proto::BUTTON_BACK => 8,
            proto::BUTTON_FORWARD => 9,
            _ => return Err(format!("no X button for button {button}")),
        };
        let kind = if down {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, self.root, 0, 0, 0)
            .map_err(|e| e.to_string())?;
        self.conn.flush().map_err(|e| e.to_string())
    }
}

impl X11Sink {
    /// Starts the drag thread; `ready`: the files can be read already, so
    /// the drop goes at the button-up.
    fn start(&mut self, paths: Vec<PathBuf>, ready: bool) -> Result<(), String> {
        if paths.is_empty() {
            return Err("no files to drag".into());
        }
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (tx, rx, wake) = Cmds::new()?;
        let (log, grab) = (self.log, self.grab);
        let kept = Arc::new(Kept::default());
        let done = kept.clone();
        let taking = Arc::new(Taking::default());
        let said = taking.clone();
        let off = self.off.clone();
        let held = self.held.clone();
        let (deciding, decided) = mpsc::channel();
        // A server's own clicks do not go through the core.
        self.decided = Some(decided).filter(|_| !grab);
        thread::Builder::new()
            .name("drag-x11".into())
            .spawn(move || {
                let started = Instant::now();
                match Drag::open(paths, log, grab, said, done.clone()) {
                    Ok(mut d) => {
                        d.ready = ready;
                        d.off = off;
                        d.held = held;
                        d.deciding = Some(deciding);
                        d.run(started, &ready_tx, &rx, &wake);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
                done.done();
            })
            .map_err(|e| format!("cannot start the drag thread: {e}"))?;
        match ready_rx.recv_timeout(SHOW_WAIT + READY_WAIT + Duration::from_millis(500)) {
            Ok(Ok(())) => {
                self.cmds = Some(tx);
                self.kept = Some(kept);
                self.taking = Some(taking);
                Ok(())
            }
            Ok(Err(e)) => Err(e),
            Err(_) => {
                tx.send(Cmd::Cancel);
                Err(if self.grab {
                    "the drag did not get the pointer".into()
                } else {
                    "the drag window did not come up under the cursor".into()
                })
            }
        }
    }
}

impl DragSink for X11Sink {
    fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
        self.mount = None;
        // Where the button-up waits for the files the list is ready; where
        // it drops at once it waits for `dropped`.
        self.start(paths, !self.grab)
    }

    fn cancel(&mut self) {
        if let Some(tx) = self.cmds.take() {
            tx.send(Cmd::Cancel);
        }
        if let Some(m) = self.mount.take() {
            m.call_off();
        }
    }

    fn watch(&mut self, off: Arc<AtomicBool>) {
        self.off = off;
    }

    fn pressed(&mut self, _button: u8) {
        if let Some(tx) = &self.cmds {
            tx.send(Cmd::Pressed);
        }
    }

    fn files_in(&mut self) {
        if let Some(tx) = &self.cmds {
            tx.send(Cmd::Ready);
        }
    }

    fn dropped(&mut self) {
        self.mount = None;
        // The button-up drops by itself (or did, see the module comment);
        // the thread ends after the target finished.
        if let Some(tx) = self.cmds.take() {
            tx.send(Cmd::Ready);
        }
    }

    fn ending(&mut self) -> Option<Receiver<()>> {
        self.decided.take()
    }

    fn streams(&self) -> bool {
        self.streams
    }

    fn begin_streamed(&mut self, paths: Vec<PathBuf>, feed: Arc<Feed>) -> Result<(), String> {
        self.mount = None;
        let mount = Mount::new(&paths, feed)?;
        self.start(mount.paths().to_vec(), true)?;
        let off = mount.keep(self.log);
        if let Some(k) = &self.kept {
            let off = off.clone();
            // Nothing is to read it.
            k.if_not_taken(Box::new(move || off.call_off()));
        }
        self.mount = Some(off);
        Ok(())
    }

    fn press_after_begin(&self) -> bool {
        true
    }

    fn taking(&self) -> Option<bool> {
        self.taking.as_ref()?.get()
    }

    fn landing(&mut self, landing: Landing) {
        match &self.kept {
            Some(k) => k.landing(landing),
            None => drop(landing),
        }
    }

    fn keep(&mut self, lease: Lease) {
        match self.kept.take() {
            Some(k) => k.keep(lease),
            None => drop(lease),
        }
    }
}

struct Atoms {
    aware: u32,
    proxy: u32,
    enter: u32,
    position: u32,
    status: u32,
    leave: u32,
    drop: u32,
    finished: u32,
    selection: u32,
    copy: u32,
    uri_list: u32,
    targets: u32,
}

impl Atoms {
    fn new(c: &RustConnection) -> Result<Atoms, String> {
        let names = [
            "XdndAware",
            "XdndProxy",
            "XdndEnter",
            "XdndPosition",
            "XdndStatus",
            "XdndLeave",
            "XdndDrop",
            "XdndFinished",
            "XdndSelection",
            "XdndActionCopy",
            "text/uri-list",
            "TARGETS",
        ];
        let cookies: Vec<_> = names
            .iter()
            .map(|n| c.intern_atom(false, n.as_bytes()))
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        let mut a = Vec::with_capacity(names.len());
        for cookie in cookies {
            a.push(cookie.reply().map_err(|e| e.to_string())?.atom);
        }
        Ok(Atoms {
            aware: a[0],
            proxy: a[1],
            enter: a[2],
            position: a[3],
            status: a[4],
            leave: a[5],
            drop: a[6],
            finished: a[7],
            selection: a[8],
            copy: a[9],
            uri_list: a[10],
            targets: a[11],
        })
    }
}

/// The window the drag is over, as XDND sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Target {
    /// The XDND-aware window.
    window: u32,
    /// Where its messages go: its `XdndProxy`, or itself.
    to: u32,
    version: u32,
}

/// Where the drag is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Mapped under the cursor, waiting for the button-down.
    Armed,
    /// The button is down: XDND toward the window under the pointer.
    Dragging,
    /// Let go over a target that takes the drop before the files were
    /// in: the `XdndDrop` waits for them (a server's drag).
    Waiting(u32),
    /// Dropped: waiting for the target's `XdndFinished`.
    Dropped,
    /// Called off: waiting for the button-up, which must not drop.
    Cancelled,
    /// Over.
    Done,
}

struct Drag {
    log: Log,
    /// Grabs the pointer instead of waiting for the press.
    grab: bool,
    conn: RustConnection,
    root: u32,
    win: u32,
    atoms: Atoms,
    list: Vec<u8>,
    phase: Phase,
    /// The button-down went in at this time, though it may still be on its
    /// way here.
    pressed: Option<Instant>,
    /// The button that started the drag.
    button: u8,
    target: Option<Target>,
    /// The target accepted the drop at the last position.
    accepted: bool,
    /// A position was sent and its status has not come yet.
    awaiting: Option<Instant>,
    /// The positions sent whose status did not come: more than one when the
    /// button went up before the answer to the one before.
    unanswered: u32,
    /// The newest position not sent yet: root x, y and time.
    pending: Option<(i16, i16, u32)>,
    /// The position sent last.
    last: Option<(i16, i16, u32)>,
    /// The target was handed the list since it was asked last: it may take
    /// now what it declined.
    listed: bool,
    /// It was asked again at the position sent last.
    again_there: bool,
    /// The button went up while a status was awaited, at this time of the X
    /// server and of here: decide on it then.
    release: Option<(u32, Instant)>,
    /// Hung up on once the button-up dropped, or is not to.
    deciding: Option<Sender<()>>,
    /// The button went up at this time while the drag's own grab holds the
    /// pointer (see [`Drag::let_go`]).
    up: Option<Instant>,
    /// The button was seen down again since.
    again: bool,
    /// The files can be read: a drop goes at the button-up.
    ready: bool,
    /// How the drag ended, when that is known: the target took the drop,
    /// or nothing did.
    took: Option<bool>,
    /// What the target under the pointer said last; see
    /// [`DragSink::taking`].
    taking: Arc<Taking>,
    /// Told how the drag ended as soon as that is known, not once the
    /// thread is done: a copy nothing is to read stops coming then.
    kept: Arc<Kept>,
    /// Set once the drag is called off, `begin` returned or not.
    off: Arc<AtomicBool>,
    held: PointerHeld,
    /// While this drag holds the pointer grab of its own.
    holding: Option<Holding>,
}

/// Why `begin` gives up on the drag window coming under the cursor, if it
/// does: the window was mapped `shown_after` the drag thread started, and
/// `since_shown` ago.
fn not_ready(shown_after: Duration, since_shown: Duration) -> Option<&'static str> {
    if shown_after >= SHOW_WAIT {
        Some("the X server did not map the drag window in time")
    } else if since_shown >= READY_WAIT {
        Some("the drag window is not under the cursor")
    } else {
        None
    }
}

impl Drag {
    fn open(
        paths: Vec<PathBuf>,
        log: Log,
        grab: bool,
        taking: Arc<Taking>,
        kept: Arc<Kept>,
    ) -> Result<Drag, String> {
        let (conn, screen) =
            RustConnection::connect(None).map_err(|e| format!("cannot open the X display: {e}"))?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn)?;
        let win = conn.generate_id().map_err(|e| e.to_string())?;
        Ok(Drag {
            log,
            grab,
            conn,
            root,
            win,
            atoms,
            list: format_uri_list(&paths).into_bytes(),
            phase: Phase::Armed,
            pressed: None,
            button: 0,
            target: None,
            accepted: false,
            awaiting: None,
            unanswered: 0,
            pending: None,
            last: None,
            listed: false,
            again_there: false,
            release: None,
            deciding: None,
            up: None,
            again: false,
            ready: true,
            took: None,
            taking,
            kept,
            off: Arc::default(),
            held: PointerHeld::default(),
            holding: None,
        })
    }

    /// Maps the press window over the whole screen and waits until it is the
    /// window under the pointer; `started`: when the drag thread started. Not
    /// around the cursor alone: that one is put where it enters by another
    /// thread, maybe after this, and goes on moving until the press is put
    /// in, tens of milliseconds later on a busy computer.
    fn arm(&self, started: Instant) -> Result<(), String> {
        let e = |e: &dyn std::fmt::Display| e.to_string();
        let screen = self
            .conn
            .get_geometry(self.root)
            .map_err(|x| e(&x))?
            .reply()
            .map_err(|x| e(&x))?;
        let mask = xproto::EventMask::BUTTON_PRESS
            | xproto::EventMask::BUTTON_RELEASE
            | xproto::EventMask::POINTER_MOTION
            | xproto::EventMask::STRUCTURE_NOTIFY;
        self.conn
            .create_window(
                0,
                self.win,
                self.root,
                0,
                0,
                screen.width,
                screen.height,
                0,
                xproto::WindowClass::INPUT_ONLY,
                0,
                &xproto::CreateWindowAux::new()
                    .override_redirect(1)
                    .event_mask(mask),
            )
            .map_err(|x| e(&x))?;
        self.conn.map_window(self.win).map_err(|x| e(&x))?;
        self.conn.flush().map_err(|x| e(&x))?;
        // The server answers in order: the first answer after the map comes
        // once the window is mapped.
        let mut shown = None;
        loop {
            let under = self
                .conn
                .query_pointer(self.root)
                .map_err(|x| e(&x))?
                .reply()
                .map_err(|x| e(&x))?
                .child;
            if self.off.load(Ordering::SeqCst) {
                return Err("called off".into());
            }
            if under == self.win {
                return Ok(());
            }
            let shown = *shown.get_or_insert_with(|| (Instant::now(), started.elapsed()));
            if let Some(e) = not_ready(shown.1, shown.0.elapsed()) {
                return Err(e.into());
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Maps the window off screen and grabs the pointer for it, trying
    /// again while another client (the input capture) still holds it; the
    /// drag runs from there with the button that is down.
    fn grab(&mut self) -> Result<(), String> {
        let e = |e: &dyn std::fmt::Display| e.to_string();
        let mask = xproto::EventMask::BUTTON_PRESS
            | xproto::EventMask::BUTTON_RELEASE
            | xproto::EventMask::POINTER_MOTION;
        self.conn
            .create_window(
                0,
                self.win,
                self.root,
                OFF_SCREEN,
                OFF_SCREEN,
                1,
                1,
                0,
                xproto::WindowClass::INPUT_ONLY,
                0,
                &xproto::CreateWindowAux::new()
                    .override_redirect(1)
                    .event_mask(mask),
            )
            .map_err(|x| e(&x))?;
        self.conn.map_window(self.win).map_err(|x| e(&x))?;
        let holding = self.held.hold();
        let asked = Instant::now();
        let mut last = None;
        while asked.elapsed() < READY_WAIT {
            let status = self
                .conn
                .grab_pointer(
                    false,
                    self.win,
                    mask,
                    xproto::GrabMode::ASYNC,
                    xproto::GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    x11rb::CURRENT_TIME,
                )
                .map_err(|x| e(&x))?
                .reply()
                .map_err(|x| e(&x))?
                .status;
            if status == xproto::GrabStatus::SUCCESS {
                self.holding = Some(holding);
                let p = self
                    .conn
                    .query_pointer(self.root)
                    .map_err(|x| e(&x))?
                    .reply()
                    .map_err(|x| e(&x))?;
                self.button = held_button(u16::from(p.mask)).unwrap_or(1);
                let _ = self.conn.set_selection_owner(
                    self.win,
                    self.atoms.selection,
                    x11rb::CURRENT_TIME,
                );
                self.conn.flush().map_err(|x| e(&x))?;
                self.phase = Phase::Dragging;
                self.pending = Some((p.root_x, p.root_y, x11rb::CURRENT_TIME));
                return Ok(());
            }
            last = Some(status);
            thread::sleep(if asked.elapsed() < GRAB_SOON {
                GRAB_EACH
            } else {
                GRAB_LATER
            });
        }
        Err(format!("cannot grab the pointer for the drag: {last:?}"))
    }

    fn run(
        &mut self,
        started: Instant,
        ready: &SyncSender<Result<(), String>>,
        cmds: &Receiver<Cmd>,
        wake: &Wake,
    ) {
        let armed = if self.grab {
            self.grab()
        } else {
            self.arm(started)
        };
        if armed.is_err() {
            // Before it is told: the window would take the next click.
            self.end();
            let _ = ready.send(armed);
            return;
        }
        let _ = ready.send(armed);
        self.events(cmds, wake);
        self.end();
    }

    /// Takes the window away.
    fn end(&mut self) {
        let _ = self.conn.destroy_window(self.win);
        // Once the server answers, it has sent all this drag sent (its last
        // `XdndLeave`, say) to the windows it went to, and its selection is
        // gone: what a drop target sees of it from there on comes after that.
        self.answered();
        self.holding = None;
    }

    /// Waits until the X server did all that was asked of it so far.
    fn answered(&self) {
        if let Ok(c) = self.conn.get_input_focus() {
            let _ = c.reply();
        }
    }

    fn events(&mut self, cmds: &Receiver<Cmd>, wake: &Wake) {
        let started = Instant::now();
        let mut since = Instant::now();
        loop {
            match cmds.try_recv() {
                Ok(Cmd::Cancel) => self.cancel(&mut since),
                Ok(Cmd::Pressed) => self.pressed = Some(Instant::now()),
                Ok(Cmd::Ready) => {
                    self.ready = true;
                    if let Phase::Waiting(time) = self.phase {
                        (self.log)(format_args!("drag: the files are in; dropping"));
                        self.drop_or_leave(time, &mut since);
                    }
                }
                Err(TryRecvError::Empty) => {}
                // The sink forgot this drag (dropped): run it to its end.
                Err(TryRecvError::Disconnected) => {}
            }
            if self.off.load(Ordering::SeqCst)
                && matches!(self.phase, Phase::Armed | Phase::Dragging)
            {
                self.cancel(&mut since);
            }
            self.let_go();
            let waited = since.elapsed();
            match self.phase {
                Phase::Armed if started.elapsed() >= PRESS_WAIT => {
                    (self.log)(format_args!(
                        "drag: the button-down did not come; drag called off"
                    ));
                    self.took(false);
                    return;
                }
                Phase::Cancelled if waited >= RELEASE_WAIT => return,
                Phase::Done => return,
                _ => {}
            }
            if let Some(t) = self.awaiting
                && (t.elapsed() >= STATUS_WAIT
                    || self.release.is_some_and(|r| r.1.elapsed() >= STATUS_WAIT))
            {
                self.awaiting = None;
                self.unanswered = 0;
                if let Some((time, _)) = self.release.take() {
                    self.drop_or_leave(time, &mut since);
                } else {
                    self.send_pending();
                }
            }
            let ev = match self.conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => {
                    if self.phase == Phase::Dragging
                        && self.awaiting.is_none()
                        && self.pending.is_some()
                    {
                        self.send_pending();
                    }
                    let _ = self.conn.flush();
                    // The target may take long to say it is done: it copies
                    // the files, waits for them or asks the user.
                    let dropped = self.phase == Phase::Dropped && self.up.is_none();
                    let max = if dropped { DROPPED_POLL } else { POLL };
                    if let Err(e) = wake.wait(self.conn.stream().as_fd(), Some(max)) {
                        (self.log)(format_args!("drag: waiting for the X server: {e}"));
                        return;
                    }
                    continue;
                }
                Err(e) => {
                    (self.log)(format_args!("drag: X connection lost: {e}"));
                    return;
                }
            };
            match ev {
                XEvent::ButtonPress(e) if self.phase == Phase::Armed && e.event == self.win => {
                    if self.off.load(Ordering::SeqCst) {
                        // Its button-up comes here too, and drops nothing.
                        self.pressed = Some(Instant::now());
                        self.cancel(&mut since);
                    } else {
                        self.press(e.detail, e.time);
                    }
                }
                // Not once the button is up: it drops where that was.
                XEvent::MotionNotify(e)
                    if self.phase == Phase::Dragging && self.release.is_none() =>
                {
                    self.pending = Some((e.root_x, e.root_y, e.time));
                }
                XEvent::ButtonRelease(e)
                    if e.detail == self.button || self.phase == Phase::Cancelled =>
                {
                    if self.grab && e.detail == self.button {
                        self.up.get_or_insert_with(Instant::now);
                    }
                    match self.phase {
                        Phase::Dragging if self.release.is_some() => {}
                        Phase::Dragging => {
                            if self.pending.is_some() {
                                self.send_pending();
                            } else if self.awaiting.is_none() && !self.accepted {
                                self.ask();
                            }
                            if self.awaiting.is_some() {
                                self.release = Some((e.time, Instant::now()));
                            } else {
                                self.drop_or_leave(e.time, &mut since);
                            }
                        }
                        Phase::Cancelled => return,
                        _ => {}
                    }
                }
                XEvent::ClientMessage(e) => {
                    let d = e.data.as_data32();
                    if e.type_ == self.atoms.status && Some(d[0]) == self.target.map(|t| t.window) {
                        self.accepted = d[1] & 1 != 0;
                        self.taking.set(Some(self.accepted));
                        self.unanswered = self.unanswered.saturating_sub(1);
                        if self.unanswered > 0 {
                            // Of the position before the one let go at.
                            continue;
                        }
                        self.awaiting = None;
                        if self.ask_again() {
                            continue;
                        }
                        if let Some((time, _)) = self.release.take() {
                            self.drop_or_leave(time, &mut since);
                        }
                    } else if e.type_ == self.atoms.finished && self.phase == Phase::Dropped {
                        // Whether it took the drop is told from version 5 on.
                        let accepted = d[1] & 1 != 0 || self.target.is_some_and(|t| t.version < 5);
                        (self.log)(format_args!(
                            "drag: dropped; the target {} it",
                            if accepted { "took" } else { "declined" }
                        ));
                        self.took(accepted);
                        return;
                    }
                }
                XEvent::SelectionRequest(e) => {
                    self.answer(&e);
                    if e.target == self.atoms.uri_list && self.phase == Phase::Dragging {
                        self.listed = true;
                        self.ask_again();
                    }
                }
                // Another drag began.
                XEvent::SelectionClear(_) if self.phase == Phase::Dropped => return,
                XEvent::DestroyNotify(e)
                    if self.phase == Phase::Dropped
                        && self.target.is_some_and(|t| t.window == e.window) =>
                {
                    (self.log)(format_args!("drag: the drop target went without finishing"));
                    return;
                }
                _ => {}
            }
        }
    }

    /// Lets go of the pointer grabbed for the drag once its button is up,
    /// for clicks to go where they are made from then on. The press the core
    /// puts in may come after a quick button-up: until it and its button-up
    /// went by, at most [`RELEASE_WAIT`], the grab keeps them from the window
    /// under the pointer.
    fn let_go(&mut self) {
        let Some(up) = self.up else {
            return;
        };
        if up.elapsed() < RELEASE_WAIT {
            let Some(pressed) = self.pressed else {
                return;
            };
            if self.button_down() {
                self.again = true;
                return;
            }
            // Told of on another connection than it went in on: the X server
            // may have yet to come to it.
            if !self.again && pressed.elapsed() < PRESS_LANDS {
                return;
            }
        }
        self.up = None;
        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        self.answered();
        self.holding = None;
    }

    /// Whether the X server has the drag's button down.
    fn button_down(&self) -> bool {
        let mask = BUTTON_MASKS
            .iter()
            .find(|(b, _)| *b == self.button)
            .map_or(0, |(_, m)| *m);
        self.conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|p| u16::from(p.mask) & mask != 0)
    }

    /// How the drag ended: the target took the drop, or nothing did. Told
    /// once.
    fn took(&mut self, took: bool) {
        if self.took.is_none() {
            self.took = Some(took);
            self.kept.landed(took);
        }
    }

    /// The button went down on the press window: the drag starts.
    fn press(&mut self, button: u8, time: u32) {
        if !(1..=3).contains(&button) {
            return;
        }
        self.button = button;
        let _ = self
            .conn
            .set_selection_owner(self.win, self.atoms.selection, time);
        // Off screen, still viewable: the grab stays, and the window is not
        // what the pointer is over.
        let aux = xproto::ConfigureWindowAux::new()
            .x(i32::from(OFF_SCREEN))
            .y(i32::from(OFF_SCREEN))
            .width(1)
            .height(1);
        let _ = self.conn.configure_window(self.win, &aux);
        let _ = self.conn.flush();
        self.phase = Phase::Dragging;
        if let Ok(Ok(p)) = self.conn.query_pointer(self.root).map(|c| c.reply()) {
            self.pending = Some((p.root_x, p.root_y, time));
        }
    }

    fn cancel(&mut self, since: &mut Instant) {
        if self.phase != Phase::Dropped {
            self.took(false);
        }
        self.deciding = None;
        match self.phase {
            // The button-down is on its way: its button-up is not to drop.
            Phase::Armed if self.pressed.is_some() => self.phase = Phase::Cancelled,
            // None comes: the window goes at once, or it would take the next
            // click.
            Phase::Armed => self.phase = Phase::Done,
            Phase::Dragging => {
                self.leave();
                self.phase = Phase::Cancelled;
            }
            Phase::Waiting(_) => {
                (self.log)(format_args!(
                    "drag: called off before the files came; no drop"
                ));
                self.leave();
                // Its button is up already.
                self.phase = Phase::Done;
            }
            Phase::Dropped | Phase::Cancelled | Phase::Done => {}
        }
        *since = Instant::now();
    }

    /// The window that takes drops at root `(x, y)`: the deepest window
    /// there marked `XdndAware`, above Floe's own.
    fn find_target(&self, x: i16, y: i16) -> Option<Target> {
        let mut w = self.root;
        let mut found = None;
        for _ in 0..32 {
            let child = self
                .conn
                .translate_coordinates(self.root, w, x, y)
                .ok()?
                .reply()
                .ok()?
                .child;
            if child == x11rb::NONE || child == self.win {
                break;
            }
            w = child;
            if let Some(version) = self.aware(w) {
                found = Some((w, version));
                break;
            }
        }
        let (window, version) = found?;
        let to = self
            .conn
            .get_property(
                false,
                window,
                self.atoms.proxy,
                xproto::AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
            .filter(|&p| p != x11rb::NONE)
            .unwrap_or(window);
        Some(Target {
            window,
            to,
            version: version.min(XDND_VERSION),
        })
    }

    /// The XDND version `w` speaks, when it is XDND-aware.
    fn aware(&self, w: u32) -> Option<u32> {
        let r = self
            .conn
            .get_property(false, w, self.atoms.aware, xproto::AtomEnum::ATOM, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let v = r.value32()?.next()?;
        (v >= 3).then_some(v)
    }

    fn message(&self, t: Target, kind: u32, data: [u32; 5]) {
        let ev = xproto::ClientMessageEvent::new(32, t.window, kind, data);
        let _ = self
            .conn
            .send_event(false, t.to, xproto::EventMask::NO_EVENT, ev);
    }

    fn leave(&mut self) {
        if let Some(t) = self.target.take() {
            self.message(t, self.atoms.leave, [self.win, 0, 0, 0, 0]);
        }
        self.accepted = false;
        self.awaiting = None;
        self.unanswered = 0;
        self.listed = false;
        let _ = self.conn.flush();
    }

    /// Sends the newest position, entering the window under it first.
    fn send_pending(&mut self) {
        let Some((x, y, time)) = self.pending.take() else {
            return;
        };
        let now = self.find_target(x, y);
        if now.map(|t| t.window) != self.target.map(|t| t.window) {
            self.leave();
            if let Some(t) = now {
                self.message(
                    t,
                    self.atoms.enter,
                    [self.win, t.version << 24, self.atoms.uri_list, 0, 0],
                );
                self.target = Some(t);
                // Until its status comes.
                self.taking.set(None);
            }
        }
        if self.target.is_none() {
            self.taking.set(Some(false));
        }
        self.last = Some((x, y, time));
        self.again_there = false;
        self.ask();
    }

    /// Asks the target again at the position sent last, when it declined
    /// that one before it had the list; once there, as a target may ask for
    /// the list at each position. Whether it did.
    fn ask_again(&mut self) -> bool {
        if !self.listed || self.again_there || self.accepted || self.awaiting.is_some() {
            return false;
        }
        self.again_there = true;
        // Not known until it answers: not a no to a button-up meanwhile.
        self.taking.set(None);
        self.ask();
        self.awaiting.is_some()
    }

    /// Sends the target the position sent last, as the newest.
    fn ask(&mut self) {
        self.listed = false;
        if let (Some(t), Some((x, y, time))) = (self.target, self.last) {
            let at = ((x as u16 as u32) << 16) | (y as u16 as u32);
            self.message(
                t,
                self.atoms.position,
                [self.win, 0, at, time, self.atoms.copy],
            );
            self.awaiting = Some(Instant::now());
            self.unanswered += 1;
        }
        let _ = self.conn.flush();
    }

    /// The button went up: drop when the target accepted, else leave.
    fn drop_or_leave(&mut self, time: u32, since: &mut Instant) {
        match self.target {
            Some(_) if self.accepted && !self.ready => {
                (self.log)(format_args!(
                    "drag: let go before the files are in; the drop waits for them"
                ));
                self.phase = Phase::Waiting(time);
            }
            Some(t) if self.accepted => {
                // To hear of it when it goes; gone already, nothing took it.
                let aux = xproto::ChangeWindowAttributesAux::new()
                    .event_mask(xproto::EventMask::STRUCTURE_NOTIFY);
                let there = self.conn.change_window_attributes(t.window, &aux);
                if there.is_ok_and(|c| c.check().is_ok()) {
                    self.message(t, self.atoms.drop, [self.win, 0, time, 0, 0]);
                    let _ = self.conn.flush();
                    self.phase = Phase::Dropped;
                } else {
                    (self.log)(format_args!("drag: the drop target is gone; no drop"));
                    self.took(false);
                    self.target = None;
                    self.leave();
                    self.phase = Phase::Cancelled;
                }
            }
            _ => {
                (self.log)(format_args!(
                    "drag: let go where nothing takes files; no drop"
                ));
                self.took(false);
                self.leave();
                self.phase = Phase::Cancelled;
            }
        }
        self.deciding = None;
        *since = Instant::now();
    }

    /// Answers a request for the `XdndSelection`: the uri list, or which
    /// formats there are.
    fn answer(&self, e: &xproto::SelectionRequestEvent) {
        let property = if e.property == x11rb::NONE {
            e.target
        } else {
            e.property
        };
        let ok = if e.selection != self.atoms.selection {
            false
        } else if e.target == self.atoms.uri_list {
            self.conn
                .change_property8(
                    xproto::PropMode::REPLACE,
                    e.requestor,
                    property,
                    self.atoms.uri_list,
                    &self.list,
                )
                .is_ok()
        } else if e.target == self.atoms.targets {
            self.conn
                .change_property32(
                    xproto::PropMode::REPLACE,
                    e.requestor,
                    property,
                    xproto::AtomEnum::ATOM,
                    &[self.atoms.targets, self.atoms.uri_list],
                )
                .is_ok()
        } else {
            false
        };
        self.notify(e, ok);
    }

    /// Tells the requestor of `e` the answer is in its property (`ok`), or
    /// that there is none.
    fn notify(&self, e: &xproto::SelectionRequestEvent, ok: bool) {
        let property = if e.property == x11rb::NONE {
            e.target
        } else {
            e.property
        };
        let notify = xproto::SelectionNotifyEvent {
            response_type: xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: e.time,
            requestor: e.requestor,
            selection: e.selection,
            target: e.target,
            property: if ok { property } else { x11rb::NONE },
        };
        let _ = self
            .conn
            .send_event(false, e.requestor, xproto::EventMask::NO_EVENT, notify);
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn the_wait_for_the_cursor_starts_once_the_window_is_mapped() {
        let ms = Duration::from_millis;
        // Mapped late, by a busy X server: the pointer still has its time.
        assert_eq!(not_ready(ms(1900), ms(300)), None);
        assert!(
            not_ready(ms(1900), READY_WAIT).is_some_and(|e| e.contains("not under the cursor"))
        );
        // Mapped too late: no wait for the pointer then.
        assert!(not_ready(SHOW_WAIT, ms(0)).is_some_and(|e| e.contains("did not map")));
    }

    #[test]
    fn uri_lists_escape_what_needs_it() {
        let paths = [
            PathBuf::from("/home/u/a b.txt"),
            PathBuf::from("/tmp/café/#1%"),
            PathBuf::from(OsString::from_vec(b"/x/\xff".to_vec())),
        ];
        assert_eq!(
            format_uri_list(&paths),
            "file:///home/u/a%20b.txt\r\nfile:///tmp/caf%C3%A9/%231%25\r\nfile:///x/%FF\r\n"
        );
        assert_eq!(format_uri_list(&[]), "");
    }

    #[test]
    fn the_drag_button_is_the_lowest_of_the_first_three_down() {
        assert_eq!(held_button(0), None);
        // Shift and Button4 are not drag buttons.
        assert_eq!(held_button(1 | 1 << 11), None);
        assert_eq!(held_button(1 << 8), Some(1));
        assert_eq!(held_button(1 << 10), Some(3));
        assert_eq!(held_button(1 << 9 | 1 << 10), Some(2));
        assert_eq!(held_button(1 << 8 | 1 << 10 | 4), Some(1));
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore]
    fn a_drag_called_off_before_its_press_takes_no_click_and_after_it_the_button_up() {
        let (c, screen) = RustConnection::connect(None).unwrap();
        let root = c.setup().roots[screen].root;
        let win = c.generate_id().unwrap();
        c.create_window(
            0,
            win,
            root,
            0,
            0,
            400,
            400,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            0,
            &xproto::CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(xproto::EventMask::BUTTON_PRESS | xproto::EventMask::BUTTON_RELEASE),
        )
        .unwrap();
        c.map_window(win).unwrap();
        c.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, root, 100, 100, 0)
            .unwrap();
        c.get_input_focus().unwrap().reply().unwrap();
        let button = |down| {
            let kind = if down {
                xproto::BUTTON_PRESS_EVENT
            } else {
                xproto::BUTTON_RELEASE_EVENT
            };
            c.xtest_fake_input(kind, 1, 0, root, 0, 0, 0).unwrap();
            c.flush().unwrap();
        };
        let selection = Atoms::new(&c).unwrap().selection;
        let heard = || {
            thread::sleep(Duration::from_millis(200));
            let mut n = 0;
            while let Some(e) = c.poll_for_event().unwrap() {
                n += i32::from(matches!(
                    e,
                    XEvent::ButtonPress(_) | XEvent::ButtonRelease(_)
                ));
            }
            n
        };
        for pressed in [false, true] {
            let mut sink = X11Sink::new(|a| eprintln!("{a}"));
            sink.begin(vec!["/tmp/x".into()]).unwrap();
            if pressed {
                button(true);
                sink.pressed(1);
            }
            sink.cancel();
            thread::sleep(Duration::from_millis(100));
            if pressed {
                button(false);
                assert_eq!(heard(), 0, "the drag's own click");
            }
            button(true);
            button(false);
            assert_eq!(heard(), 2, "the next click, pressed {pressed}");
        }

        // Called off while it begins, which gives up then.
        let mut sink = X11Sink::new(|a| eprintln!("{a}"));
        sink.watch(Arc::new(AtomicBool::new(true)));
        sink.begin(vec!["/tmp/x".into()]).unwrap_err();
        button(true);
        button(false);
        assert_eq!(heard(), 2, "the next click");

        // Called off as its window is up, before `cancel`: a press right
        // after starts no drag, wherever it goes.
        for _ in 0..50 {
            let off = Arc::new(AtomicBool::new(false));
            sink.watch(off.clone());
            sink.begin(vec!["/tmp/x".into()]).unwrap();
            off.store(true, Ordering::SeqCst);
            button(true);
            thread::sleep(Duration::from_millis(40));
            let owner = c.get_selection_owner(selection).unwrap();
            assert_eq!(owner.reply().unwrap().owner, x11rb::NONE, "no drag");
            button(false);
            sink.cancel();
            heard();
            button(true);
            button(false);
            assert_eq!(heard(), 2, "the next click, whole");
        }
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore]
    fn a_drag_that_did_not_begin_takes_no_click() {
        let (c, screen) = RustConnection::connect(None).unwrap();
        let root = c.setup().roots[screen].root;
        let win = c.generate_id().unwrap();
        c.create_window(
            0,
            win,
            root,
            0,
            0,
            400,
            400,
            0,
            xproto::WindowClass::INPUT_ONLY,
            0,
            &xproto::CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(xproto::EventMask::BUTTON_PRESS),
        )
        .unwrap();
        c.map_window(win).unwrap();
        c.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, root, 100, 100, 0)
            .unwrap();
        let mut sink = X11Sink::new(|a| eprintln!("{a}"));
        sink.watch(Arc::new(AtomicBool::new(true)));
        let mut lost = 0;
        for _ in 0..200 {
            sink.begin(vec!["/tmp/x".into()]).unwrap_err();
            for kind in [xproto::BUTTON_PRESS_EVENT, xproto::BUTTON_RELEASE_EVENT] {
                c.xtest_fake_input(kind, 1, 0, root, 0, 0, 0).unwrap();
            }
            c.get_input_focus().unwrap().reply().unwrap();
            lost += i32::from(c.poll_for_event().unwrap().is_none());
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(lost, 0, "of 200 clicks");
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore]
    fn the_press_starts_the_drag_wherever_the_cursor_goes_as_it_begins() {
        let (c, screen) = RustConnection::connect(None).unwrap();
        let (root, right) = {
            let s = &c.setup().roots[screen];
            (s.root, s.width_in_pixels as i16 - 1)
        };
        let selection = Atoms::new(&c).unwrap().selection;
        let fake = |kind, detail, x| {
            c.xtest_fake_input(kind, detail, 0, root, x, 300, 0)
                .unwrap();
            c.get_input_focus().unwrap().reply().unwrap();
        };
        for step in 0..100 {
            // Where the cursor is kept while it is on the server, until the
            // injector puts it at the border.
            fake(xproto::MOTION_NOTIFY_EVENT, 0, right);
            let mut sink = X11Sink::new(|a| eprintln!("{a}"));
            thread::scope(|s| {
                let begun = s.spawn(|| sink.begin(vec!["/tmp/x".into()]));
                thread::sleep(Duration::from_micros(step * 30));
                fake(xproto::MOTION_NOTIFY_EVENT, 0, 0);
                begun.join().unwrap().unwrap();
            });
            fake(xproto::BUTTON_PRESS_EVENT, 1, 0);
            sink.pressed(1);
            thread::sleep(Duration::from_millis(30));
            let owner = c.get_selection_owner(selection).unwrap().reply().unwrap();
            sink.cancel();
            fake(xproto::BUTTON_RELEASE_EVENT, 1, 0);
            assert_ne!(owner.owner, x11rb::NONE, "no drag, step {step}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A window that takes file drags and never finishes one, at the top
    /// left of the screen with the pointer on it. The button is down already,
    /// pressed where no window took it, as the capture leaves it.
    struct Slow {
        c: RustConnection,
        root: u32,
        win: u32,
        atoms: Atoms,
    }

    impl Slow {
        fn open() -> Slow {
            let (c, screen) = RustConnection::connect(None).unwrap();
            let root = c.setup().roots[screen].root;
            let atoms = Atoms::new(&c).unwrap();
            let win = c.generate_id().unwrap();
            c.create_window(
                0,
                win,
                root,
                0,
                0,
                400,
                400,
                0,
                xproto::WindowClass::INPUT_OUTPUT,
                0,
                &xproto::CreateWindowAux::new().override_redirect(1),
            )
            .unwrap();
            c.change_property32(
                xproto::PropMode::REPLACE,
                win,
                atoms.aware,
                xproto::AtomEnum::ATOM,
                &[XDND_VERSION],
            )
            .unwrap();
            c.map_window(win).unwrap();
            c.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, root, 100, 100, 0)
                .unwrap();
            let slow = Slow {
                c,
                root,
                win,
                atoms,
            };
            slow.button(true);
            slow.c.get_input_focus().unwrap().reply().unwrap();
            thread::sleep(Duration::from_millis(50));
            let mask = xproto::EventMask::BUTTON_PRESS | xproto::EventMask::BUTTON_RELEASE;
            let aux = xproto::ChangeWindowAttributesAux::new().event_mask(mask);
            slow.c.change_window_attributes(win, &aux).unwrap();
            slow.c.get_input_focus().unwrap().reply().unwrap();
            slow
        }

        fn button(&self, down: bool) {
            let kind = if down {
                xproto::BUTTON_PRESS_EVENT
            } else {
                xproto::BUTTON_RELEASE_EVENT
            };
            self.c
                .xtest_fake_input(kind, 1, 0, self.root, 0, 0, 0)
                .unwrap();
            self.c.flush().unwrap();
        }

        /// Takes the drag for 300 ms: how many clicks and button-ups came
        /// here, and whether the drop did.
        fn heard(&self) -> (i32, bool) {
            let (mut n, mut dropped) = (0, false);
            let until = Instant::now() + Duration::from_millis(300);
            while Instant::now() < until {
                let Some(e) = self.c.poll_for_event().unwrap() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                match e {
                    XEvent::ButtonPress(_) | XEvent::ButtonRelease(_) => n += 1,
                    XEvent::ClientMessage(m) if m.type_ == self.atoms.position => {
                        let from = m.data.as_data32()[0];
                        let data = [self.win, 1, 0, 0, self.atoms.copy];
                        let ev = xproto::ClientMessageEvent::new(32, from, self.atoms.status, data);
                        self.c
                            .send_event(false, from, xproto::EventMask::NO_EVENT, ev)
                            .unwrap();
                        self.c.flush().unwrap();
                    }
                    XEvent::ClientMessage(m) => dropped |= m.type_ == self.atoms.drop,
                    _ => {}
                }
            }
            (n, dropped)
        }
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore]
    fn clicks_go_through_while_the_target_of_a_servers_drag_copies() {
        // The core's press goes in before the real button-up, or after it.
        for early in [false, true] {
            let to = Slow::open();
            let mut sink = X11Sink::grabbing(|a| eprintln!("{a}"));
            sink.begin(vec!["/tmp/x".into()]).unwrap();
            let mut dropped = false;
            if early {
                to.button(false);
                let (n, d) = to.heard();
                assert_eq!(n, 0, "the real button-up");
                dropped |= d;
                to.button(true);
            }
            sink.pressed(1);
            sink.files_in();
            let (n, d) = to.heard();
            assert_eq!(n, 0, "the press put in");
            dropped |= d;
            to.button(false);
            let (n, d) = to.heard();
            assert_eq!(n, 0, "the button-up that drops");
            assert!(dropped | d, "dropped, early {early}");
            to.button(true);
            to.button(false);
            assert_eq!(to.heard().0, 2, "the next click, early {early}");
            sink.cancel();
        }
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore]
    fn a_servers_drag_begins_as_soon_as_the_pointer_is_let_go_of() {
        // An X server with no program left starts anew.
        let (c, screen) = RustConnection::connect(None).unwrap();
        let root = c.setup().roots[screen].root;
        let button = |kind| {
            c.xtest_fake_input(kind, 1, 0, root, 0, 0, 0).unwrap();
            c.get_input_focus().unwrap().reply().unwrap();
        };
        let (none, mode) = (xproto::EventMask::NO_EVENT, xproto::GrabMode::ASYNC);
        let mut took = Vec::new();
        for i in 0..20 {
            // The button of the drag, down already, and the capture's grab.
            button(xproto::BUTTON_PRESS_EVENT);
            let got = c
                .grab_pointer(false, root, none, mode, mode, 0u32, 0u32, 0u32)
                .unwrap();
            assert_eq!(got.reply().unwrap().status, xproto::GrabStatus::SUCCESS);
            let mut sink = X11Sink::grabbing(|a| eprintln!("{a}"));
            let (began, freed) = thread::scope(|s| {
                let begun = s.spawn(|| {
                    sink.begin(vec!["/tmp/x".into()]).unwrap();
                    Instant::now()
                });
                thread::sleep(Duration::from_micros(20_000 + i * 500));
                let freed = Instant::now();
                c.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
                c.flush().unwrap();
                (begun.join().unwrap(), freed)
            });
            took.push(began.duration_since(freed));
            sink.cancel();
            button(xproto::BUTTON_RELEASE_EVENT);
            thread::sleep(Duration::from_millis(60));
        }
        took.sort();
        eprintln!("free to begun: {took:?}");
        assert!(took[10] < Duration::from_millis(3), "{took:?}");
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore]
    fn a_drop_that_waits_goes_as_soon_as_the_files_are_in() {
        // An X server with no program left starts anew.
        let _stay = RustConnection::connect(None).unwrap();
        let mut took = Vec::new();
        for i in 0..20 {
            let to = Slow::open();
            let mut sink = X11Sink::grabbing(|a| eprintln!("{a}"));
            sink.begin(vec!["/tmp/x".into()]).unwrap();
            sink.pressed(1);
            to.heard();
            to.button(false);
            assert_eq!(to.heard(), (0, false), "the files are not in");
            thread::sleep(Duration::from_millis(i));
            let told = Instant::now();
            sink.files_in();
            loop {
                match to.c.wait_for_event().unwrap() {
                    XEvent::ClientMessage(m) if m.type_ == to.atoms.drop => break,
                    _ => {}
                }
            }
            took.push(told.elapsed());
        }
        took.sort();
        eprintln!("files in to XdndDrop: {took:?}");
        assert!(took[10] < Duration::from_millis(5), "{took:?}");
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore = "waits two minutes"]
    fn a_drop_lasts_until_its_target_finishes_or_goes() {
        // An X server with no program left starts anew.
        let _stay = RustConnection::connect(None).unwrap();
        for goes in [false, true] {
            let to = Slow::open();
            let mut sink = X11Sink::grabbing(|a| eprintln!("{a}"));
            sink.begin(vec!["/tmp/x".into()]).unwrap();
            sink.pressed(1);
            sink.files_in();
            to.heard();
            to.button(false);
            assert!(to.heard().1, "dropped");
            let owner = || {
                let c = to.c.get_selection_owner(to.atoms.selection).unwrap();
                c.reply().unwrap().owner
            };
            let from = owner();
            assert_ne!(from, x11rb::NONE);
            if goes {
                to.c.destroy_window(to.win).unwrap();
            } else {
                thread::sleep(Duration::from_secs(121));
                assert_eq!(owner(), from, "the target still copies");
                let data = [to.win, 1, to.atoms.copy, 0, 0];
                let ev = xproto::ClientMessageEvent::new(32, from, to.atoms.finished, data);
                to.c.send_event(false, from, xproto::EventMask::NO_EVENT, ev)
                    .unwrap();
            }
            to.c.flush().unwrap();
            thread::sleep(Duration::from_millis(300));
            assert_eq!(owner(), x11rb::NONE, "over, goes {goes}");
        }
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore]
    fn the_place_let_go_at_decides_and_an_old_target_that_finishes_took_it() {
        static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        // An X server with no program left starts anew.
        let _stay = RustConnection::connect(None).unwrap();
        for version in [4, XDND_VERSION] {
            let to = Slow::open();
            to.c.change_property32(
                xproto::PropMode::REPLACE,
                to.win,
                to.atoms.aware,
                xproto::AtomEnum::ATOM,
                &[version],
            )
            .unwrap();
            to.c.get_input_focus().unwrap().reply().unwrap();
            let next = |kind: u32| {
                let until = Instant::now() + Duration::from_millis(250);
                while Instant::now() < until {
                    match to.c.poll_for_event().unwrap() {
                        Some(XEvent::ClientMessage(m)) if m.type_ == kind => {
                            return Some(m.data.as_data32()[0]);
                        }
                        Some(_) => {}
                        None => thread::sleep(Duration::from_millis(1)),
                    }
                }
                None
            };
            let say = |from, kind, data| {
                let ev = xproto::ClientMessageEvent::new(32, from, kind, data);
                to.c.send_event(false, from, xproto::EventMask::NO_EVENT, ev)
                    .unwrap();
                to.c.flush().unwrap();
            };
            SAID.lock().unwrap().clear();
            let mut sink = X11Sink::grabbing(|a| SAID.lock().unwrap().push(a.to_string()));
            sink.begin(vec!["/tmp/x".into()]).unwrap();
            sink.pressed(1);
            sink.files_in();
            let from = next(to.atoms.position).expect("no position");
            // On to a place that takes the files and let go there, before
            // the answer to the place before, which takes none.
            to.c.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, to.root, 200, 200, 0)
                .unwrap();
            to.button(false);
            assert_eq!(next(to.atoms.position), Some(from));
            say(from, to.atoms.status, [to.win, 0, 0, 0, 0]);
            thread::sleep(Duration::from_millis(50));
            say(from, to.atoms.status, [to.win, 1, 0, 0, to.atoms.copy]);
            assert_eq!(next(to.atoms.drop), Some(from), "version {version}");
            say(from, to.atoms.finished, [to.win, 0, 0, 0, 0]);
            let end = if version < 5 { "took" } else { "declined" };
            thread::sleep(Duration::from_millis(200));
            let said = SAID.lock().unwrap();
            let line = said.iter().find(|l| l.contains("dropped; the target"));
            assert!(line.is_some_and(|l| l.contains(end)), "{said:?}");
        }
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore]
    fn a_servers_drag_called_off_keeps_the_button_up_to_itself() {
        let to = Slow::open();
        let mut sink = X11Sink::grabbing(|a| eprintln!("{a}"));
        sink.begin(vec!["/tmp/x".into()]).unwrap();
        sink.pressed(1);
        sink.cancel();
        assert_eq!(to.heard(), (0, false));
        to.button(false);
        assert_eq!(to.heard(), (0, false), "the button-up of the drag");
        to.button(true);
        to.button(false);
        assert_eq!(to.heard().0, 2, "the next click");
    }

    /// A target that, as GTK 3 does, asks for the list at the first position
    /// and declines every one that came before it has it.
    struct Reader {
        to: Slow,
        /// Whether it takes files at all.
        takes: bool,
        /// How long it takes for each thing it is told.
        slow: Duration,
        asked: bool,
        has: bool,
        /// Where it was asked, in order.
        at: Vec<(u32, u32)>,
        left: bool,
        dropped: Option<Instant>,
    }

    impl Reader {
        fn open(takes: bool, slow: Duration) -> Reader {
            Reader {
                to: Slow::open(),
                takes,
                slow,
                asked: false,
                has: false,
                at: Vec::new(),
                left: false,
                dropped: None,
            }
        }

        /// Answers for `ms`, or until it is dropped on or left.
        fn run(&mut self, ms: u64) {
            let (c, atoms) = (&self.to.c, &self.to.atoms);
            let until = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < until && self.dropped.is_none() && !self.left {
                let Some(e) = c.poll_for_event().unwrap() else {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                };
                match e {
                    XEvent::ClientMessage(m) if m.type_ == atoms.position => {
                        thread::sleep(self.slow);
                        let d = m.data.as_data32();
                        self.at.push((d[2] >> 16, d[2] & 0xffff));
                        if !self.asked {
                            self.asked = true;
                            let (sel, list) = (atoms.selection, atoms.uri_list);
                            c.convert_selection(self.to.win, sel, list, list, d[3])
                                .unwrap();
                        }
                        let yes = u32::from(self.takes && self.has);
                        let data = [self.to.win, yes, 0, 0, yes * atoms.copy];
                        let ev = xproto::ClientMessageEvent::new(32, d[0], atoms.status, data);
                        c.send_event(false, d[0], xproto::EventMask::NO_EVENT, ev)
                            .unwrap();
                        c.flush().unwrap();
                    }
                    XEvent::SelectionNotify(n) => self.has = n.property != x11rb::NONE,
                    XEvent::ClientMessage(m) if m.type_ == atoms.leave => self.left = true,
                    XEvent::ClientMessage(m) if m.type_ == atoms.drop => {
                        self.dropped = Some(Instant::now());
                    }
                    _ => {}
                }
            }
        }
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore]
    fn a_target_that_declines_until_it_has_the_list_gets_the_drop() {
        // An X server with no program left starts anew.
        let _stay = RustConnection::connect(None).unwrap();
        let ms = Duration::from_millis;
        // Let go as it was asked first, before it answered; and once the
        // cursor was at rest for a while.
        for (rest, slow) in [(0, 0), (0, 60), (0, 250), (300, 0), (300, 60)] {
            let how = format!("at rest {rest} ms, {slow} ms slow");
            let mut r = Reader::open(true, ms(slow));
            let mut sink = X11Sink::grabbing(|a| eprintln!("{a}"));
            sink.begin(vec!["/tmp/x".into()]).unwrap();
            sink.pressed(1);
            sink.files_in();
            r.run(rest);
            if rest > 0 {
                assert_eq!(sink.taking(), Some(true), "{how}");
            }
            r.to.button(false);
            // The cursor goes on: the drop is where the button went up.
            thread::sleep(ms(2));
            let root = r.to.root;
            r.to.c
                .xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, root, 300, 300, 0)
                .unwrap();
            r.to.c.flush().unwrap();
            r.run(1500);
            assert!(r.dropped.is_some(), "{how}: no drop");
            assert!(r.at.iter().all(|a| *a == (100, 100)), "{how}: {:?}", r.at);
        }
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore]
    fn a_target_that_takes_no_files_ends_the_drag_at_once() {
        // An X server with no program left starts anew.
        let _stay = RustConnection::connect(None).unwrap();
        for rest in [0, 300] {
            let mut r = Reader::open(false, Duration::ZERO);
            let mut sink = X11Sink::grabbing(|a| eprintln!("{a}"));
            sink.begin(vec!["/tmp/x".into()]).unwrap();
            sink.pressed(1);
            sink.files_in();
            r.run(rest);
            if rest > 0 {
                assert_eq!(sink.taking(), Some(false));
            }
            r.to.button(false);
            let up = Instant::now();
            r.run(1500);
            assert!(r.left && r.dropped.is_none(), "at rest {rest} ms");
            let took = up.elapsed();
            assert!(took < Duration::from_millis(100), "{took:?}");
            assert!(r.at.len() <= 3, "asked {} times", r.at.len());
            // For the grab to be let go of before the next press.
            thread::sleep(2 * PRESS_LANDS);
        }
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore]
    fn a_drag_called_off_is_not_asked_again_into_a_drop() {
        // An X server with no program left starts anew.
        let _stay = RustConnection::connect(None).unwrap();
        for let_go in [false, true] {
            let mut r = Reader::open(true, Duration::from_millis(60));
            let mut sink = X11Sink::grabbing(|a| eprintln!("{a}"));
            sink.begin(vec!["/tmp/x".into()]).unwrap();
            sink.pressed(1);
            sink.files_in();
            r.run(30);
            if let_go {
                r.to.button(false);
                thread::sleep(Duration::from_millis(5));
            }
            sink.cancel();
            thread::sleep(Duration::from_millis(5));
            r.to.button(false);
            r.run(500);
            assert!(r.left && r.dropped.is_none(), "let go {let_go}");
            thread::sleep(2 * PRESS_LANDS);
        }
    }

    /// Needs an X server of its own (`DISPLAY`), whose pointer it moves and
    /// clicks with.
    #[test]
    #[ignore]
    fn the_clicks_after_a_clients_drop_wait_until_it_is_decided() {
        // An X server with no program left starts anew.
        let _stay = RustConnection::connect(None).unwrap();
        for takes in [false, true] {
            let mut r = Reader::open(takes, Duration::from_millis(60));
            r.to.button(false);
            let mut sink = X11Sink::new(|a| eprintln!("{a}"));
            sink.begin(vec!["/tmp/x".into()]).unwrap();
            r.to.button(true);
            sink.pressed(1);
            thread::sleep(Duration::from_millis(20));
            r.to.button(false);
            sink.dropped();
            let over = sink.ending().expect("a client's drag tells");
            let heard = thread::spawn(move || {
                let _ = over.recv_timeout(Duration::from_secs(3));
                Instant::now()
            });
            r.run(1500);
            let heard = heard.join().unwrap();
            assert_eq!(r.dropped.is_some(), takes);
            let off = heard.max(Instant::now()) - heard;
            assert!(off < Duration::from_millis(50), "{off:?} apart");
            assert!(r.at.len() >= 2, "told before the last answer");
        }
    }
}
