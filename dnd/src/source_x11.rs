//! File drag source in an X11 session: XDND drop targets along the borders
//! that lead to clients.
//!
//! Each border gets a thin `InputOnly` override-redirect window marked
//! `XdndAware`. They are mapped only while a drag goes on (some program took
//! the `XdndSelection`, seen through XFixes) and a button is held (XInput 2
//! raw buttons), so the screen edge stays clickable otherwise. A program may
//! look at what is under the cursor but once as its drag starts, right after
//! it took the selection, and not again with the cursor at rest: so they are
//! mapped too, before any drag, while the cursor that the left button was
//! pressed with elsewhere is near them ([`Xdnd::nears`]). When a drag
//! that offers `text/uri-list` reaches a strip, the list is read from the
//! `XdndSelection` and its local paths go to the hub; `XdndStatus` accepts
//! the drag so the drag source keeps sending positions. A drop on a strip is
//! declined (`XdndFinished` not accepted): the files go to a client, not
//! here. Once the drag crossed to a client the strips decline it right
//! away, so letting go anywhere ends it without a drop (on a client, see
//! below, it is done there as a copy instead).
//!
//! On a client ([`X11Source::holding`]) the server puts the button-up in
//! right after the crossing, over the strip that declines it, so the drag
//! there ends by itself: a button still held when the cursor comes back is
//! the one of a drag the server carries in, and no Escape goes in for it.
//! The strip still takes that drag for a copy ([`takes`]): it drops there
//! and is done as the copy its files went to the client as, rather than
//! ending as a drag no one took, whose icon GTK flies back to where the
//! drag started. [`DragSource::crossed`] returns there once the X server
//! has that `XdndStatus` on its way to the drag source, before the
//! button-up the client puts in after it.
//!
//! In a Wayland session on GNOME ([`X11Source::on_xwayland`]) the strips are
//! windows on Xwayland: GNOME shows a window of a Wayland client in the dock,
//! and a client cannot ask it not to, but an override-redirect X window is
//! not shown there. GNOME puts such a window above the other windows, the
//! dock and the top bar, so the strips lie on the screen edge, and it hands a
//! Wayland drag over them on as XDND. It gives no surface to an `InputOnly`
//! window, so they are transparent 32-bit windows. The X server learns of
//! the pointer only while it is over an X window, so the raw buttons tell
//! nothing there:
//! - A client puts its strips up while the server says a button is held
//!   near the border ([`OnFiles::near`]) and for `LINGER` after, as the
//!   Wayland source does.
//! - A server sees no button. GNOME takes the `XdndSelection` when any drag
//!   starts, so the strips come up then, `SERVER_STRIP` thick. They go down
//!   when the plain pointer (no drag) comes onto one, which it does right
//!   after a drop on them, or `IDLE` after the drag started.
//! - The file list is asked for as a drag comes onto a strip (`XdndEnter`):
//!   GNOME tells where it is (`XdndPosition`) only as the mouse moves, and
//!   the drag may have started at rest there, or the cursor have gone over
//!   to a client at once, which has the moves from then on.
//! - A capture that starts takes the drag off the window it is over, and the
//!   leave comes before the capture is told of (GNOME 51; not GNOME 50). A
//!   drag called off leaves just the same, but its `XdndSelection` is gone by
//!   then. So a server asks for the `TARGETS` of a drag that left a strip,
//!   which GNOME answers by itself: refused, the drag is over at once. Given,
//!   it counts as over the strip for `LEAVE_GRACE`, unless the plain pointer
//!   or a new drag shows that it ended; once the cursor crossed, also for as
//!   long as its file list may still come. The cover comes up again in the same
//!   way when the cursor crosses right after the drag on it left.
//! - GNOME looks at what is under a drag once a frame, but starts a capture
//!   at once: a quick drag crosses without an `XdndEnter` (GNOME 51 sends
//!   none after that). So with no drag seen on the strips since one started,
//!   a server asks for the `TARGETS` as the cursor crosses, and for the files
//!   if they offer some. Only of a selection GNOME itself holds, which it lets
//!   go of as a drag ends: an X program may keep its own.
//! - Likewise an Escape pressed shortly before may be come to only after the
//!   crossing. GNOME keeps the X selection as it lets go of the drag, so no
//!   event tells: a server asks for the `TARGETS` of a drag that crossed every
//!   `ASK_EVERY` for `ASK_FOR`, and has the client call it off once refused.
//!
//! As with the Wayland source on GNOME, the server's capture cannot see the
//! held button: when the cursor crosses with a file drag seen on the strips
//! shortly before (`RECENT`) and not carried, that drag is declined. The
//! compositor's drag of a crossed drag lives on after the button-up that
//! went to the client, so `end_drag` (and such a crossing) puts up the
//! cover, one more such window over the whole screen that declines it: the
//! next button-up ends that drag there instead of dropping the files on
//! whatever is under the cursor. While the cursor is on the server the
//! cover goes down as soon as that drag ends (dropped on the cover, gone
//! from it, or its `XdndSelection` owner gone), when the plain pointer
//! comes onto it, or `SWEEP_MAX` after the cursor came back with no drag
//! over it: a click right after the drag, with no move first, goes to what
//! is below.
//! That button-up is the one of the first click back here, which would do
//! nothing else. So once the cover is told of the drag with the cursor on
//! the server, a [`StaleEscape`] ends it with Escape. (One put in on the X
//! server would reach X programs only.)
//!
//! The parts that are not X11 ([`parse_uri_list`], [`strips`]) are shared with
//! the Wayland source.

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clip::portal::{FILES_MAX, list_too_long};
use proto::wake::Wake;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event as XEvent;
use x11rb::protocol::randr;
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::source::{DECLINE_WAIT, DragSource, Edge, OnFiles, late_for};
use crate::source_wayland::{JUST_BACK, OpenEscape, StaleEscape};
use crate::{Log, Rect, Side};

/// How thick a drop target strip is, in pixels. The capture crosses on the
/// outermost pixel; a drag has to be over a strip a little before that.
pub const STRIP: i32 = 2;
/// How often the drag thread looks at what no event tells of while a drag
/// is over the strips or may come to them ([`Xdnd::rest`]).
const POLL: Duration = Duration::from_millis(20);
/// How often a client's drag thread looks for a catch-up
/// ([`OnFiles::catch_up`]) meanwhile. A press or a drag that starts wakes it
/// before, so what comes after it is told from what came before.
const CATCH_UP: Duration = Duration::from_secs(1);
/// How long the strips stay up after the last button went up, so that the
/// drop (or leave) that follows the release still reaches them.
const LINGER: Duration = Duration::from_millis(500);
/// How often mapped strips are raised again, above windows raised since.
const RAISE_EVERY: Duration = Duration::from_millis(250);
/// How near a strip, and how far from where the left button went down, the
/// cursor has to be for the strips to come up with no drag going on yet.
const NEAR: i32 = 64;
const MOVED: i32 = 8;
/// How long after `end_drag` the buttons are looked at: the raw events
/// that ended the drag reach this thread later than the hub's call.
const END_SETTLE: Duration = Duration::from_millis(150);
/// XDND protocol version spoken.
const XDND_VERSION: u32 = 5;
/// `XIAllMasterDevices`.
const ALL_MASTER_DEVICES: u16 = 1;
/// How long the next piece of a file list sent in pieces (`INCR`) may take,
/// and all of them.
const PIECE_WAIT: Duration = Duration::from_secs(2);
const PIECES_WAIT: Duration = Duration::from_secs(30);
/// How thick a server's strips are on Xwayland: its capture cannot hold
/// the cursor at the border until a file drag is reported there, so a drag
/// coming at the edge several pixels per event has to land on one before
/// it reaches the edge.
const SERVER_STRIP: i32 = 16;
/// On Xwayland, how long a server's strips stay up after a drag started
/// while neither that drag nor the plain pointer came onto them.
const IDLE: Duration = Duration::from_secs(30);
/// On Xwayland, how recently a file drag must have been on a strip for a
/// plain crossing to count as that drag's (see the module comment).
const RECENT: Duration = Duration::from_secs(3);
/// On Xwayland, how long a drag that left a server's strip, and still goes
/// on, counts as over it, and one that left the cover as not ended: the
/// crossing that took it away is told of 1 to 10 ms after the leave (see the
/// module comment).
const LEAVE_GRACE: Duration = Duration::from_millis(100);
/// On Xwayland, how often a server asks whether a drag that crossed still
/// goes on, and for how long (see the module comment).
const ASK_EVERY: Duration = Duration::from_millis(30);
const ASK_FOR: Duration = Duration::from_secs(1);
/// On Xwayland, how long the cover stays up at most while the cursor is
/// back and no drag is over it.
const SWEEP_MAX: Duration = Duration::from_secs(30);

/// The local paths of the `file:` URIs in a `text/uri-list` (RFC 2483):
/// lines end in CRLF (a bare LF is taken too), `#` starts a comment line,
/// the host is empty or `localhost`, `%XX` escapes are decoded. Other URIs
/// and relative paths are left out. One NUL byte at the end, as PCManFM
/// adds, is not part of the list.
pub fn parse_uri_list(data: &[u8]) -> Vec<PathBuf> {
    let data = data.strip_suffix(&[0]).unwrap_or(data);
    data.split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .filter(|l| !l.is_empty() && l[0] != b'#')
        .filter_map(file_uri_path)
        .collect()
}

fn file_uri_path(uri: &[u8]) -> Option<PathBuf> {
    let rest = strip_prefix_ignore_case(uri, b"file://")?;
    let path = if rest.first() == Some(&b'/') {
        rest
    } else {
        strip_prefix_ignore_case(rest, b"localhost")?
    };
    let mut out = Vec::with_capacity(path.len());
    let mut i = 0;
    while i < path.len() {
        if path[i] == b'%'
            && let Some(v) = path
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(path[i]);
            i += 1;
        }
    }
    if out.is_empty() || out[0] != b'/' || out.contains(&0) {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(out)))
}

fn strip_prefix_ignore_case<'a>(s: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    (s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix))
        .then(|| &s[prefix.len()..])
}

/// The drop target strips for `edges` on a desktop of `monitors`: along the
/// `side` border of monitor `server_monitor`, or of every monitor that lies
/// on the outer border of the desktop on that side when it is `None`.
/// Thickness `thick`, inside the monitor.
pub fn strips(edges: &[Edge], monitors: &[Rect], thick: i32) -> Vec<Rect> {
    let mut out: Vec<Rect> = Vec::new();
    let outer = |side: Side, m: &Rect| match side {
        Side::Left => monitors.iter().all(|o| o.left >= m.left),
        Side::Right => monitors.iter().all(|o| o.right <= m.right),
        Side::Top => monitors.iter().all(|o| o.top >= m.top),
        Side::Bottom => monitors.iter().all(|o| o.bottom <= m.bottom),
    };
    for e in edges {
        let chosen: Vec<&Rect> = match e.server_monitor {
            Some(i) => monitors.get(i).into_iter().collect(),
            None => monitors.iter().filter(|m| outer(e.side, m)).collect(),
        };
        for m in chosen {
            let t = thick.min(m.width()).min(m.height()).max(1);
            let r = match e.side {
                Side::Left => Rect {
                    right: m.left + t,
                    ..*m
                },
                Side::Right => Rect {
                    left: m.right - t,
                    ..*m
                },
                Side::Top => Rect {
                    bottom: m.top + t,
                    ..*m
                },
                Side::Bottom => Rect {
                    top: m.bottom - t,
                    ..*m
                },
            };
            if !out.contains(&r) {
                out.push(r);
            }
        }
    }
    out
}

/// Tells the user that the files of a drag are not sent, their list being
/// too long; what to log.
fn too_long() -> String {
    list_too_long();
    "the file list is too long".into()
}

/// What the hub asks of the source thread.
enum Cmd {
    /// Told back once the decline went out (see [`X11Source::holding`]).
    Crossed(Option<SyncSender<()>>),
    EndDrag,
    /// See [`DragSource::goes_on`].
    GoesOn,
}

/// The X11 drag source; see the module comment.
pub struct X11Source {
    log: Log,
    /// See [`X11Source::holding`].
    hold: bool,
    /// Opened by [`X11Source::on_xwayland`], not started yet.
    ready: Option<Xdnd>,
    stop: Arc<AtomicBool>,
    cmds: Option<Sender<Cmd>>,
    /// Wakes the thread for what `cmds` and `stop` carry.
    wake: Option<Arc<Wake>>,
    thread: Option<JoinHandle<()>>,
}

impl X11Source {
    pub fn new(log: Log) -> X11Source {
        X11Source {
            log,
            hold: false,
            ready: None,
            stop: Arc::new(AtomicBool::new(false)),
            cmds: None,
            wake: None,
            thread: None,
        }
    }

    /// A source on a client: never presses Escape (see the module comment).
    pub fn holding(log: Log) -> X11Source {
        let mut s = X11Source::new(log);
        s.hold = true;
        s
    }

    /// Drop targets on Xwayland for the Wayland source on GNOME (see the
    /// module comment): on a client when `hold`, else on a server, where
    /// files reported within `late_drag` after the cursor crossed still go
    /// over with it, and a drag left here ends with `escape`. `edges` number the monitors as [`monitors`] does. The
    /// edges [`DragSource::start`] is given after are not looked at; it
    /// starts the source once.
    pub fn on_xwayland(
        log: Log,
        hold: bool,
        (late_drag, escape): (Duration, Option<OpenEscape>),
        edges: &[Edge],
    ) -> Result<X11Source, String> {
        let mut x = Xdnd::open(edges, log, Some(late_drag), hold)?;
        if let Some(w) = &mut x.wayland {
            w.escape = escape.map(|open| open());
        }
        let mut s = X11Source::new(log);
        s.hold = hold;
        s.ready = Some(x);
        Ok(s)
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.cmds {
            let _ = tx.send(cmd);
        }
        self.wake();
    }

    fn wake(&self) {
        if let Some(w) = &self.wake {
            w.wake();
        }
    }
}

impl DragSource for X11Source {
    fn start(&mut self, edges: Vec<Edge>, on_files: OnFiles) -> Result<(), String> {
        self.stop();
        let x = match self.ready.take() {
            Some(x) => x,
            None => Xdnd::open(&edges, self.log, None, self.hold)?,
        };
        let wake = Arc::new(Wake::new().map_err(|e| format!("cannot wake the drag thread: {e}"))?);
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        self.cmds = Some(tx);
        self.wake = Some(wake.clone());
        let thread = thread::Builder::new()
            .name("drag-x11".into())
            .spawn(move || x.run(&stop, &rx, &wake, &on_files))
            .map_err(|e| format!("cannot start the drag thread: {e}"))?;
        self.thread = Some(thread);
        Ok(())
    }

    fn crossed(&mut self) {
        if let Some(declined) = self.crossing()
            && declined.recv_timeout(DECLINE_WAIT).is_err()
        {
            (self.log)(format_args!(
                "file drag: the drop target did not decline the drag in time"
            ));
        }
    }

    fn crossing(&mut self) -> Option<Receiver<()>> {
        if !self.hold {
            self.send(Cmd::Crossed(None));
            return None;
        }
        // On a client the button-up comes right after: the drag source has
        // to hear of the decline before it.
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(Cmd::Crossed(Some(tx)));
        Some(rx)
    }

    fn end_drag(&mut self) {
        self.send(Cmd::EndDrag);
    }

    fn goes_on(&mut self, _paths: Vec<PathBuf>) {
        self.send(Cmd::GoesOn);
    }

    fn catches_up(&self) -> bool {
        true
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.cmds = None;
        self.wake();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for X11Source {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Atoms {
    aware: u32,
    enter: u32,
    position: u32,
    status: u32,
    leave: u32,
    drop: u32,
    finished: u32,
    selection: u32,
    type_list: u32,
    copy: u32,
    uri_list: u32,
    incr: u32,
    /// Where the `text/uri-list` of a drag is put for reading.
    prop: u32,
    /// What Floe's own drag on Wayland offers too (see `crate::sink_wayland`).
    own: u32,
    targets: u32,
    /// Where the `TARGETS` of a drag that left are put.
    alive: u32,
    wm_check: u32,
}

impl Atoms {
    fn new(c: &RustConnection) -> Result<Atoms, String> {
        let names = [
            "XdndAware",
            "XdndEnter",
            "XdndPosition",
            "XdndStatus",
            "XdndLeave",
            "XdndDrop",
            "XdndFinished",
            "XdndSelection",
            "XdndTypeList",
            "XdndActionCopy",
            "text/uri-list",
            "INCR",
            "FLOE_DRAG_FILES",
            crate::sink_wayland::OWN,
            "TARGETS",
            "FLOE_DRAG_TARGETS",
            "_NET_SUPPORTING_WM_CHECK",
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
            enter: a[1],
            position: a[2],
            status: a[3],
            leave: a[4],
            drop: a[5],
            finished: a[6],
            selection: a[7],
            type_list: a[8],
            copy: a[9],
            uri_list: a[10],
            incr: a[11],
            prop: a[12],
            own: a[13],
            targets: a[14],
            alive: a[15],
            wm_check: a[16],
        })
    }
}

/// The drag over a strip now.
struct Over {
    /// The drag source's window.
    source: u32,
    /// The strip it is over.
    strip: u32,
    uri_list: bool,
    /// The `text/uri-list` was asked for.
    asked: bool,
    /// It did not come or get refused yet.
    awaited: bool,
    /// Its `text/uri-list` as far as it came, while it comes in pieces.
    pieces: Option<Pieces>,
    /// Its paths went to the hub.
    reported: bool,
    /// On a client: it crossed to the client with its files (see
    /// [`takes`]).
    carried: bool,
}

impl Over {
    /// A drag that went by the strips, `strip` among them: nothing is known
    /// of it yet.
    fn unseen(strip: u32) -> Over {
        Over {
            source: x11rb::NONE,
            strip,
            uri_list: false,
            asked: false,
            awaited: false,
            pieces: None,
            reported: false,
            carried: false,
        }
    }

    /// Still as [`Over::unseen`] made it.
    fn is_unseen(&self) -> bool {
        self.source == x11rb::NONE && !self.asked
    }
}

/// A file list coming in pieces (`INCR`): each is put in the property once
/// the one before was read, and an empty one ends them.
struct Pieces {
    list: Vec<u8>,
    started: Instant,
    /// When the last piece came.
    last: Instant,
}

impl Pieces {
    fn new() -> Pieces {
        let now = Instant::now();
        Pieces {
            list: Vec::new(),
            started: now,
            last: now,
        }
    }

    fn late(&self) -> bool {
        self.last.elapsed() >= PIECE_WAIT || self.started.elapsed() >= PIECES_WAIT
    }
}

/// What [`Xdnd::read_list`] found.
enum List {
    Whole(Vec<u8>),
    /// It comes in pieces from here on.
    InPieces,
}

/// A source on Xwayland: what its windows are drawn with and what it was
/// told (see the module comment).
struct OnWayland {
    /// The 32-bit visual and its colormap.
    visual: u32,
    colormap: u32,
    /// How long after the cursor crossed files reported still go over with
    /// it (a server).
    late_drag: Duration,
    /// The window over the whole screen that takes a stale drag (a server).
    cover: Option<u32>,
    /// Ends that drag (a server).
    escape: Option<Box<dyn StaleEscape>>,
}

/// The X side of the source thread.
struct Xdnd {
    log: Log,
    /// No Escape at `end_drag` (see [`X11Source::holding`]).
    hold: bool,
    conn: RustConnection,
    root: u32,
    atoms: Atoms,
    /// The strip windows, with where they lie.
    strips: Vec<(u32, Rect)>,
    /// The borders they lie along, and how thick they are.
    edges: Vec<Edge>,
    thick: i32,
    mapped: bool,
    /// On Xwayland (see [`X11Source::on_xwayland`]).
    wayland: Option<OnWayland>,
}

impl Xdnd {
    /// `wayland`: on Xwayland, the `late_drag` (see
    /// [`X11Source::on_xwayland`]).
    fn open(
        edges: &[Edge],
        log: Log,
        wayland: Option<Duration>,
        hold: bool,
    ) -> Result<Xdnd, String> {
        let (conn, screen) =
            RustConnection::connect(None).map_err(|e| format!("cannot open the X display: {e}"))?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn)?;
        let ext = |name| {
            conn.extension_information(name)
                .map_err(|e| e.to_string())
                .map(|i| i.is_some())
        };
        if !ext(xfixes::X11_EXTENSION_NAME)? || !ext(xinput::X11_EXTENSION_NAME)? {
            return Err("the X server lacks XFixes or XInput 2".into());
        }
        conn.xfixes_query_version(5, 0)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        conn.xinput_xi_query_version(2, 2)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        let monitors = monitors_of(&conn, root);
        let thick = if wayland.is_some() && !hold {
            SERVER_STRIP
        } else {
            STRIP
        };
        let rects = strips(edges, &monitors, thick);
        if rects.is_empty() {
            return Err("no screen border leads to a client".into());
        }
        let on_wayland = match wayland {
            Some(late_drag) => {
                let visual = conn.setup().roots[screen]
                    .allowed_depths
                    .iter()
                    .filter(|d| d.depth == 32)
                    .flat_map(|d| &d.visuals)
                    .find(|v| v.class == xproto::VisualClass::TRUE_COLOR)
                    .map(|v| v.visual_id)
                    .ok_or("the X server has no 32-bit visual")?;
                let colormap = conn.generate_id().map_err(|e| e.to_string())?;
                conn.create_colormap(xproto::ColormapAlloc::NONE, colormap, root, visual)
                    .map_err(|e| e.to_string())?;
                Some(OnWayland {
                    visual,
                    colormap,
                    late_drag,
                    cover: None,
                    escape: None,
                })
            }
            None => None,
        };
        let mut x = Xdnd {
            log,
            hold,
            conn,
            root,
            atoms,
            strips: Vec::new(),
            edges: edges.to_vec(),
            thick,
            mapped: false,
            wayland: on_wayland,
        };
        for r in rects {
            let w = x.strip_window(r).map_err(|e| e.to_string())?;
            x.strips.push((w, r));
        }
        if x.wayland.is_some() && !hold {
            let g = x
                .conn
                .get_geometry(x.root)
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| e.to_string())?;
            let all = Rect {
                left: 0,
                top: 0,
                right: i32::from(g.width),
                bottom: i32::from(g.height),
            };
            let cover = x.strip_window(all).map_err(|e| e.to_string())?;
            if let Some(w) = &mut x.wayland {
                w.cover = Some(cover);
            }
        }
        x.conn
            .xfixes_select_selection_input(
                x.root,
                x.atoms.selection,
                xfixes::SelectionEventMask::SET_SELECTION_OWNER
                    | xfixes::SelectionEventMask::SELECTION_WINDOW_DESTROY
                    | xfixes::SelectionEventMask::SELECTION_CLIENT_CLOSE,
            )
            .map_err(|e| e.to_string())?
            // From here on no drag that starts is missed.
            .check()
            .map_err(|e| e.to_string())?;
        // On Xwayland they come only while the pointer is on an X window.
        if x.wayland.is_none() {
            let mask =
                xinput::XIEventMask::RAW_BUTTON_PRESS | xinput::XIEventMask::RAW_BUTTON_RELEASE;
            x.conn
                .xinput_xi_select_events(
                    x.root,
                    &[xinput::EventMask {
                        deviceid: ALL_MASTER_DEVICES,
                        mask: vec![mask],
                    }],
                )
                .map_err(|e| e.to_string())?;
        }
        x.conn.flush().map_err(|e| e.to_string())?;
        Ok(x)
    }

    /// An unmapped override-redirect window over `r` that takes XDND drops:
    /// `InputOnly`, or on Xwayland a transparent one that also tells of the
    /// plain pointer on it.
    fn strip_window(&self, r: Rect) -> Result<u32, Box<dyn std::error::Error>> {
        let w = self.conn.generate_id()?;
        let (x, y) = (r.left as i16, r.top as i16);
        let (width, height) = (r.width() as u16, r.height() as u16);
        match &self.wayland {
            None => self.conn.create_window(
                0,
                w,
                self.root,
                x,
                y,
                width,
                height,
                0,
                xproto::WindowClass::INPUT_ONLY,
                0,
                &xproto::CreateWindowAux::new()
                    .override_redirect(1)
                    .event_mask(xproto::EventMask::PROPERTY_CHANGE),
            )?,
            Some(on) => self.conn.create_window(
                32,
                w,
                self.root,
                x,
                y,
                width,
                height,
                0,
                xproto::WindowClass::INPUT_OUTPUT,
                on.visual,
                &xproto::CreateWindowAux::new()
                    .override_redirect(1)
                    .colormap(on.colormap)
                    .border_pixel(0)
                    .background_pixel(0)
                    .event_mask(
                        xproto::EventMask::POINTER_MOTION
                            | xproto::EventMask::BUTTON_PRESS
                            | xproto::EventMask::PROPERTY_CHANGE,
                    ),
            )?,
        };
        self.conn.change_property32(
            xproto::PropMode::REPLACE,
            w,
            self.atoms.aware,
            xproto::AtomEnum::ATOM,
            &[XDND_VERSION],
        )?;
        Ok(w)
    }

    /// Puts the strips, not mapped now, where the borders are if the
    /// monitors changed.
    fn place(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let rects = strips(&self.edges, &monitors_of(&self.conn, self.root), self.thick);
        if (self.strips.iter().map(|(_, r)| r)).eq(&rects) {
            return Ok(());
        }
        (self.log)(format_args!(
            "file drag: the monitors changed: placing the drop targets again"
        ));
        for (w, _) in self.strips.drain(..) {
            self.conn.destroy_window(w)?;
        }
        for r in rects {
            let w = self.strip_window(r)?;
            self.strips.push((w, r));
        }
        if let Some(cover) = self.cover() {
            let g = self.conn.get_geometry(self.root)?.reply()?;
            let aux = xproto::ConfigureWindowAux::new()
                .width(u32::from(g.width))
                .height(u32::from(g.height));
            self.conn.configure_window(cover, &aux)?;
        }
        Ok(())
    }

    fn map(&mut self, on: bool) {
        if on
            && !self.mapped
            && let Err(e) = self.place()
        {
            (self.log)(format_args!("file drag: placing the drop targets: {e}"));
        }
        if on {
            for (w, _) in &self.strips {
                let aux = xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE);
                let _ = self.conn.configure_window(*w, &aux);
                let _ = self.conn.map_window(*w);
            }
        } else if self.mapped {
            for (w, _) in &self.strips {
                let _ = self.conn.unmap_window(*w);
            }
        }
        self.mapped = on;
        let _ = self.conn.flush();
    }

    fn pointer(&self) -> Option<(i32, i32)> {
        let p = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        Some((p.root_x.into(), p.root_y.into()))
    }

    /// Whether the cursor, `at` now, may bring a drag to a strip that starts
    /// only there. Not where the button went down on it (`from`): the window
    /// there is told that the cursor left it as the strip comes up, and GTK
    /// takes that for a click let go of elsewhere.
    fn nears(&self, from: (i32, i32), at: (i32, i32)) -> bool {
        let far = |r: &Rect, (x, y): (i32, i32)| {
            let dx = (r.left - x).max(x - (r.right - 1)).max(0);
            dx.max(r.top - y).max(y - (r.bottom - 1))
        };
        (at.0 - from.0).abs().max((at.1 - from.1).abs()) >= MOVED
            && (self.strips.iter()).any(|(_, r)| far(r, from) > 0 && far(r, at) <= NEAR)
    }

    /// Presses and lets go of Escape (XTEST), which ends a drag in GTK and
    /// Qt file managers without a drop.
    fn press_escape(&self) {
        const XK_ESCAPE: u32 = 0xff1b;
        let setup = self.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let Ok(Ok(map)) = self
            .conn
            .get_keyboard_mapping(min, max - min + 1)
            .map(|c| c.reply())
        else {
            return;
        };
        let per = usize::from(map.keysyms_per_keycode.max(1));
        let Some(i) = map.keysyms.iter().position(|&k| k == XK_ESCAPE) else {
            return;
        };
        let code = min + (i / per) as u8;
        for kind in [xproto::KEY_PRESS_EVENT, xproto::KEY_RELEASE_EVENT] {
            let _ = self
                .conn
                .xtest_fake_input(kind, code, x11rb::CURRENT_TIME, self.root, 0, 0, 0);
        }
        let _ = self.conn.flush();
        (self.log)(format_args!(
            "file drag: came back with the button held; Escape ends the local drag"
        ));
    }

    fn client_message(&self, to: u32, kind: u32, data: [u32; 5]) {
        let ev = xproto::ClientMessageEvent::new(32, to, kind, data);
        let _ = self
            .conn
            .send_event(false, to, xproto::EventMask::NO_EVENT, ev);
        let _ = self.conn.flush();
    }

    /// Tells the drag source over `strip` whether it may drop there.
    fn status(&self, over: &Over, accept: bool) {
        let (flags, action) = if accept {
            (0b11, self.atoms.copy)
        } else {
            (0b10, x11rb::NONE)
        };
        // An empty rectangle: a position for every move.
        self.client_message(
            over.source,
            self.atoms.status,
            [over.strip, flags, 0, 0, action],
        );
    }

    /// Asks for the files of the drag over a strip, once.
    fn ask(&self, o: &mut Over, time: u32) {
        if !o.uri_list || o.asked {
            return;
        }
        (o.asked, o.awaited) = (true, true);
        let (a, strip) = (&self.atoms, o.strip);
        let _ = self
            .conn
            .convert_selection(strip, a.selection, a.uri_list, a.prop, time);
        // Nothing else may go out for a while with the drag at rest.
        let _ = self.conn.flush();
    }

    /// Whether `window` is one of the window manager's: on GNOME, which holds
    /// the selection for the drags of Wayland programs.
    fn of_the_desktop(&self, window: u32) -> bool {
        let check = (self.conn)
            .get_property(
                false,
                self.root,
                self.atoms.wm_check,
                xproto::AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32()?.next());
        let client = |w: u32| w & !self.conn.setup().resource_id_mask;
        check.is_some_and(|c| client(c) == client(window))
    }

    /// Takes the types in the answer to [`Xdnd::ask_alive`] put on `window`.
    fn targets(&self, window: u32) -> Vec<u32> {
        let (a, any) = (&self.atoms, xproto::AtomEnum::ANY);
        self.conn
            .get_property(true, window, a.alive, any, 0, 1024)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    /// Asks whether the drag that left `window` still goes on: its `TARGETS`
    /// are refused once it was called off.
    fn ask_alive(&self, window: u32) {
        let a = &self.atoms;
        let time = x11rb::CURRENT_TIME;
        let _ = self
            .conn
            .convert_selection(window, a.selection, a.targets, a.alive, time);
        let _ = self.conn.flush();
    }

    /// The type list of a drag that announced more than three.
    fn type_list(&self, source: u32) -> Vec<u32> {
        self.conn
            .get_property(
                false,
                source,
                self.atoms.type_list,
                xproto::AtomEnum::ATOM,
                0,
                1024,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    /// Reads the `text/uri-list` the drag source put on `strip`, or a piece
    /// of it.
    fn read_list(&self, strip: u32) -> Result<List, String> {
        let r = self
            .conn
            .get_property(
                true,
                strip,
                self.atoms.prop,
                xproto::AtomEnum::ANY,
                0,
                (FILES_MAX / 4) as u32,
            )
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        if r.type_ == self.atoms.incr {
            return Ok(List::InPieces);
        }
        if r.bytes_after > 0 {
            return Err(too_long());
        }
        Ok(List::Whole(r.value))
    }

    /// Reads the next piece of the file list of `o`; the list once it is
    /// whole.
    fn read_piece(&self, o: &mut Over) -> Result<Option<Vec<u8>>, String> {
        let (Some(p), List::Whole(piece)) = (&mut o.pieces, self.read_list(o.strip)?) else {
            return Ok(None);
        };
        if piece.is_empty() {
            return Ok(o.pieces.take().map(|p| p.list));
        }
        if p.list.len() + piece.len() > FILES_MAX {
            return Err(too_long());
        }
        p.list.extend(piece);
        p.last = Instant::now();
        Ok(None)
    }

    /// Reports the files in `list`, that of the drag `o`.
    fn listed(&self, o: &mut Over, list: &[u8], declining: bool, on_files: &OnFiles) {
        let paths = parse_uri_list(list);
        o.awaited = false;
        if !paths.is_empty() && !declining {
            o.reported = true;
            (self.log)(format_args!(
                "file drag at the edge: {} item(s)",
                paths.len()
            ));
            on_files(paths);
        }
    }

    /// The cover, on Xwayland on a server.
    fn cover(&self) -> Option<u32> {
        self.wayland.as_ref().and_then(|w| w.cover)
    }

    /// Puts the cover up (raised) or takes it down, on Xwayland.
    fn sweep(&mut self, wl: &mut Wl, on: bool) {
        let Some(cover) = self.cover() else {
            return;
        };
        if wl.sweeping.is_some() == on {
            return;
        }
        wl.sweeping = on.then(Instant::now);
        if on {
            let aux = xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE);
            let _ = self.conn.configure_window(cover, &aux);
            let _ = self.conn.map_window(cover);
        } else {
            let _ = self.conn.unmap_window(cover);
        }
        let _ = self.conn.flush();
    }

    /// Whether the strips on Xwayland are to be up now (see the module
    /// comment); `over`: a drag is over them.
    fn wanted(&self, wl: &mut Wl, over: bool, on_files: &OnFiles) -> bool {
        let now = Instant::now();
        let since = if self.hold {
            if !on_files.near() {
                wl.quiet = false;
            } else if !wl.quiet {
                wl.wanted = Some(now);
            }
            wl.wanted
        } else {
            wl.started
        };
        strips_up(self.hold, over, since, now)
    }

    /// The server's part of a crossing on Xwayland (see the module comment):
    /// a file drag recent on the strips that did not go over with the
    /// cursor is declined and the cover comes up, for as long as the cursor
    /// is away and `SWEEP_MAX` after.
    fn watch_crossings(
        &mut self,
        wl: &mut Wl,
        over: &mut Option<Over>,
        declining: &mut bool,
        on_files: &OnFiles,
    ) {
        let Some(late_drag) = self.wayland.as_ref().map(|w| w.late_drag) else {
            return;
        };
        let n = on_files.crossings();
        if n != wl.crossings {
            wl.crossings = n;
            if just_left(wl.uncovered.take(), Instant::now()) {
                *declining = true;
                self.sweep(wl, true);
            }
            let recent = over.as_ref().is_some_and(|o| o.uri_list)
                || wl.seen.is_some_and(|t| t.elapsed() < RECENT);
            // One may have gone by the strips (see the module comment).
            let unseen = match self.strips.first() {
                Some((strip, _)) if over.is_none() && wl.left.is_none() && wl.desktops => {
                    wl.started.filter(|t| t.elapsed() < IDLE).map(|_| *strip)
                }
                _ => None,
            };
            if (recent || unseen.is_some()) && !*declining {
                wl.crossed = Some(Instant::now());
                if let Some(strip) = unseen {
                    wl.left = Some((Instant::now(), Over::unseen(strip)));
                    self.ask_alive(strip);
                }
            }
        }
        let now = Instant::now();
        if let Some((crossed, asked)) = &mut wl.carried
            && now.duration_since(*asked) >= ASK_EVERY
        {
            *asked = now;
            if now.duration_since(*crossed) >= ASK_FOR {
                wl.carried = None;
            } else if let Some((strip, _)) = self.strips.first() {
                self.ask_alive(*strip);
            }
        }
        if !just_left(wl.uncovered, now) {
            wl.uncovered = None;
        }
        let left = wl.left.as_ref().map(|(t, _)| *t);
        if wl.crossed.is_none() && left.is_some() && !just_left(left, now) {
            wl.gone(on_files);
        }
        // Files reported after the crossing still go over within this: then
        // the hub says `Crossed` first.
        let asked = over.as_ref().or(wl.left.as_ref().map(|(_, o)| o));
        let late = late_for(late_drag, asked.is_some_and(|o| o.awaited), on_files.away());
        if wl.crossed.is_some_and(|t| t.elapsed() >= late) {
            // Asked about a drag no strip saw, with no answer: there may be none.
            if wl.left.as_ref().is_some_and(|(_, o)| o.is_unseen())
                && wl.seen.is_none_or(|t| t.elapsed() >= RECENT)
            {
                wl.left = None;
                wl.crossed = None;
                return;
            }
            (self.log)(format_args!(
                "file drag: the cursor crossed without the drag; it ends here declined"
            ));
            *declining = true;
            wl.crossed = None;
            wl.gone(on_files);
            if let Some(o) = over {
                if o.reported {
                    on_files(Vec::new());
                }
                o.reported = false;
                self.status(o, false);
            }
            self.sweep(wl, true);
        }
        if on_files.away() && wl.sweeping.is_some() {
            wl.sweeping = Some(Instant::now());
        }
        let now = Instant::now();
        if wl
            .sweeping
            .is_some_and(|t| !cover_stays(on_files.away(), over.is_some(), false, t, now))
        {
            *declining = false;
            self.sweep(wl, false);
        }
    }

    /// Has Escape end the drag `over` the cover once the cursor is here: no
    /// key goes in on a client, where the cover may be told of it too. The
    /// cursor may rest since it came back: no event tells of the drag again
    /// until it moves.
    fn end_stale(&mut self, wl: &Wl, over: Option<&Over>, on_files: &OnFiles) {
        let cover = self.cover();
        if !on_files.away()
            && over.is_some_and(|o| Some(o.strip) == cover)
            && wl.touched.is_some_and(|t| t.elapsed() < JUST_BACK)
            && let Some(e) = self.wayland.as_mut().and_then(|w| w.escape.as_mut())
        {
            e.drag_seen(wl.sweeping);
        }
    }

    /// The plain pointer (no drag) moved or pressed on window `w`, on
    /// Xwayland: no drag goes on. (An enter says nothing: the X server
    /// sends one when a window comes up where it last saw the pointer.) A drag still taken as over the windows ended without
    /// a word (GNOME tells of the pointer before the leave, and nothing
    /// when the drag's program quits). The cover goes down, and so do the
    /// strips, so that a click goes to what is below them. Not while the
    /// cursor is on a client: GNOME then gives the pointer to a window that
    /// comes up under the cursor it holds at the border, the cover over a
    /// stale drag too.
    fn plain(
        &mut self,
        w: u32,
        wl: &mut Wl,
        over: &mut Option<Over>,
        declining: &mut bool,
        on_files: &OnFiles,
    ) {
        let ours = self.cover() == Some(w) || self.strips.iter().any(|(s, _)| *s == w);
        if !ours || on_files.away() || self.wayland.is_none() {
            return;
        }
        if let Some(o) = over.take()
            && o.reported
        {
            on_files(Vec::new());
        }
        wl.gone(on_files);
        wl.uncovered = None;
        *declining = false;
        self.sweep(wl, false);
        wl.started = None;
        wl.wanted = None;
        wl.quiet = self.hold;
        if self.mapped {
            self.map(false);
        }
    }

    /// The drag on the cover ended, `how`: with the cursor on the server
    /// the cover goes down now, so that the next click, moved or not, goes
    /// to what is below. On a client the cover stays for the button-up
    /// there to end the drag on it.
    fn cover_ended(&mut self, how: &str, wl: &mut Wl, declining: &mut bool, on_files: &OnFiles) {
        let Some(since) = wl.sweeping else {
            return;
        };
        if cover_stays(on_files.away(), false, true, since, Instant::now()) {
            return;
        }
        (self.log)(format_args!(
            "file drag: the drag on the cover {how}; it goes down"
        ));
        wl.seen = None;
        wl.started = None;
        *declining = false;
        self.sweep(wl, false);
    }

    /// How long the drag thread sleeps with nothing to read, `None` as long
    /// as nothing wakes it. `over`: a drag is over the strips; `ending`: one
    /// is to be ended soon, or may start (see [`Xdnd::nears`]).
    fn rest(&self, over: bool, ending: bool, wl: &Wl) -> Option<Duration> {
        let busy = self.mapped
            || over
            || ending
            || match &self.wayland {
                None => false,
                // No event comes of a button held near the border.
                Some(_) if self.hold => true,
                // Nor of a crossing, which matters while a drag was here.
                Some(_) => {
                    wl.sweeping.is_some()
                        || wl.crossed.is_some()
                        || wl.left.is_some()
                        || wl.uncovered.is_some()
                        || wl.carried.is_some()
                        || wl.seen.is_some_and(|t| t.elapsed() < RECENT)
                }
            };
        match (busy, self.hold) {
            (true, _) => Some(POLL),
            (false, true) => Some(CATCH_UP),
            (false, false) => None,
        }
    }

    fn run(mut self, stop: &AtomicBool, cmds: &Receiver<Cmd>, wake: &Wake, on_files: &OnFiles) {
        let mut over: Option<Over> = None;
        // From `crossed` until the local drag ends: every drop is declined.
        let mut declining = false;
        let mut held: u32 = 0;
        let mut released_at: Option<Instant> = None;
        let mut raised = Instant::now();
        // Where the left button went down, until a drag starts or it is up,
        // and whether the strips are up for that alone.
        let mut from: Option<(i32, i32)> = None;
        let mut early = false;
        let mut end_at: Option<Instant> = None;
        // The button of the drag to end went up: one held at `end_at` is of
        // a click after it.
        let mut let_go = false;
        let mut wl = Wl {
            crossings: on_files.crossings(),
            ..Wl::default()
        };
        // The last catch-up asked for, and the one to answer once the events
        // queued before it are handled.
        let mut asked = 0;
        let mut catching: Option<u64> = None;
        while !stop.load(Ordering::Relaxed) {
            let want = on_files.catch_up();
            if want > asked {
                asked = want;
                // The answer comes after every event the server sent before.
                let synced = match self.conn.get_input_focus() {
                    Ok(c) => c.reply().map(|_| ()).map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                };
                if let Err(e) = synced {
                    (self.log)(format_args!("file drag: X connection lost: {e}"));
                    break;
                }
                catching = Some(want);
            }
            loop {
                match cmds.try_recv() {
                    Ok(Cmd::Crossed(told)) => {
                        declining = true;
                        wl.crossed = None;
                        // The hub has its files.
                        wl.left = None;
                        if wl.desktops && !self.hold {
                            let now = Instant::now();
                            wl.carried = Some((now, now));
                        }
                        if let Some(o) = &mut over {
                            o.reported = false;
                            o.carried = self.hold && o.uri_list;
                            self.status(o, takes(o.uri_list, true, o.carried));
                        }
                        if let Some(tx) = told {
                            // Answered once the X server handled the decline
                            // sent before it.
                            if let Ok(c) = self.conn.get_input_focus() {
                                let _ = c.reply();
                            }
                            let _ = tx.send(());
                        }
                    }
                    // On a client on Xwayland the button-up went in over the
                    // strips: a drag still over them is that one, ended there
                    // declined.
                    Ok(Cmd::EndDrag) if self.wayland.is_some() && self.hold => {
                        declining = over.is_some();
                    }
                    Ok(Cmd::EndDrag) if self.wayland.is_some() => {
                        wl.carried = None;
                        declining = true;
                        self.sweep(&mut wl, true);
                    }
                    Ok(Cmd::EndDrag) => {
                        // Decided once the raw button events that led to
                        // it are in.
                        declining = true;
                        end_at = Some(Instant::now() + END_SETTLE);
                        let_go = held == 0;
                    }
                    Ok(Cmd::GoesOn) => {
                        declining = false;
                        wl.back();
                        if let Some(o) = &mut over {
                            (o.asked, o.carried) = (false, false);
                            self.ask(o, x11rb::CURRENT_TIME);
                            self.status(o, o.uri_list);
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            if self.wayland.is_some() {
                if !self.hold {
                    self.watch_crossings(&mut wl, &mut over, &mut declining, on_files);
                    self.end_stale(&wl, over.as_ref(), on_files);
                }
                let on = self.wanted(&mut wl, over.is_some(), on_files);
                if on != self.mapped {
                    self.map(on);
                    raised = Instant::now();
                    if !on && self.hold {
                        declining = false;
                    }
                } else if raised.elapsed() >= RAISE_EVERY {
                    if self.mapped {
                        self.map(true);
                    }
                    if let Some(c) = self.cover().filter(|_| wl.sweeping.is_some()) {
                        let aux =
                            xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE);
                        let _ = self.conn.configure_window(c, &aux);
                        let _ = self.conn.flush();
                    }
                    raised = Instant::now();
                }
            } else {
                if end_at.is_some_and(|t| Instant::now() >= t) {
                    end_at = None;
                    if let_go {
                        // The button went up while on the client: the file
                        // manager dropped on a strip, which declined it.
                        declining = over.is_some();
                    } else if !self.hold {
                        // Back on the server with the button still held: the
                        // drag would go on over the windows here. Escape ends
                        // it in the file manager.
                        self.press_escape();
                    }
                }
                if self.mapped && held == 0 && over.is_none() && !declining {
                    if released_at.is_some_and(|t| t.elapsed() >= LINGER) {
                        self.map(false);
                        released_at = None;
                    }
                } else if self.mapped && raised.elapsed() >= RAISE_EVERY {
                    self.map(true);
                    raised = Instant::now();
                } else if !self.mapped
                    && let Some(from) = from
                    && self.pointer().is_some_and(|at| self.nears(from, at))
                {
                    self.map(true);
                    raised = Instant::now();
                    early = true;
                }
            }
            let ev = match self.conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => {
                    if let Some(o) = &mut over
                        && o.pieces.as_ref().is_some_and(Pieces::late)
                    {
                        o.pieces = None;
                        (self.log)(format_args!(
                            "file drag: the drag source stopped sending its file list"
                        ));
                    }
                    // The rest of a list still coming is reported before.
                    if over.as_ref().is_none_or(|o| o.pieces.is_none())
                        && let Some(n) = catching.take()
                    {
                        on_files.caught_up(n);
                    }
                    let ending = end_at.is_some() || from.is_some();
                    let rest = self.rest(over.is_some(), ending, &wl);
                    if let Err(e) = wake.wait(self.conn.stream().as_fd(), rest) {
                        (self.log)(format_args!("file drag: waiting for the X server: {e}"));
                        break;
                    }
                    continue;
                }
                Err(e) => {
                    (self.log)(format_args!("file drag: X connection lost: {e}"));
                    break;
                }
            };
            match ev {
                XEvent::XfixesSelectionNotify(e) if e.selection == self.atoms.selection => {
                    // A drag starts (or a new one: the owner is set anew).
                    if e.owner == x11rb::NONE
                        || e.subtype != xfixes::SelectionEvent::SET_SELECTION_OWNER
                    {
                        // Its owner is gone: no drag goes on. A program that
                        // ended in the middle of one sends no leave.
                        if self.wayland.is_none()
                            && let Some(o) = over.take()
                        {
                            if o.reported {
                                on_files(Vec::new());
                            }
                            if held == 0 {
                                declining = false;
                            }
                        }
                        self.cover_ended("lost its owner", &mut wl, &mut declining, on_files);
                        continue;
                    }
                    if self.wayland.is_some() {
                        wl.gone(on_files);
                        wl.uncovered = None;
                        wl.carried = None;
                        if !self.hold {
                            wl.started = Some(Instant::now());
                            wl.desktops = self.of_the_desktop(e.owner);
                        }
                    } else if held > 0 {
                        self.map(true);
                        raised = Instant::now();
                        from = None;
                        early = false;
                    }
                }
                XEvent::XinputRawButtonPress(e) if e.detail <= 3 => {
                    held += 1;
                    released_at = None;
                    if e.detail == 1 {
                        from = self.pointer();
                    }
                }
                XEvent::XinputRawButtonRelease(e) if e.detail <= 3 => {
                    held = held.saturating_sub(1);
                    from = from.filter(|_| held > 0 && e.detail != 1);
                    if early && from.is_none() {
                        // No drag started: what is below takes clicks again.
                        self.map(false);
                        early = false;
                    }
                    if held == 0 {
                        let_go = true;
                        released_at = Some(Instant::now());
                        if over.is_none() {
                            declining = false;
                        }
                    }
                }
                XEvent::MotionNotify(xproto::MotionNotifyEvent { event: w, .. })
                | XEvent::ButtonPress(xproto::ButtonPressEvent { event: w, .. }) => {
                    self.plain(w, &mut wl, &mut over, &mut declining, on_files);
                }
                XEvent::ClientMessage(e) => {
                    let d = e.data.as_data32();
                    let strip = e.window;
                    if !self.strips.iter().any(|(w, _)| *w == strip) && self.cover() != Some(strip)
                    {
                        continue;
                    }
                    wl.touched = Some(Instant::now());
                    if e.type_ == self.atoms.enter {
                        let types = if d[1] & 1 != 0 {
                            self.type_list(d[0])
                        } else {
                            d[2..5].to_vec()
                        };
                        if let Some(o) = over.take().filter(|o| o.reported) {
                            let _ = o;
                            on_files(Vec::new());
                        }
                        wl.gone(on_files);
                        // Floe's own drag on Wayland is declined.
                        over = Some(Over {
                            source: d[0],
                            strip,
                            uri_list: types.contains(&self.atoms.uri_list)
                                && !types.contains(&self.atoms.own),
                            asked: false,
                            awaited: false,
                            pieces: None,
                            reported: false,
                            carried: false,
                        });
                        // GNOME may tell of no move after this (see the module
                        // comment).
                        if self.wayland.is_some()
                            && !declining
                            && let Some(o) = &mut over
                        {
                            self.ask(o, x11rb::CURRENT_TIME);
                        }
                    } else if e.type_ == self.atoms.position {
                        let Some(o) = over.as_mut().filter(|o| o.source == d[0]) else {
                            continue;
                        };
                        o.strip = strip;
                        if !declining {
                            self.ask(o, d[3]);
                        }
                        if o.uri_list && !declining {
                            wl.seen = Some(Instant::now());
                        }
                        let accept = takes(o.uri_list, declining, o.carried);
                        let o = over.as_ref().expect("set above");
                        self.status(o, accept);
                    } else if e.type_ == self.atoms.leave {
                        if let Some(o) = over.take() {
                            if o.uri_list && !declining {
                                wl.seen = Some(Instant::now());
                            }
                            let waits = o.reported || o.asked && !declining;
                            if waits && self.wayland.is_some() && !self.hold {
                                wl.left = Some((Instant::now(), o));
                                self.ask_alive(strip);
                            } else if o.reported {
                                on_files(Vec::new());
                            }
                        }
                        // Let go of on the strip that declined it: the next
                        // drag is another.
                        if self.wayland.is_none() && held == 0 {
                            declining = false;
                        }
                        // The cover lies over everything: a drag leaves it
                        // when it ends there declined.
                        if self.cover() == Some(strip) {
                            let up = wl.sweeping.is_some();
                            self.cover_ended("ended", &mut wl, &mut declining, on_files);
                            if up && wl.sweeping.is_none() {
                                wl.uncovered = Some(Instant::now());
                                self.ask_alive(strip);
                            }
                        }
                    } else if e.type_ == self.atoms.drop {
                        if let Some(o) = over.take() {
                            let taken = takes(o.uri_list, true, o.carried);
                            (self.log)(format_args!(
                                "file drag: dropped on the {}{}",
                                if self.cover() == Some(strip) {
                                    "cover"
                                } else {
                                    "border strip"
                                },
                                if taken {
                                    " after its files went to the client: done as a copy"
                                } else if declining {
                                    "; declined"
                                } else {
                                    " before it was declined; declined"
                                }
                            ));
                            // Never a drop here: the files go to a client.
                            let (flags, action) = if taken {
                                (1, self.atoms.copy)
                            } else {
                                (0, x11rb::NONE)
                            };
                            self.client_message(
                                o.source,
                                self.atoms.finished,
                                [strip, flags, action, 0, 0],
                            );
                            if o.reported {
                                on_files(Vec::new());
                            }
                        }
                        if self.wayland.is_some() {
                            // That drag is over.
                            wl.seen = None;
                            wl.started = None;
                            declining = false;
                            self.sweep(&mut wl, false);
                        } else if held == 0 {
                            declining = false;
                        }
                    }
                }
                XEvent::SelectionNotify(e) if e.target == self.atoms.targets => {
                    if e.property == x11rb::NONE {
                        // Called off, not taken away by a crossing.
                        wl.gone(on_files);
                        wl.uncovered = None;
                        if wl.desktops {
                            wl.crossed = None;
                        }
                        if let Some((crossed, _)) = wl.carried.take() {
                            (self.log)(format_args!(
                                "file drag: called off here as it crossed, seen {} ms after",
                                crossed.elapsed().as_millis()
                            ));
                            on_files.called_off();
                        }
                        continue;
                    }
                    let types = self.targets(e.requestor);
                    let Some((_, o)) = wl.left.as_mut().filter(|(_, o)| !o.asked) else {
                        continue;
                    };
                    o.uri_list =
                        types.contains(&self.atoms.uri_list) && !types.contains(&self.atoms.own);
                    if o.uri_list {
                        self.ask(o, x11rb::CURRENT_TIME);
                    } else {
                        // No files: it stays here, as any other drag.
                        wl.left = None;
                        wl.crossed = None;
                    }
                }
                XEvent::SelectionNotify(e) if e.property == self.atoms.prop => {
                    let Some(o) = wl.asker(&mut over, e.requestor) else {
                        continue;
                    };
                    match self.read_list(e.requestor) {
                        Ok(List::Whole(list)) => {
                            self.listed(o, &list, declining, on_files);
                            wl.list_came();
                        }
                        Ok(List::InPieces) => o.pieces = Some(Pieces::new()),
                        Err(why) => {
                            o.awaited = false;
                            (self.log)(format_args!("file drag: {why}"));
                        }
                    }
                }
                XEvent::PropertyNotify(e)
                    if e.atom == self.atoms.prop && e.state == xproto::Property::NEW_VALUE =>
                {
                    let Some(o) = wl.asker(&mut over, e.window).filter(|o| o.pieces.is_some())
                    else {
                        continue;
                    };
                    match self.read_piece(o) {
                        Ok(Some(list)) => {
                            self.listed(o, &list, declining, on_files);
                            wl.list_came();
                        }
                        Ok(None) => {}
                        Err(why) => {
                            (o.pieces, o.awaited) = (None, false);
                            (self.log)(format_args!("file drag: {why}"));
                        }
                    }
                }
                XEvent::SelectionNotify(e) => {
                    // The source refused the conversion: not files after all.
                    if let Some(o) = wl.asker(&mut over, e.requestor) {
                        o.awaited = false;
                    }
                }
                _ => {}
            }
        }
        // Nothing more comes from here.
        on_files.caught_up(u64::MAX);
        self.map(false);
        for (w, _) in &self.strips {
            let _ = self.conn.destroy_window(*w);
        }
        if let Some(on) = &self.wayland {
            if let Some(c) = on.cover {
                let _ = self.conn.destroy_window(c);
            }
            let _ = self.conn.free_colormap(on.colormap);
        }
        let _ = self.conn.flush();
    }
}

/// Whether the strips take a drag over them: `XdndStatus` accepting a copy
/// and, dropped there, `XdndFinished` done. A drag `carried` to a client
/// with its files is still taken, though declined here: the button-up that
/// comes right after the crossing drops it on the strip, and it is done as
/// the copy it was on the client. Refused, or dropped and not done, GTK
/// would fly its icon back to where it started, on the screen the cursor
/// just left.
fn takes(uri_list: bool, declining: bool, carried: bool) -> bool {
    uri_list && (!declining || carried)
}

/// Whether the strips on Xwayland are up at `now`: a drag is `over` them,
/// or `since` is when a client last heard a drag may be on its way (up for
/// `LINGER` after) or a server saw a drag start (up for `IDLE` after).
fn strips_up(hold: bool, over: bool, since: Option<Instant>, now: Instant) -> bool {
    let keep = if hold { LINGER } else { IDLE };
    over || since.is_some_and(|t| now.duration_since(t) < keep)
}

/// Whether the cover of a server on Xwayland stays up at `now`, the cursor
/// back on the server (or the cover up) `since` then: the cursor is `away`
/// on a client, or the drag on the cover did not end (`ended`) and either is
/// `over` it or came back less than `SWEEP_MAX` ago.
fn cover_stays(away: bool, over: bool, ended: bool, since: Instant, now: Instant) -> bool {
    away || !ended && (over || now.duration_since(since) < SWEEP_MAX)
}

/// What the source on Xwayland keeps track of (see the module comment).
#[derive(Default)]
struct Wl {
    /// A client: when the server last said a drag may be on its way.
    wanted: Option<Instant>,
    /// A client: the plain pointer came onto a strip; they stay down until
    /// no drag may be on its way any more.
    quiet: bool,
    /// A server: when the drag going on started.
    started: Option<Instant>,
    /// A server: GNOME holds the selection of that drag, and lets go of it as
    /// the drag ends.
    desktops: bool,
    /// A server: when a file drag (not declined) was last over a strip.
    seen: Option<Instant>,
    /// [`OnFiles::crossings`] as last looked at.
    crossings: u64,
    /// A server: the cursor crossed while a file drag was recent: when.
    crossed: Option<Instant>,
    /// A server: since when the cover is up (or the cursor came back).
    sweeping: Option<Instant>,
    /// A server: the drag that left the strips with its files reported or
    /// still asked for, and when (see [`LEAVE_GRACE`]).
    left: Option<(Instant, Over)>,
    /// When a strip or the cover was last told of a drag.
    touched: Option<Instant>,
    /// A server: when the cover went down as the drag on it left it.
    uncovered: Option<Instant>,
    /// A server: when the drag that went over with its files crossed, and
    /// when it was last asked whether it goes on (see [`ASK_EVERY`]).
    carried: Option<(Instant, Instant)>,
}

impl Wl {
    /// The drag that left the strips is over: its files are not reported
    /// any more.
    fn gone(&mut self, on_files: &OnFiles) {
        if self.left.take().is_some_and(|(_, o)| o.reported) {
            on_files(Vec::new());
        }
    }

    /// The drag that went over with its files is back on the server and goes
    /// on, as if it started now.
    fn back(&mut self) {
        self.started = self.started.map(|_| Instant::now());
        self.carried = None;
        self.crossed = None;
        self.left = None;
    }

    /// The file list of a drag that went by the strips came: the hub has a
    /// while to take it from now on.
    fn list_came(&mut self) {
        self.crossed = self.crossed.map(|_| Instant::now());
    }

    /// The drag that `window` asked the file list of: the one over the
    /// strips, or the one that left them.
    fn asker<'a>(&'a mut self, over: &'a mut Option<Over>, window: u32) -> Option<&'a mut Over> {
        let left = self.left.as_mut().map(|(_, o)| o);
        over.as_mut().or(left).filter(|o| o.strip == window)
    }
}

/// Whether a drag that left a server's window on Xwayland at `left` may have
/// left it for the crossing seen at `now`.
fn just_left(left: Option<Instant>, now: Instant) -> bool {
    left.is_some_and(|t| now.duration_since(t) < LEAVE_GRACE)
}

/// The monitors of the display in `DISPLAY`, in the order
/// [`Edge::server_monitor`] numbers them for [`X11Source`]; none when it
/// cannot be opened.
pub fn monitors() -> Vec<Rect> {
    match RustConnection::connect(None) {
        Ok((conn, screen)) => {
            let root = conn.setup().roots[screen].root;
            monitors_of(&conn, root)
        }
        Err(_) => Vec::new(),
    }
}

/// The monitors of the display in `DISPLAY` as [`monitors`] lists them, each
/// with whether RandR marks it the primary one.
pub fn monitors_marked() -> Vec<(Rect, bool)> {
    match RustConnection::connect(None) {
        Ok((conn, screen)) => {
            let root = conn.setup().roots[screen].root;
            marked_of(&conn, root)
        }
        Err(_) => Vec::new(),
    }
}

/// The RandR monitors, or the whole root window when RandR lists none.
fn monitors_of(conn: &RustConnection, root: u32) -> Vec<Rect> {
    marked_of(conn, root).into_iter().map(|(r, _)| r).collect()
}

/// [`monitors_of`], each with whether it is the primary one.
fn marked_of(conn: &RustConnection, root: u32) -> Vec<(Rect, bool)> {
    let mut listed = Vec::new();
    if conn
        .extension_information(randr::X11_EXTENSION_NAME)
        .ok()
        .flatten()
        .is_some()
        && let Ok(Ok(m)) = randr::get_monitors(conn, root, true).map(|c| c.reply())
    {
        listed.extend(
            m.monitors
                .iter()
                .map(|m| (m.x, m.y, m.width, m.height, m.primary)),
        );
    }
    randr_monitors(&listed, || {
        let g = conn.get_geometry(root).ok()?.reply().ok()?;
        Some((g.width, g.height))
    })
}

/// RandR's monitors `(x, y, width, height, primary)` in the order it lists
/// them, the empty ones left out; with none left, the root window of
/// `root_size`, as the primary one.
fn randr_monitors(
    listed: &[(i16, i16, u16, u16, bool)],
    root_size: impl FnOnce() -> Option<(u16, u16)>,
) -> Vec<(Rect, bool)> {
    let mut out: Vec<(Rect, bool)> = listed
        .iter()
        .map(|&(x, y, w, h, primary)| {
            let r = Rect {
                left: i32::from(x),
                top: i32::from(y),
                right: i32::from(x) + i32::from(w),
                bottom: i32::from(y) + i32::from(h),
            };
            (r, primary)
        })
        .filter(|(r, _)| r.width() > 0 && r.height() > 0)
        .collect();
    if out.is_empty()
        && let Some((w, h)) = root_size()
    {
        out.push((
            Rect {
                left: 0,
                top: 0,
                right: i32::from(w),
                bottom: i32::from(h),
            },
            true,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;

    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn a_drag_carried_to_a_client_is_still_taken_for_a_copy() {
        // A file drag on its way is taken; one with no file list is not.
        assert!(takes(true, false, false));
        assert!(!takes(false, false, false));
        // Declined after the crossing: refused.
        assert!(!takes(true, true, false));
        // Its files went to a client with it: still taken, so the
        // button-up after the crossing drops it here and it is done.
        assert!(takes(true, true, true));
    }

    /// Needs an X server of its own (`DISPLAY`), whose buttons it presses.
    #[test]
    #[ignore]
    fn a_click_right_after_the_drop_is_not_taken_for_the_drag() {
        struct Here;
        impl crate::source::CursorState for Here {
            fn away(&self) -> bool {
                false
            }
            fn crossings(&self) -> u64 {
                0
            }
        }
        let (c, screen) = RustConnection::connect(None).unwrap();
        let root = c.setup().roots[screen].root;
        c.xinput_xi_query_version(2, 2).unwrap().reply().unwrap();
        let mask = xinput::EventMask {
            deviceid: ALL_MASTER_DEVICES,
            mask: vec![xinput::XIEventMask::RAW_KEY_PRESS],
        };
        c.xinput_xi_select_events(root, &[mask]).unwrap();
        let button = |down| {
            let kind = if down {
                xproto::BUTTON_PRESS_EVENT
            } else {
                xproto::BUTTON_RELEASE_EVENT
            };
            c.xtest_fake_input(kind, 1, 0, root, 0, 0, 0).unwrap();
            c.flush().unwrap();
            thread::sleep(Duration::from_millis(30));
        };
        let edge = Edge {
            side: Side::Right,
            server_monitor: None,
        };
        let mut source = X11Source::new(|a| eprintln!("{a}"));
        source
            .start(vec![edge], OnFiles::new(Box::new(|_| {}), Arc::new(Here)))
            .unwrap();
        // What the button does once the drag is over, and the Escapes.
        for (after, escapes) in [(&[][..], 1), (&[false][..], 0), (&[false, true][..], 0)] {
            button(true);
            source.end_drag();
            after.iter().for_each(|&down| button(down));
            thread::sleep(END_SETTLE + Duration::from_millis(150));
            button(false);
            let mut keys = 0;
            while let Some(e) = c.poll_for_event().unwrap() {
                keys += i32::from(matches!(e, XEvent::XinputRawKeyPress(_)));
            }
            assert_eq!(keys, escapes, "{after:?}");
        }
        source.stop();
    }

    #[test]
    fn randr_monitors_keep_their_order_and_primary_mark() {
        // The primary one listed second stays second; an empty one is left out.
        let listed = [
            (-1280, 0, 1280, 1024, false),
            (0, 0, 1920, 1080, true),
            (1920, 0, 0, 0, false),
            (1920, 0, 2560, 1440, false),
        ];
        let got = randr_monitors(&listed, || unreachable!());
        assert_eq!(
            got,
            [
                (r(-1280, 0, 0, 1024), false),
                (r(0, 0, 1920, 1080), true),
                (r(1920, 0, 4480, 1440), false),
            ]
        );
        // None listed: the root window, as the primary one.
        assert_eq!(
            randr_monitors(&[], || Some((3840, 1080))),
            [(r(0, 0, 3840, 1080), true)]
        );
        assert!(randr_monitors(&[(0, 0, 0, 0, true)], || None).is_empty());
    }

    #[test]
    fn uri_lists_give_local_paths() {
        let list = b"# a comment\r\nfile:///home/u/a%20b.txt\r\nFILE://localhost/tmp/x\r\n\
            http://example.com/y\r\nfile://otherhost/z\r\nfile:///caf%C3%A9\nrelative\r\n\
            file:///bad%2\r\nfile:///nul%00\r\n";
        let got = parse_uri_list(list);
        assert_eq!(
            got,
            [
                PathBuf::from("/home/u/a b.txt"),
                PathBuf::from("/tmp/x"),
                PathBuf::from("/café"),
                PathBuf::from("/bad%2"),
            ]
        );
        assert!(parse_uri_list(b"").is_empty());
        assert!(parse_uri_list(b"file://").is_empty());
        assert!(parse_uri_list(b"file://localhost").is_empty());
        // PCManFM ends its list with a NUL byte; a NUL anywhere else still
        // leaves that line out.
        assert_eq!(
            parse_uri_list(b"file:///home/u/a.txt\r\nfile:///home/u/b%20c.txt\0"),
            [
                PathBuf::from("/home/u/a.txt"),
                PathBuf::from("/home/u/b c.txt")
            ]
        );
        assert_eq!(
            parse_uri_list(b"file:///a\0\r\nfile:///b\r\n"),
            [PathBuf::from("/b")]
        );
    }

    #[test]
    fn non_utf8_paths_survive() {
        let got = parse_uri_list(b"file:///tmp/%FF%FE\r\n");
        assert_eq!(
            got,
            [PathBuf::from(OsString::from_vec(b"/tmp/\xff\xfe".to_vec()))]
        );
    }

    #[test]
    fn strips_lie_on_the_outer_border() {
        // Two monitors side by side, the right one lower and shorter.
        let mons = [r(0, 0, 1920, 1080), r(1920, 200, 3200, 1000)];
        let e = |side, server_monitor| Edge {
            side,
            server_monitor,
        };
        assert_eq!(
            strips(&[e(Side::Right, None)], &mons, 2),
            [r(3198, 200, 3200, 1000)]
        );
        assert_eq!(strips(&[e(Side::Left, None)], &mons, 2), [r(0, 0, 2, 1080)]);
        // Top: only the monitor reaching the top of the desktop.
        assert_eq!(strips(&[e(Side::Top, None)], &mons, 2), [r(0, 0, 1920, 2)]);
        assert_eq!(
            strips(&[e(Side::Bottom, None)], &mons, 2),
            [r(0, 1078, 1920, 1080)]
        );
        // A named monitor, even an inner border; an unknown one gives none.
        assert_eq!(
            strips(&[e(Side::Right, Some(0))], &mons, 2),
            [r(1918, 0, 1920, 1080)]
        );
        assert!(strips(&[e(Side::Right, Some(5))], &mons, 2).is_empty());
        // The same strip twice is one strip.
        assert_eq!(
            strips(&[e(Side::Right, None), e(Side::Right, Some(1))], &mons, 2).len(),
            1
        );
    }

    #[test]
    fn strips_on_xwayland_stay_up_for_a_while() {
        let t = Instant::now();
        let after = |d: Duration| t + d;
        // A client: up while a drag may come and LINGER after.
        assert!(strips_up(true, false, Some(t), after(LINGER / 2)));
        assert!(!strips_up(true, false, Some(t), after(LINGER)));
        // A server: up for IDLE after a drag started.
        assert!(strips_up(false, false, Some(t), after(LINGER)));
        assert!(!strips_up(false, false, Some(t), after(IDLE)));
        // A drag over them keeps them up; nothing at all, down.
        assert!(strips_up(false, true, None, after(IDLE)));
        assert!(!strips_up(true, false, None, t));
    }

    #[test]
    fn the_cover_goes_down_once_the_drag_on_it_ends() {
        let t = Instant::now();
        // Back on the server, the drag dropped on it, left it or lost its
        // owner: down at once, with no move of the pointer first.
        assert!(!cover_stays(false, false, true, t, t));
        assert!(!cover_stays(false, true, true, t, t));
        // On a client: up, for the button-up there to end the drag on it.
        assert!(cover_stays(true, false, true, t, t + SWEEP_MAX * 2));
        // A drag over it keeps it up.
        assert!(cover_stays(false, true, false, t, t + SWEEP_MAX * 2));
        // No word of a drag: up for a short while only.
        assert!(cover_stays(false, false, false, t, t + SWEEP_MAX / 2));
        assert!(!cover_stays(false, false, false, t, t + SWEEP_MAX));
    }

    #[test]
    fn a_crossing_soon_after_a_drag_left_may_be_why_it_left() {
        let t = Instant::now();
        assert!(just_left(Some(t), t));
        assert!(just_left(Some(t), t + LEAVE_GRACE / 2));
        assert!(!just_left(Some(t), t + LEAVE_GRACE));
        assert!(!just_left(None, t));
    }

    /// Needs an X server of its own (`DISPLAY`), whose monitors it changes.
    #[test]
    #[ignore]
    fn the_strips_come_up_where_the_monitors_are_then() {
        let edge = Edge {
            side: Side::Right,
            server_monitor: None,
        };
        let mut x = Xdnd::open(&[edge], |a| eprintln!("{a}"), None, false).unwrap();
        let whole = monitors_of(&x.conn, x.root)[0];
        // The left half of the screen, named after an atom there is.
        let half = randr::MonitorInfo {
            name: xproto::AtomEnum::STRING.into(),
            primary: false,
            automatic: false,
            x: 0,
            y: 0,
            width: (whole.width() / 2) as u16,
            height: whole.height() as u16,
            width_in_millimeters: 0,
            height_in_millimeters: 0,
            outputs: Vec::new(),
        };
        let at = |x: &Xdnd| -> Vec<(i32, i32)> {
            (x.strips.iter())
                .map(|(w, _)| x.conn.get_geometry(*w).unwrap().reply().unwrap())
                .map(|g| (i32::from(g.x), i32::from(g.height)))
                .collect()
        };
        let before = at(&x);
        assert_eq!(before, [(whole.right - STRIP, whole.height())]);
        randr::set_monitor(&x.conn, x.root, half).unwrap();
        let now = monitors_of(&x.conn, x.root);
        assert_ne!(now, [whole]);
        x.map(true);
        let want = strips(&[edge], &now, STRIP);
        let want: Vec<_> = want.iter().map(|r| (r.left, r.height())).collect();
        assert_eq!(at(&x), want);
        x.map(false);
        randr::delete_monitor(&x.conn, x.root, xproto::AtomEnum::STRING.into()).unwrap();
        x.map(true);
        assert_eq!(at(&x), before);
    }

    #[test]
    fn strips_fit_tiny_monitors() {
        let mons = [r(0, 0, 1, 1)];
        let e = Edge {
            side: Side::Left,
            server_monitor: None,
        };
        assert_eq!(strips(&[e], &mons, 2), [r(0, 0, 1, 1)]);
    }

    struct Here;

    impl crate::source::CursorState for Here {
        fn away(&self) -> bool {
            false
        }
        fn crossings(&self) -> u64 {
            0
        }
    }

    /// A program that drags files, answering by hand.
    struct Dragger {
        c: RustConnection,
        root: u32,
        win: u32,
        atoms: Atoms,
        /// Where the strip on the right border is.
        at: (i16, i16),
    }

    impl Dragger {
        fn open() -> Dragger {
            let (c, screen) = RustConnection::connect(None).unwrap();
            let s = &c.setup().roots[screen];
            let root = s.root;
            let at = (s.width_in_pixels as i16 - 1, s.height_in_pixels as i16 / 2);
            let atoms = Atoms::new(&c).unwrap();
            let win = c.generate_id().unwrap();
            let aux = xproto::CreateWindowAux::new();
            c.create_window(
                0,
                win,
                root,
                0,
                0,
                1,
                1,
                0,
                xproto::WindowClass::INPUT_ONLY,
                0,
                &aux,
            )
            .unwrap();
            Dragger {
                c,
                root,
                win,
                atoms,
                at,
            }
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

        /// The strip on the border, `None` when it is not up within
        /// `wait`.
        fn strip(&self, wait: Duration) -> Option<u32> {
            let until = Instant::now() + wait;
            loop {
                let w = self
                    .c
                    .translate_coordinates(self.root, self.root, self.at.0, self.at.1)
                    .unwrap()
                    .reply()
                    .unwrap()
                    .child;
                if w != x11rb::NONE {
                    return Some(w);
                }
                if Instant::now() >= until {
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }

        fn tell(&self, strip: u32, kind: u32, data: [u32; 5]) {
            let ev = xproto::ClientMessageEvent::new(32, strip, kind, data);
            self.c
                .send_event(false, strip, xproto::EventMask::NO_EVENT, ev)
                .unwrap();
            self.c.flush().unwrap();
        }

        /// Starts a drag of files with the button down and takes it over the
        /// strip; returns the strip and the request for the file list.
        fn drag(&self) -> (u32, xproto::SelectionRequestEvent) {
            self.button(true);
            thread::sleep(Duration::from_millis(50));
            self.c
                .set_selection_owner(self.win, self.atoms.selection, x11rb::CURRENT_TIME)
                .unwrap();
            self.c.flush().unwrap();
            let strip = self.strip(Duration::from_secs(2)).expect("no strip came");
            let a = &self.atoms;
            self.tell(
                strip,
                a.enter,
                [self.win, XDND_VERSION << 24, a.uri_list, 0, 0],
            );
            let at = (self.at.0 as u32) << 16 | self.at.1 as u32;
            self.tell(strip, a.position, [self.win, 0, at, 0, a.copy]);
            let req = self.next(|e| match e {
                XEvent::SelectionRequest(r) => Some(r),
                _ => None,
            });
            (strip, req.expect("the list was not asked for"))
        }

        /// The first event `pick` takes, `None` when none comes for 3 s.
        fn next<T>(&self, mut pick: impl FnMut(XEvent) -> Option<T>) -> Option<T> {
            let until = Instant::now() + Duration::from_secs(3);
            while Instant::now() < until {
                match self.c.poll_for_event().unwrap().map(&mut pick) {
                    Some(Some(t)) => return Some(t),
                    Some(None) => {}
                    None => thread::sleep(Duration::from_millis(1)),
                }
            }
            None
        }

        /// Leaves the strip or the cover, and answers whether the drag still
        /// goes on, as GNOME does.
        fn leave(&self, window: u32, alive: bool) {
            self.tell(window, self.atoms.leave, [self.win, 0, 0, 0, 0]);
            self.goes_on(alive);
        }

        /// Answers whether the drag goes on.
        fn goes_on(&self, alive: bool) {
            let a = &self.atoms;
            let mut req = self
                .next(|e| match e {
                    XEvent::SelectionRequest(r) if r.target == a.targets => Some(r),
                    _ => None,
                })
                .expect("not asked whether the drag goes on");
            if alive {
                let types = [a.uri_list, a.targets];
                let atom = xproto::AtomEnum::ATOM;
                let mode = xproto::PropMode::REPLACE;
                self.c
                    .change_property32(mode, req.requestor, req.property, atom, &types)
                    .unwrap();
            } else {
                req.property = x11rb::NONE;
            }
            self.notify(&req);
        }

        fn put(&self, req: &xproto::SelectionRequestEvent, bytes: &[u8]) {
            self.c
                .change_property8(
                    xproto::PropMode::REPLACE,
                    req.requestor,
                    req.property,
                    self.atoms.uri_list,
                    bytes,
                )
                .unwrap();
            self.c.flush().unwrap();
        }

        /// Answers `req` in `pieces`; false when one was not read.
        fn answer_in(&self, req: &xproto::SelectionRequestEvent, pieces: &[&[u8]]) -> bool {
            let aux = xproto::ChangeWindowAttributesAux::new()
                .event_mask(xproto::EventMask::PROPERTY_CHANGE);
            self.c
                .change_window_attributes(req.requestor, &aux)
                .unwrap();
            self.c
                .change_property32(
                    xproto::PropMode::REPLACE,
                    req.requestor,
                    req.property,
                    self.atoms.incr,
                    &[1],
                )
                .unwrap();
            self.notify(req);
            pieces.iter().chain([&&[][..]]).all(|piece| {
                let read = self.next(|e| match e {
                    XEvent::PropertyNotify(p)
                        if p.atom == req.property && p.state == xproto::Property::DELETE =>
                    {
                        Some(())
                    }
                    _ => None,
                });
                self.put(req, piece);
                read.is_some()
            })
        }

        fn notify(&self, req: &xproto::SelectionRequestEvent) {
            let ev = xproto::SelectionNotifyEvent {
                response_type: xproto::SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: req.time,
                requestor: req.requestor,
                selection: req.selection,
                target: req.target,
                property: req.property,
            };
            self.c
                .send_event(false, req.requestor, xproto::EventMask::NO_EVENT, ev)
                .unwrap();
            self.c.flush().unwrap();
        }
    }

    /// A source watching the right border, and what it reports.
    fn watching() -> (X11Source, Receiver<Vec<PathBuf>>) {
        let (tx, rx) = mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        let mut source = X11Source::new(|a| eprintln!("{a}"));
        let edge = Edge {
            side: Side::Right,
            server_monitor: None,
        };
        let report = Box::new(move |paths| {
            let _ = tx.lock().unwrap().send(paths);
        });
        source
            .start(vec![edge], OnFiles::new(report, Arc::new(Here)))
            .unwrap();
        (source, rx)
    }

    /// Needs an X server of its own (`DISPLAY`), whose buttons it presses.
    #[test]
    #[ignore]
    fn a_file_list_in_pieces_is_read_and_one_too_long_told() {
        let told = Arc::new(std::sync::Mutex::new(0));
        let t = told.clone();
        clip::files::report_to(Some(Arc::new(move |_| *t.lock().unwrap() += 1)));
        let (mut source, reports) = watching();
        let d = Dragger::open();
        let wait = Duration::from_secs(3);

        let (strip, req) = d.drag();
        let paths: Vec<PathBuf> = (0..100_000)
            .map(|i| {
                format!("/home/user/Pictures/a folder of many pictures/picture {i:06}.jpeg").into()
            })
            .collect();
        let list = clip::files::uri_list(&paths);
        assert!(d.answer_in(&req, &list.chunks(1 << 20).collect::<Vec<_>>()));
        assert!(reports.recv_timeout(wait).as_ref() == Ok(&paths));
        assert_eq!(*told.lock().unwrap(), 0);
        d.tell(strip, d.atoms.leave, [d.win, 0, 0, 0, 0]);
        assert_eq!(reports.recv_timeout(wait), Ok(vec![]));
        d.button(false);
        thread::sleep(LINGER + Duration::from_millis(200));

        let (strip, req) = d.drag();
        let mib = vec![b'a'; 1 << 20];
        let long = vec![&mib[..]; (FILES_MAX >> 20) + 1];
        d.answer_in(&req, &long);
        thread::sleep(Duration::from_millis(200));
        assert_eq!(*told.lock().unwrap(), 1);
        d.tell(strip, d.atoms.leave, [d.win, 0, 0, 0, 0]);
        d.button(false);
        assert!(reports.recv_timeout(Duration::from_millis(300)).is_err());
        clip::files::report_to(None);
        source.stop();
    }

    /// The drag threads of this process.
    fn drag_threads() -> Vec<String> {
        let mut out = Vec::new();
        for t in std::fs::read_dir("/proc/self/task").unwrap() {
            let dir = t.unwrap().path();
            let name = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
            if name.trim() == "drag-x11" {
                out.push(dir.to_string_lossy().into_owned());
            }
        }
        out
    }

    /// How often the thread at `dir` woke up in a second.
    fn wakes(dir: &str) -> u64 {
        let count = || -> u64 {
            let status = std::fs::read_to_string(format!("{dir}/status")).unwrap();
            let line = status
                .lines()
                .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"));
            line.unwrap().trim().parse().unwrap()
        };
        let before = count();
        thread::sleep(Duration::from_secs(1));
        count() - before
    }

    /// Needs an X server of its own (`DISPLAY`), whose buttons it presses.
    #[test]
    #[ignore]
    fn the_source_sleeps_until_a_drag_starts_and_after_it() {
        let before = drag_threads();
        let (mut source, reports) = watching();
        let d = Dragger::open();
        let mut threads = drag_threads();
        threads.retain(|t| !before.contains(t));
        let [thread] = &threads[..] else {
            panic!("{threads:?}");
        };
        thread::sleep(Duration::from_millis(100));
        let n = wakes(thread);
        assert!(n < 5, "woke {n} times with no drag");
        for end in [false, true] {
            let (strip, req) = d.drag();
            d.put(&req, b"file:///tmp/a\r\n");
            d.notify(&req);
            let wait = Duration::from_secs(3);
            assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
            if end {
                // Over to a client and back: the drag ends declined.
                source.crossed();
                source.end_drag();
                d.button(false);
                d.tell(strip, d.atoms.drop, [d.win, 0, 0, 0, 0]);
                let declined = d.next(|e| match e {
                    XEvent::ClientMessage(m) if m.type_ == d.atoms.finished => {
                        Some(m.data.as_data32()[1] & 1 == 0)
                    }
                    _ => None,
                });
                assert_eq!(declined, Some(true));
            } else {
                d.tell(strip, d.atoms.leave, [d.win, 0, 0, 0, 0]);
                assert_eq!(reports.recv_timeout(wait), Ok(vec![]));
                d.button(false);
            }
            assert!(d.strip(Duration::ZERO).is_some(), "down before LINGER");
            thread::sleep(LINGER + Duration::from_millis(100));
            assert!(d.strip(Duration::ZERO).is_none(), "up after LINGER");
            let n = wakes(thread);
            assert!(n < 5, "woke {n} times after the drag");
        }
        let started = Instant::now();
        source.stop();
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    /// Needs an X server of its own (`DISPLAY`), whose buttons it presses.
    #[test]
    #[ignore]
    fn a_program_that_looks_once_as_its_drag_starts_finds_the_strip() {
        let (mut source, _reports) = watching();
        let d = Dragger::open();
        let (edge, y) = d.at;
        let to = |x: i16| {
            d.c.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, d.root, x, y, 0)
                .unwrap();
            d.c.flush().unwrap();
            thread::sleep(Duration::from_millis(100));
        };
        // Pressed at, moved to, and whether a drag that starts there finds
        // the strip, looked for but once.
        for (from, at, there) in [
            (edge - 300, edge, true),
            (edge - 300, edge - 200, false),
            (edge - 4, edge, false),
            (edge, edge, false),
        ] {
            to(from);
            d.button(true);
            thread::sleep(Duration::from_millis(50));
            to(at);
            let before = d.strip(Duration::ZERO).is_some();
            d.c.set_selection_owner(d.win, d.atoms.selection, x11rb::CURRENT_TIME)
                .unwrap();
            let found = d.strip(Duration::ZERO).is_some();
            assert_eq!(before, there, "{from} to {at}, before the drag");
            assert!(found || !there, "{from} to {at}");
            assert!(d.strip(Duration::from_secs(2)).is_some(), "{from} to {at}");
            d.button(false);
            thread::sleep(LINGER + Duration::from_millis(100));
            assert!(d.strip(Duration::ZERO).is_none(), "up after LINGER");
        }
        // With no drag they are gone as soon as the button is up.
        to(edge - 300);
        d.button(true);
        thread::sleep(Duration::from_millis(50));
        to(edge);
        assert!(d.strip(Duration::ZERO).is_some());
        d.button(false);
        thread::sleep(Duration::from_millis(50));
        assert!(d.strip(Duration::ZERO).is_none(), "up after the button");
        source.stop();
    }

    /// Needs an X server of its own (`DISPLAY`), whose buttons it presses.
    #[test]
    #[ignore]
    fn a_drag_whose_program_ended_is_over() {
        let (mut source, reports) = watching();
        let d = Dragger::open();
        let wait = Duration::from_secs(3);
        let (_, req) = d.drag();
        d.put(&req, b"file:///tmp/a\r\n");
        d.notify(&req);
        assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
        d.button(false);
        d.c.get_input_focus().unwrap().reply().unwrap();
        drop(d);
        assert_eq!(reports.recv_timeout(wait), Ok(vec![]));
        thread::sleep(LINGER + Duration::from_millis(200));
        let d = Dragger::open();
        let up = d.strip(Duration::ZERO).is_some();
        source.stop();
        assert!(!up, "a strip is still up");
    }

    /// Needs an X server (`DISPLAY`).
    #[test]
    #[ignore]
    fn a_client_with_no_drag_still_answers_catch_ups_and_crossings() {
        #[derive(Default)]
        struct Asks {
            n: std::sync::atomic::AtomicU64,
            caught: std::sync::atomic::AtomicU64,
        }
        impl crate::source::CursorState for Asks {
            fn away(&self) -> bool {
                false
            }
            fn crossings(&self) -> u64 {
                0
            }
            fn catch_up(&self) -> u64 {
                self.n.load(Ordering::SeqCst)
            }
            fn caught_up(&self, n: u64) {
                self.caught.store(n, Ordering::SeqCst);
            }
        }
        let asks = Arc::new(Asks::default());
        let mut source = X11Source::holding(|a| eprintln!("{a}"));
        let edge = Edge {
            side: Side::Right,
            server_monitor: None,
        };
        source
            .start(vec![edge], OnFiles::new(Box::new(|_| {}), asks.clone()))
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        source.crossed();
        assert!(started.elapsed() < DECLINE_WAIT);
        asks.n.store(1, Ordering::SeqCst);
        thread::sleep(CATCH_UP + Duration::from_millis(200));
        assert_eq!(asks.caught.load(Ordering::SeqCst), 1);
        source.stop();
    }

    /// Needs an X server of its own (`DISPLAY`), as Xwayland is under GNOME.
    #[test]
    #[ignore]
    fn a_drag_at_rest_on_a_strip_on_xwayland_is_seen() {
        struct Held;
        impl crate::source::CursorState for Held {
            fn away(&self) -> bool {
                false
            }
            fn crossings(&self) -> u64 {
                0
            }
        }
        let edge = Edge {
            side: Side::Right,
            server_monitor: None,
        };
        let log: Log = |a| eprintln!("{a}");
        // On a client, on a server.
        for hold in [true, false] {
            let mut source =
                X11Source::on_xwayland(log, hold, (Duration::ZERO, None), &[edge]).unwrap();
            let (tx, reports) = mpsc::channel();
            let tx = std::sync::Mutex::new(tx);
            let report = Box::new(move |paths| {
                let _ = tx.lock().unwrap().send(paths);
            });
            source
                .start(vec![edge], OnFiles::new(report, Arc::new(Held)))
                .unwrap();
            let d = Dragger::open();
            let a = &d.atoms;
            // As GNOME does for any drag; a server's strips come up then.
            d.c.set_selection_owner(d.win, a.selection, x11rb::CURRENT_TIME)
                .unwrap();
            let strip = d.strip(Duration::from_secs(2)).expect("no strip came");
            // GNOME tells where the drag is only as the mouse moves, and no more
            // once a server's cursor went over to a client.
            d.tell(
                strip,
                a.enter,
                [d.win, XDND_VERSION << 24, a.uri_list, 0, 0],
            );
            let asked = |d: &Dragger| {
                d.next(|e| match e {
                    XEvent::SelectionRequest(r) => Some(r),
                    _ => None,
                })
            };
            let entered = Instant::now();
            let req = asked(&d).expect("the list was not asked for");
            let after = entered.elapsed();
            // Not only as the strips are raised again: the button may be up then.
            assert!(after < RAISE_EVERY / 3, "asked for after {after:?}");
            d.put(&req, b"file:///tmp/a\r\n");
            d.notify(&req);
            let wait = Duration::from_secs(3);
            assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
            // Once is enough.
            let at = (d.at.0 as u32) << 16 | d.at.1 as u32;
            d.tell(strip, a.position, [d.win, 0, at, 0, a.copy]);
            assert!(asked(&d).is_none(), "asked for twice");
            source.stop();
        }
    }

    /// The cursor of a server whose source is on Xwayland.
    #[derive(Default)]
    struct Cursor {
        away: AtomicBool,
        crossings: std::sync::atomic::AtomicU64,
        called_off: std::sync::atomic::AtomicU64,
    }

    impl Cursor {
        fn set_away(&self, away: bool) {
            if !self.away.swap(away, Ordering::SeqCst) && away {
                self.crossings.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    impl crate::source::CursorState for Cursor {
        fn away(&self) -> bool {
            self.away.load(Ordering::SeqCst)
        }
        fn crossings(&self) -> u64 {
            self.crossings.load(Ordering::SeqCst)
        }
        fn called_off(&self) {
            self.called_off.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// How long after the cursor crossed files still go over with it.
    const LATE: Duration = Duration::from_millis(300);

    thread_local! {
        /// The Escapes of the source this test started last.
        static PRESSED: Arc<AtomicU32> = Arc::default();
    }

    fn presses() -> Box<dyn StaleEscape> {
        struct Presses(Arc<AtomicU32>, Option<Instant>);
        impl StaleEscape for Presses {
            fn drag_seen(&mut self, sweeping: Option<Instant>) {
                if sweeping.is_some() && self.1 != sweeping {
                    self.1 = sweeping;
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
        Box::new(Presses(PRESSED.with(Arc::clone), None))
    }

    /// A server's source on Xwayland, its cursor and what it reports.
    fn serving() -> (X11Source, Arc<Cursor>, Receiver<Vec<PathBuf>>) {
        let edge = Edge {
            side: Side::Right,
            server_monitor: None,
        };
        let log: Log = |a| eprintln!("{a}");
        let mut source =
            X11Source::on_xwayland(log, false, (LATE, Some(presses)), &[edge]).unwrap();
        let cursor = Arc::new(Cursor::default());
        let (tx, reports) = mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        let report = Box::new(move |paths| {
            let _ = tx.lock().unwrap().send(paths);
        });
        source
            .start(vec![edge], OnFiles::new(report, cursor.clone()))
            .unwrap();
        (source, cursor, reports)
    }

    /// Needs an X server of its own (`DISPLAY`), as Xwayland is under GNOME.
    #[test]
    #[ignore]
    fn a_drag_that_a_crossing_takes_off_the_strip_still_has_its_files() {
        let (mut source, cursor, reports) = serving();
        let d = Dragger::open();
        let wait = Duration::from_secs(3);
        let over = |d: &Dragger| {
            let (strip, req) = d.drag();
            d.put(&req, b"file:///tmp/a\r\n");
            d.notify(&req);
            assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
            strip
        };
        // GNOME 51: the leave, and only then the crossing.
        let strip = over(&d);
        d.leave(strip, true);
        let early = reports.recv_timeout(LEAVE_GRACE / 3);
        assert!(early.is_err(), "the files were gone before the crossing");
        cursor.set_away(true);
        source.crossed();
        // They are the hub's from then on.
        assert!(reports.recv_timeout(LEAVE_GRACE * 2).is_err());
        cursor.set_away(false);
        source.stop();
        d.button(false);

        // Thrown over: the list comes only after the crossing.
        let (mut source, cursor, reports) = serving();
        let (strip, req) = d.drag();
        d.leave(strip, true);
        cursor.set_away(true);
        d.put(&req, b"file:///tmp/a\r\n");
        d.notify(&req);
        assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
        source.crossed();
        d.button(false);
        source.stop();

        // Called off on the strip: gone at once, for a crossing right after.
        let (mut source, _cursor, reports) = serving();
        let (strip, req) = d.drag();
        d.put(&req, b"file:///tmp/a\r\n");
        d.notify(&req);
        assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
        let left = Instant::now();
        d.leave(strip, false);
        assert_eq!(reports.recv_timeout(wait), Ok(vec![]));
        assert!(left.elapsed() < LEAVE_GRACE / 2, "{:?}", left.elapsed());
        d.button(false);
        source.stop();

        // With no crossing the drag is somewhere else, after a while.
        let (mut source, _cursor, reports) = serving();
        let (strip, req) = d.drag();
        d.put(&req, b"file:///tmp/a\r\n");
        d.notify(&req);
        assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
        let left = Instant::now();
        d.leave(strip, true);
        assert_eq!(reports.recv_timeout(wait), Ok(vec![]));
        assert!(left.elapsed() >= LEAVE_GRACE);

        // The plain pointer on the strip: the drag ended, at once.
        d.tell(
            strip,
            d.atoms.enter,
            [d.win, XDND_VERSION << 24, d.atoms.uri_list, 0, 0],
        );
        let req = d.next(|e| match e {
            XEvent::SelectionRequest(r) => Some(r),
            _ => None,
        });
        let req = req.expect("the list was not asked for");
        d.put(&req, b"file:///tmp/a\r\n");
        d.notify(&req);
        assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
        let left = Instant::now();
        d.leave(strip, true);
        for x in [d.at.0 - 300, d.at.0] {
            d.c.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, d.root, x, d.at.1, 0)
                .unwrap();
        }
        d.c.flush().unwrap();
        assert_eq!(reports.recv_timeout(wait), Ok(vec![]));
        assert!(left.elapsed() < LEAVE_GRACE / 2);
        d.button(false);
        source.stop();
    }

    /// Needs an X server of its own (`DISPLAY`), as Xwayland is under GNOME.
    #[test]
    #[ignore]
    fn a_quick_drag_that_no_strip_saw_goes_over_with_its_files() {
        let wait = Duration::from_secs(3);
        let d = Dragger::open();
        let a = &d.atoms;
        // Whose selection it is, and whether the drag still goes on, if that
        // is answered.
        for (gnomes, alive) in [
            (true, Some(true)),
            (true, Some(false)),
            (true, None),
            (false, None),
        ] {
            let check = [if gnomes { d.win } else { d.root }];
            let window = xproto::AtomEnum::WINDOW;
            let mode = xproto::PropMode::REPLACE;
            d.c.change_property32(mode, d.root, a.wm_check, window, &check)
                .unwrap();
            let (mut source, cursor, reports) = serving();
            d.c.set_selection_owner(d.win, a.selection, x11rb::CURRENT_TIME)
                .unwrap();
            d.strip(wait).expect("no strip came");
            cursor.set_away(true);
            let what = format!("GNOME's {gnomes}, goes on {alive:?}");
            if !gnomes {
                // An X program keeps its selection when its drag is over.
                let asked = d.next(|e| match e {
                    XEvent::SelectionRequest(r) => Some(r.target),
                    _ => None,
                });
                assert_eq!(asked, None, "{what}");
                source.stop();
                continue;
            }
            if let Some(alive) = alive {
                d.goes_on(alive);
            }
            if alive == Some(true) {
                let req = d.next(|e| match e {
                    XEvent::SelectionRequest(r) if r.target == a.uri_list => Some(r),
                    _ => None,
                });
                let req = req.expect("the list was not asked for");
                d.put(&req, b"file:///tmp/a\r\n");
                d.notify(&req);
                assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
                source.crossed();
            } else {
                assert!(reports.recv_timeout(LATE * 2).is_err(), "{what}");
                let asked = d.next(|e| match e {
                    XEvent::SelectionRequest(r) => Some(r.target),
                    _ => None,
                });
                assert_eq!(asked, alive.is_none().then_some(a.targets), "{what}");
                let middle = Dragger {
                    at: (d.at.0 / 2, d.at.1),
                    ..Dragger::open()
                };
                assert!(middle.strip(Duration::ZERO).is_none(), "a cover: {what}");
            }
            source.stop();
        }
    }

    /// Needs an X server of its own (`DISPLAY`), as Xwayland is under GNOME.
    #[test]
    #[ignore]
    fn a_list_long_in_coming_still_goes_over_while_the_cursor_is_away() {
        let wait = Duration::from_secs(3);
        for back in [false, true] {
            let (mut source, cursor, reports) = serving();
            let d = Dragger::open();
            let (strip, req) = d.drag();
            d.leave(strip, true);
            cursor.set_away(true);
            thread::sleep(LATE * 2);
            if back {
                cursor.set_away(false);
                thread::sleep(LATE / 3);
            }
            d.put(&req, b"file:///tmp/a\r\n");
            d.notify(&req);
            match back {
                false => {
                    assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
                    // The hub has a while to take it from then on.
                    let taken_back = reports.recv_timeout(LATE / 2);
                    assert!(taken_back.is_err(), "{taken_back:?}");
                    source.crossed();
                    assert!(reports.recv_timeout(LATE * 2).is_err());
                }
                true => {
                    let told = reports.recv_timeout(LATE);
                    assert!(told.is_err(), "of a drag that ended here: {told:?}");
                }
            }
            d.button(false);
            source.stop();
        }
    }

    /// Needs an X server of its own (`DISPLAY`).
    #[test]
    #[ignore]
    fn a_drag_that_ends_on_the_strip_that_declined_it_lets_the_next_one_go() {
        let (tx, reports) = mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        let mut source = X11Source::holding(|a| eprintln!("{a}"));
        let edge = Edge {
            side: Side::Right,
            server_monitor: None,
        };
        let report = Box::new(move |paths| {
            let _ = tx.lock().unwrap().send(paths);
        });
        let on_files = OnFiles::new(report, Arc::new(Here));
        source.start(vec![edge], on_files).unwrap();
        let d = Dragger::open();
        let a = &d.atoms;
        // The server carries a drag in: the cursor enters with the button down.
        d.button(true);
        thread::sleep(Duration::from_millis(50));
        source.end_drag();
        thread::sleep(END_SETTLE + Duration::from_millis(100));
        d.c.set_selection_owner(d.win, a.selection, x11rb::CURRENT_TIME)
            .unwrap();
        d.c.flush().unwrap();
        let wait = Duration::from_secs(3);
        let strip = d.strip(wait).expect("no strip came");
        d.tell(
            strip,
            a.enter,
            [d.win, XDND_VERSION << 24, a.uri_list, 0, 0],
        );
        let at = (d.at.0 as u32) << 16 | d.at.1 as u32;
        d.tell(strip, a.position, [d.win, 0, at, 0, a.copy]);
        thread::sleep(Duration::from_millis(50));
        // Let go of there, where it may not drop: its program sends a leave.
        d.button(false);
        thread::sleep(Duration::from_millis(50));
        d.tell(strip, a.leave, [d.win, 0, 0, 0, 0]);
        thread::sleep(LINGER + Duration::from_millis(200));
        assert!(d.strip(Duration::ZERO).is_none(), "the strip stays up");
        let (_, req) = d.drag();
        d.put(&req, b"file:///tmp/a\r\n");
        d.notify(&req);
        assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
        d.button(false);
        source.stop();
    }

    /// Needs an X server of its own (`DISPLAY`), as Xwayland is under GNOME.
    #[test]
    #[ignore]
    fn a_drag_called_off_only_after_it_crossed_is_told() {
        let d = Dragger::open();
        let a = &d.atoms;
        let (mode, window) = (xproto::PropMode::REPLACE, xproto::AtomEnum::WINDOW);
        d.c.change_property32(mode, d.root, a.wm_check, window, &[d.win])
            .unwrap();
        let (mut source, cursor, reports) = serving();
        let (_, req) = d.drag();
        d.put(&req, b"file:///tmp/a\r\n");
        d.notify(&req);
        let wait = Duration::from_secs(3);
        assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
        cursor.set_away(true);
        source.crossed();
        let called_off = || {
            thread::sleep(Duration::from_millis(50));
            cursor.called_off.load(Ordering::SeqCst)
        };
        // It goes on, and goes on; then GNOME comes to the Escape.
        d.goes_on(true);
        d.goes_on(true);
        assert_eq!(called_off(), 0);
        d.goes_on(false);
        assert_eq!(called_off(), 1);
        d.button(false);
        source.stop();
    }

    /// Needs an X server of its own (`DISPLAY`), as Xwayland is under GNOME.
    #[test]
    #[ignore]
    fn escape_ends_the_drag_on_the_cover_once_the_cursor_is_back() {
        let (mut source, cursor, reports) = serving();
        let pressed = || PRESSED.with(|p| p.load(Ordering::SeqCst));
        let d = Dragger::open();
        let (strip, req) = d.drag();
        d.put(&req, b"file:///tmp/a\r\n");
        d.notify(&req);
        let wait = Duration::from_secs(3);
        assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
        let middle = Dragger {
            at: (d.at.0 / 2, d.at.1),
            ..Dragger::open()
        };
        let settle = || thread::sleep(Duration::from_millis(100));
        let a = &d.atoms;
        let at = (middle.at.0 as u32) << 16 | middle.at.1 as u32;
        let moves = |w| d.tell(w, a.position, [d.win, 0, at, 0, a.copy]);
        moves(strip);
        settle();
        assert_eq!(pressed(), 0, "the drag has yet to cross");
        cursor.set_away(true);
        source.crossed();
        source.end_drag();
        let cover = middle.strip(wait).expect("no cover came");
        d.tell(
            cover,
            a.enter,
            [d.win, XDND_VERSION << 24, a.uri_list, 0, 0],
        );
        moves(cover);
        settle();
        assert_eq!(pressed(), 0, "a key on the client");
        // Told of it just before the cursor was back, and at rest since.
        cursor.set_away(false);
        settle();
        assert_eq!(pressed(), 1, "it goes on here");
        moves(cover);
        settle();
        assert_eq!(pressed(), 1, "once");
        d.leave(cover, false);
        settle();
        assert!(middle.strip(Duration::ZERO).is_none(), "the cover stays up");
        d.button(false);
        source.stop();
    }

    /// Needs an X server of its own (`DISPLAY`), as Xwayland is under GNOME.
    #[test]
    #[ignore]
    fn the_cover_a_crossing_takes_a_stale_drag_off_comes_up_again() {
        let (mut source, cursor, reports) = serving();
        let d = Dragger::open();
        let (_, req) = d.drag();
        d.put(&req, b"file:///tmp/a\r\n");
        d.notify(&req);
        let wait = Duration::from_secs(3);
        assert_eq!(reports.recv_timeout(wait), Ok(vec!["/tmp/a".into()]));
        // What is in the middle of the screen: only the cover ever is.
        let middle = Dragger {
            at: (d.at.0 / 2, d.at.1),
            ..Dragger::open()
        };
        cursor.set_away(true);
        source.crossed();
        source.end_drag();
        let cover = middle.strip(wait).expect("no cover came");
        cursor.set_away(false);
        // Back with the button still held, the drag comes onto the cover.
        let a = &d.atoms;
        d.tell(
            cover,
            a.enter,
            [d.win, XDND_VERSION << 24, a.uri_list, 0, 0],
        );
        thread::sleep(Duration::from_millis(50));
        d.leave(cover, true);
        thread::sleep(Duration::from_millis(30));
        let up = middle.strip(Duration::ZERO).is_some();
        assert!(!up, "up with the drag on it over: a click would go to it");
        // It had left for a crossing: it is still there to be ended.
        cursor.set_away(true);
        assert!(middle.strip(wait).is_some(), "the stale drag has no cover");
        // A crossing after the drag on it was called off brings nothing up.
        cursor.set_away(false);
        d.tell(
            cover,
            a.enter,
            [d.win, XDND_VERSION << 24, a.uri_list, 0, 0],
        );
        thread::sleep(Duration::from_millis(50));
        d.leave(cover, false);
        thread::sleep(Duration::from_millis(20));
        cursor.set_away(true);
        thread::sleep(Duration::from_millis(100));
        assert!(middle.strip(Duration::ZERO).is_none(), "a cover came up");
        d.button(false);
        source.stop();
    }
}
