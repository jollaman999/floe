//! Files dragged from this screen onto another one.
//!
//! The server sends `Msg::DragExits` with the borders of this screen's
//! monitors that lead to another screen. A [`DragSource`] (one per side, so
//! its reports tell the side) watches the borders on its side while a
//! button is down. When a drag of files from another program reaches it,
//! `Msg::DragOver` tells the server the side and the names; an empty list
//! when the drag leaves. When the cursor crosses, the server sends
//! `Msg::DragSend`: the files go out on the file channel as that copy, and
//! the drag here is called off, since its button-up (sent next by the
//! server) must not drop it on any window here: the strips stay up and
//! refuse it until the buttons are up, and the drag core keeps the button-up
//! back until the drag is declined ([`dnd::sink::Holder`]). A
//! `Msg::DragCancel` for that copy stops sending it. What the user is told
//! of the copy going out waits for `Msg::DragLanded`: it goes once the drop
//! over there was taken, and never when it was not (see
//! `clip::files::notice`).
//!
//! The drag this client's own sink started (files coming from the server,
//! `Msg::DragFiles`) is not reported. Its copy is this client's own from its
//! `DragFiles` until every lease on it ([`OwnDrags::lease`]) is let go: the
//! drag core's while it has the drag, the sink's while other programs can
//! still see its drag. Then the sources that report late catch up
//! ([`DragSource::catches_up`]), and a source that saw it has to see it go.
//! Until all that, a drag of files all in one of its folders is that drag.
//!
//! A source that needs it learns whether a drag may be on its way to its
//! border ([`CursorState::near`]): a button the server put in is held, the
//! cursor (from `Enter` and the motion channel, [`Pointer`]) is within
//! `NEAR` of that border, and the button is not the one of the sink's drag
//! (no lease on a copy is held). While the input helper has the input
//! (`Msg::Helper`), the server's messages and positions do not come here:
//! the button and the cursor are then this system's own ([`System::local`]).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use dnd::sink::{Holder, Lease};
use dnd::source::{
    Approach, CursorState, DECLINE_WAIT, DragSource, Edge, NEAR_BORDER, OnFiles, Stir, names_of,
};
use dnd::{Rect, Side};
use proto::{DragExit, HelperNote, Msg};

use crate::cliplink::ClipLink;

/// The sides in `DragExits` and `DragOver` number order.
const SIDES: [Side; 4] = [Side::Left, Side::Right, Side::Top, Side::Bottom];
/// How long after a drag was seen at a border a crossing with none over it
/// still ends that drag here.
const RECENT: Duration = Duration::from_secs(2);
/// How long after the copy of a drag that crossed was first seen to be all
/// sent the end of the connection still waits for it ([`Busy::now`]): the
/// server has yet to take the last of it in, which took 3.3 s over a link of
/// 10 Mbit/s.
const SENT_GRACE: Duration = Duration::from_secs(6);
/// The same while the cursor is not back from there: the drag may be held on
/// the server still, which calls it off as the connection ends. The server
/// does not tell of every end of it, so this is not for good.
const HELD_GRACE: Duration = Duration::from_secs(60);
/// How long after the cursor came to a border with a button held a drag of
/// files is seen there at the latest: let go sooner, the button-up waits this
/// long for it (see [`DragOut::let_go`]). Measured on Windows 11: 25 to 50 ms.
const SEEN_WITHIN: Duration = Duration::from_millis(150);
/// How close to a border, in pixels, the cursor with a button held counts
/// as a drag on its way there: on GNOME the drop target comes up then, and
/// without Xwayland lies next to the dock or the top bar, which the drag
/// still has to reach and cross.
const NEAR: i32 = 320;
/// Longest the sources of before are waited for to stop, all together: one
/// may be waiting for the compositor, the X server or a network folder.
const STOP_WAIT: Duration = Duration::from_millis(200);
/// Longest the control thread, which brings the keys and buttons in, waits
/// for the sources to start: each asks the compositor or the X server, which
/// may not answer. What starts later is taken in at a later message.
const START_WAIT: Duration = Duration::from_millis(200);
/// [`Shared::at`] when the cursor position is not known.
const NOWHERE: u64 = u64::MAX;

fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What `work` tells, on a thread `name` of its own; hung up on once it is
/// done. `None`, logged, when there is no thread to be had.
fn apart<T: Send + 'static>(
    name: &str,
    work: impl FnOnce(mpsc::Sender<T>) + Send + 'static,
) -> Option<Receiver<T>> {
    let (tell, told) = mpsc::channel();
    let begun = thread::Builder::new()
        .name(name.into())
        .spawn(move || work(tell));
    match begun {
        Ok(_) => Some(told),
        Err(e) => {
            log(format!(
                "file drag out is off: no thread to start it on: {e}"
            ));
            None
        }
    }
}

/// The number of `side` in `DragExits` and `DragOver`.
fn number(side: Side) -> u8 {
    match side {
        Side::Left => 0,
        Side::Right => 1,
        Side::Top => 2,
        Side::Bottom => 3,
    }
}

/// Whether `n` lies against `m` on `side` of `m`, sharing part of that border.
fn against(side: Side, m: &Rect, n: &Rect) -> bool {
    let rows = n.top < m.bottom && m.top < n.bottom;
    let columns = n.left < m.right && m.left < n.right;
    match side {
        Side::Left => n.right == m.left && rows,
        Side::Right => n.left == m.right && rows,
        Side::Top => n.bottom == m.top && columns,
        Side::Bottom => n.top == m.bottom && columns,
    }
}

/// The number the source gives (its place in `source`) each monitor of
/// `hello`, the list `Hello` sent: both lists hold the same monitors, which
/// `Hello` lists by their top, left, width and height, those without an
/// area and the same one twice left out. `None` when the two do not have as
/// many.
fn numbering(hello: &[proto::Monitor], source: &[Rect]) -> Option<Vec<usize>> {
    let mut ranked: Vec<(i32, i32, i32, i32, usize)> = source
        .iter()
        .enumerate()
        .filter(|(_, m)| m.width() > 0 && m.height() > 0)
        .map(|(i, m)| (m.top, m.left, m.width(), m.height(), i))
        .collect();
    ranked.sort_unstable();
    ranked.dedup_by_key(|r| (r.0, r.1, r.2, r.3));
    ranked.truncate(proto::MAX_MONITORS);
    (!hello.is_empty() && ranked.len() == hello.len())
        .then(|| ranked.into_iter().map(|r| r.4).collect())
}

/// The edges to watch for `exits` on a desktop of `source` (the monitors as
/// the source numbers them), whose `Hello` listed `hello`: each exit's
/// monitor border, the whole desktop's side for an exit of
/// [`DragExit::DESKTOP`]. When `hello` cannot be matched to `source`, on
/// each side of an exit every monitor with no other monitor against it
/// there, where the cursor stops when pushed past that side; the whole
/// desktop when the monitors are not known.
fn edges(exits: &[DragExit], hello: &[proto::Monitor], source: &[Rect]) -> Vec<Edge> {
    let mut out: Vec<Edge> = Vec::new();
    let mut add = |e: Edge| {
        if !out.contains(&e) {
            out.push(e);
        }
    };
    let numbers = numbering(hello, source);
    for exit in exits {
        let Some(&side) = SIDES.get(usize::from(exit.side)) else {
            continue;
        };
        if exit.monitor == DragExit::DESKTOP || source.is_empty() {
            add(Edge {
                side,
                server_monitor: None,
            });
            continue;
        }
        if let Some(numbers) = &numbers {
            if let Some(&i) = numbers.get(usize::from(exit.monitor)) {
                add(Edge {
                    side,
                    server_monitor: Some(i),
                });
            }
            continue;
        }
        for (i, m) in source.iter().enumerate() {
            if m.width() <= 0 || m.height() <= 0 {
                continue;
            }
            if !source.iter().any(|n| against(side, m, n)) {
                add(Edge {
                    side,
                    server_monitor: Some(i),
                });
            }
        }
    }
    out
}

/// `path` as compared with the sink's folders: the real path when it
/// exists, without the `\\?\` prefix, `/` for separators, lower case
/// (Windows paths are case-insensitive), no separator at the end.
fn path_key(path: &Path) -> String {
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = real.to_string_lossy();
    let s = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.into_owned()
    };
    s.replace('\\', "/")
        .to_lowercase()
        .trim_end_matches('/')
        .to_string()
}

/// Whether the cursor at `at` on a screen of `size` is within `margin` of its
/// `side` border: of the `side` border of one of `borders` (monitors as
/// `Hello` listed them), on that monitor, or of the whole screen when
/// `borders` is empty; true when `at` or `size` is not known.
fn near(
    side: Side,
    at: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
    borders: &[proto::Monitor],
    margin: i32,
) -> bool {
    let (Some((x, y)), Some((w, h))) = (at, size) else {
        return true;
    };
    let (x, y, near) = (i64::from(x), i64::from(y), i64::from(margin));
    if borders.is_empty() {
        let (w, h) = (i64::from(w), i64::from(h));
        return match side {
            Side::Left => x < near,
            Side::Right => x >= w - near,
            Side::Top => y < near,
            Side::Bottom => y >= h - near,
        };
    }
    borders.iter().any(|m| {
        let (left, top) = (i64::from(m.x), i64::from(m.y));
        let (right, bottom) = (left + i64::from(m.w), top + i64::from(m.h));
        let rows = (top..bottom).contains(&y);
        let columns = (left..right).contains(&x);
        match side {
            Side::Left => rows && (left..left + near).contains(&x),
            Side::Right => rows && (right - near..right).contains(&x),
            Side::Top => columns && (top..top + near).contains(&y),
            Side::Bottom => columns && (bottom - near..bottom).contains(&y),
        }
    })
}

/// By side number, the monitors of `hello` (as `Hello` listed them) whose
/// border on that side is one of `exits`, for [`near`]; none for a side
/// with an exit of the whole desktop or of a monitor `hello` does not
/// list, which is near by the whole screen's side.
fn borders(exits: &[DragExit], hello: &[proto::Monitor]) -> [Vec<proto::Monitor>; 4] {
    let mut out: [Vec<proto::Monitor>; 4] = Default::default();
    let mut whole = [false; 4];
    for exit in exits {
        let n = usize::from(exit.side);
        if n >= out.len() {
            continue;
        }
        match hello.get(usize::from(exit.monitor)) {
            Some(m) if exit.monitor != DragExit::DESKTOP => out[n].push(*m),
            _ => whole[n] = true,
        }
    }
    for (b, whole) in out.iter_mut().zip(whole) {
        if whole {
            b.clear();
        }
    }
    out
}

/// `(x, y)` in one word, for [`Shared::at`].
fn pack(x: i32, y: i32) -> u64 {
    (u64::from(x as u32) << 32) | u64::from(y as u32)
}

fn unpack(v: u64) -> Option<(i32, i32)> {
    (v != NOWHERE).then_some(((v >> 32) as u32 as i32, v as u32 as i32))
}

/// Whether every one of `paths` is in one of `dirs` (the sink's folders).
fn from_sink(paths: &[PathBuf], dirs: &[PathBuf]) -> bool {
    let paths: Vec<String> = paths.iter().map(|p| path_key(p)).collect();
    dirs.iter().map(|d| path_key(d)).any(|d| {
        !d.is_empty()
            && !paths.is_empty()
            && paths
                .iter()
                .all(|p| p.strip_prefix(&d).is_some_and(|r| r.starts_with('/')))
    })
}

/// What the drag needs from the file copy.
pub(crate) trait Outbox {
    /// Sends the files at `paths` as copy `id`; false when they cannot go
    /// (file copy is off or has no channel).
    fn send_as(&self, id: u64, paths: Vec<PathBuf>) -> bool;

    /// Where copy `id` from the server is received; `None` when file copy
    /// is off.
    fn dir_of(&self, id: u64) -> Option<PathBuf>;

    /// Stops sending copy `id`, if it is the one going out.
    fn cancel(&self, id: u64);
}

impl Outbox for Option<&ClipLink> {
    fn send_as(&self, id: u64, paths: Vec<PathBuf>) -> bool {
        match self.and_then(ClipLink::files) {
            Some(f) => f.send_as(id, paths),
            None => false,
        }
    }

    fn dir_of(&self, id: u64) -> Option<PathBuf> {
        self.and_then(ClipLink::files).map(|f| f.dir_of(id))
    }

    fn cancel(&self, id: u64) {
        if let Some(f) = self.and_then(ClipLink::files) {
            f.cancel_sending(id);
        }
    }
}

/// How this system watches for drags.
pub(crate) struct System {
    /// A new, unstarted source; `None` when this system has none.
    pub source: Box<dyn Fn() -> Option<Box<dyn DragSource>> + Send + Sync>,
    /// The monitors, in the order [`Edge::server_monitor`] numbers them.
    pub monitors: Box<dyn Fn() -> Vec<Rect> + Send + Sync>,
    /// Where else than in its copy's folder the sink's drag of copy `id`
    /// has its files: where a copy still coming is mounted.
    pub sink_dirs: Box<dyn Fn(u64) -> Vec<PathBuf> + Send + Sync>,
    /// Where the cursor is, as the server's positions see it, and whether a
    /// button is down, asked for while the input helper moves it here.
    pub local: Local,
}

/// See [`System::local`]; `None` where the system does not tell.
pub(crate) type Local = Box<dyn Fn() -> Option<((i32, i32), bool)> + Send + Sync>;

/// [`System::local`] of this system: only Windows has an input helper.
fn local() -> Local {
    #[cfg(windows)]
    {
        Box::new(crate::windesk::cursor_here)
    }
    #[cfg(not(windows))]
    {
        Box::new(|| None)
    }
}

/// The drag source of this system.
pub(crate) fn system() -> System {
    #[cfg(windows)]
    {
        System {
            source: Box::new(|| {
                Some(
                    Box::new(dnd::WinSource::holding(|args| log(args.to_string())))
                        as Box<dyn DragSource>,
                )
            }),
            monitors: Box::new(dnd::WinSource::monitors),
            sink_dirs: Box::new(|_| Vec::new()),
            local: local(),
        }
    }
    #[cfg(target_os = "linux")]
    {
        if crate::x11::x11_session() {
            return System {
                source: Box::new(|| {
                    Some(Box::new(dnd::source_x11::X11Source::holding(|args| {
                        log(args.to_string())
                    })) as Box<dyn DragSource>)
                }),
                monitors: Box::new(dnd::source_x11::monitors),
                sink_dirs: Box::new(|id| dnd::stream_linux::drag_dir(id).into_iter().collect()),
                local: local(),
            };
        }
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return System {
                source: Box::new(|| {
                    Some(
                        Box::new(dnd::source_wayland::WaylandSource::holding(|args| {
                            log(args.to_string())
                        })) as Box<dyn DragSource>,
                    )
                }),
                monitors: Box::new(dnd::source_wayland::monitors),
                sink_dirs: Box::new(|id| dnd::stream_linux::drag_dir(id).into_iter().collect()),
                local: local(),
            };
        }
    }
    #[cfg(target_os = "macos")]
    {
        System {
            source: Box::new(|| {
                Some(Box::new(dnd::source_mac::MacDragSource::holding(|args| {
                    log(args.to_string())
                })) as Box<dyn DragSource>)
            }),
            monitors: Box::new(dnd::source_mac::MacDragSource::monitors),
            sink_dirs: Box::new(|_| Vec::new()),
            local: local(),
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        System {
            source: Box::new(|| None),
            monitors: Box::new(Vec::new),
            sink_dirs: Box::new(|_| Vec::new()),
            local: local(),
        }
    }
}

/// A copy from the server whose drag is this client's own.
struct Own {
    id: u64,
    /// Where its files are: its copy's folder, and where else the sink's
    /// drag has them.
    dirs: Vec<PathBuf>,
    /// Leases on it not let go of yet.
    leases: u32,
    /// The button of its drag.
    button: Button,
    /// The side whose source reported its drag and has not reported it gone.
    over: Option<Side>,
    /// The catch-up asked of the sources once its last lease was let go.
    settle: Option<u64>,
}

/// The button of a drag the server carried in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    /// Not down here yet: the next press is its.
    Comes,
    Down,
    /// Up again, or the cursor left. What it dropped may still be read for
    /// long, but the next press is another drag's.
    Up,
}

/// What the sources report into, on their threads.
#[derive(Default)]
struct Seen {
    /// Which sources are heard: those started since the last stop
    /// ([`Watch::of`]).
    watching: u64,
    /// The file drag over a border now: its side and local paths.
    over: Option<(Side, Vec<PathBuf>)>,
    /// The side the last file drag was seen at, and when.
    last: Option<(Side, Instant)>,
    /// The copies whose drags are this client's own.
    own: Vec<Own>,
    /// How many times the sources were asked to catch up.
    catch_up: u64,
    /// By side number: the last catch-up the source there answered; `None`
    /// when no source there catches up.
    caught: [Option<u64>; 4],
    /// The cursor is not on this screen.
    away: bool,
    /// The cursor is here, moved by the input helper.
    by_helper: bool,
    /// The cursor left, moved by the input helper until then.
    helper_left: bool,
    /// The drag that left the border last, while the input helper had the
    /// input or let go as it came there: its button-up can come before the
    /// `DragSend` of its crossing.
    left: Option<(Side, Vec<PathBuf>, Instant)>,
    /// How many times the cursor left this screen.
    crossings: u64,
    /// The border the cursor is at with a button held, and since when.
    edge: Option<(Side, Instant)>,
    /// It has been there since the button went down.
    pressed_there: bool,
    /// See [`DragOut::let_go`].
    thrown: Option<Thrown>,
    /// The copy of the drag that crossed to the server, until the server told
    /// of its end, and when it was first seen to be all sent
    /// ([`Busy::now`]).
    crossing: Option<(u64, Option<Instant>)>,
    /// The buttons the server holds down here, a bit each.
    buttons: u32,
    /// The size of this screen, as the server's positions see it.
    size: Option<(u32, u32)>,
    /// By side number, the monitors whose border there leads on (see
    /// [`borders`]).
    borders: [Vec<proto::Monitor>; 4],
    /// By side number, whether a border there leads on.
    exits: [bool; 4],
    /// The sources', to hear of the cursor coming here, and near a border
    /// with a button held.
    stirs: Vec<Stir>,
    approach: Approach,
}

/// A button-up kept back at a border for a drag that may be seen there yet.
struct Thrown {
    /// It goes in by then.
    until: Instant,
    /// The cursor left since: to the sources it did not before that.
    left: bool,
    /// Lets it go in, when dropped.
    _over: mpsc::Sender<()>,
}

impl Seen {
    /// A button-up is kept back (see [`DragOut::let_go`]).
    fn throwing(&self) -> Option<&Thrown> {
        self.thrown.as_ref().filter(|t| Instant::now() < t.until)
    }

    /// The cursor is on its way out with a drag that may be seen yet.
    fn leaving(&self) -> bool {
        self.throwing().is_some_and(|t| t.left)
    }

    /// The cursor came to this screen, moved by the input helper or not.
    fn here(&mut self, by_helper: bool) {
        self.away = false;
        self.edge = None;
        self.thrown = None;
        self.by_helper = by_helper;
        self.helper_left = false;
        // Its button may come right after: that wait starts anew.
        if let Some((_, sent)) = &mut self.crossing {
            *sent = None;
        }
        self.stir();
    }

    /// The cursor goes to `at` with a button held: notes the border it is at,
    /// of those with a source.
    fn comes_to(&mut self, at: (i32, i32)) {
        let side = SIDES.into_iter().find(|&side| {
            let n = usize::from(number(side));
            self.exits[n] && near(side, Some(at), self.size, &self.borders[n], 1)
        });
        if self.edge.map(|e| e.0) != side {
            self.edge = side.map(|side| (side, Instant::now()));
            self.pressed_there = false;
        }
    }

    /// The button goes down at `at`, none held before.
    fn press_at(&mut self, at: Option<(i32, i32)>) {
        (self.edge, self.thrown, self.left) = (None, None, None);
        if let Some(at) = at {
            self.comes_to(at);
        }
        self.pressed_there = self.edge.is_some();
    }

    /// The server holds `buttons` down here now.
    fn hold(&mut self, buttons: u32) {
        self.buttons = buttons;
        for o in &mut self.own {
            o.button = match o.button {
                Button::Comes if buttons != 0 => Button::Down,
                Button::Down if buttons == 0 => Button::Up,
                b => b,
            };
        }
    }

    fn stir(&self) {
        for stir in &self.stirs {
            stir();
        }
    }

    /// Forgets the copies that no lease, source or catch-up holds.
    fn sweep(&mut self) {
        let caught = self.caught;
        self.own.retain(|o| {
            let settled = o
                .settle
                .is_some_and(|n| caught.iter().flatten().all(|c| *c >= n));
            let keep = o.leases > 0 || o.over.is_some() || !settled;
            if !keep {
                log(format!(
                    "file drag of copy {:016x} from the server is over here",
                    o.id
                ));
            }
            keep
        });
    }

    /// The source on `side` no longer has a drag of a copy over it.
    fn gone_from(&mut self, side: Side) {
        for o in self.own.iter_mut().filter(|o| o.over == Some(side)) {
            o.over = None;
        }
        self.sweep();
    }
}

struct Shared {
    seen: Mutex<Seen>,
    /// To the server.
    send: Box<dyn Fn(Msg) + Send + Sync>,
    /// Where the cursor is ([`pack`]), [`NOWHERE`] when not known; set on
    /// the motion thread without the lock.
    at: AtomicU64,
    /// The server may hold a button here: set as one goes down, unset by the
    /// first move that finds none, which spares the others the lock.
    held: AtomicBool,
    /// See [`System::local`].
    local: Local,
    /// Of the drag core of this connection.
    holder: OnceLock<Holder>,
    /// See [`DragOut::look_again_by`].
    look_again: OnceLock<LookAgain>,
}

/// See [`DragOut::look_again_by`].
type LookAgain = Box<dyn Fn() + Send + Sync>;

/// What the source on one side reports into.
struct Watch {
    side: Side,
    /// [`Seen::watching`] when it started.
    of: u64,
    shared: Arc<Shared>,
}

impl CursorState for Watch {
    fn away(&self) -> bool {
        let seen = lock(&self.shared.seen);
        seen.away && !seen.leaving()
    }

    fn crossings(&self) -> u64 {
        let seen = lock(&self.shared.seen);
        seen.crossings - u64::from(seen.leaving())
    }

    fn catch_up(&self) -> u64 {
        lock(&self.shared.seen).catch_up
    }

    fn caught_up(&self, n: u64) {
        let mut seen = lock(&self.shared.seen);
        if seen.watching != self.of {
            return;
        }
        let c = &mut seen.caught[usize::from(number(self.side))];
        if let Some(c) = c {
            *c = (*c).max(n);
        }
        seen.sweep();
    }

    fn at_border(&self) -> Option<(i32, i32)> {
        let at = unpack(self.shared.at.load(Ordering::Relaxed))?;
        if !self.near() {
            return None;
        }
        let seen = lock(&self.shared.seen);
        // Moved by the input helper, it is not where the server says.
        let size = seen.size.filter(|_| !seen.by_helper)?;
        let borders = &seen.borders[usize::from(number(self.side))];
        near(self.side, Some(at), Some(size), borders, 1).then_some(at)
    }

    fn look_again(&self) {
        if let Some(look) = self.shared.look_again.get() {
            look();
        }
    }

    fn near(&self) -> bool {
        let at = unpack(self.shared.at.load(Ordering::Relaxed));
        let seen = lock(&self.shared.seen);
        // The sink's drag holds the button: its press must land on the
        // sink's window, not on a strip, and its drag is no drag out.
        let sinking = (seen.own.iter()).any(|o| o.leases > 0 && o.button != Button::Up);
        let borders = &seen.borders[usize::from(number(self.side))];
        let (at, held) = match seen.by_helper {
            true if sinking => return false,
            true => (self.shared.local)().map_or((None, false), |(at, held)| (Some(at), held)),
            false => (at, seen.buttons != 0 || seen.throwing().is_some()),
        };
        held && !sinking && near(self.side, at, seen.size, borders, NEAR)
    }

    fn on_stir(&self, stir: Stir) -> bool {
        let mut seen = lock(&self.shared.seen);
        if seen.watching == self.of {
            seen.stirs.push(stir);
        }
        true
    }
}

/// Tells the drags out where the cursor is; see [`DragOut::pointer`].
#[derive(Clone)]
pub(crate) struct Pointer(Arc<Shared>);

impl Pointer {
    /// The server moved the cursor to `(x, y)` on this screen.
    pub fn moved(&self, x: i32, y: i32) {
        self.0.at.store(pack(x, y), Ordering::Relaxed);
        if self.0.held.load(Ordering::Relaxed) {
            self.0.dragged((x, y));
        }
    }
}

/// Tells whether the end of the connection would cut something off; see
/// [`DragOut::busy`].
#[derive(Clone)]
pub(crate) struct Busy(Arc<Shared>);

impl Busy {
    /// The server holds a button down here; a drag of files from the server
    /// that is this client's own was not dropped yet, or its copy comes in
    /// still, as `coming` tells of it; or the copy of one that crossed to
    /// the server goes out yet, as `going` tells of it, or may be held there
    /// ([`HELD_GRACE`], [`SENT_GRACE`]). The end of the connection cuts off no
    /// drop whose files are here, which the program they were dropped on may
    /// read for as long as it likes, or never say it is done with.
    pub fn now(&self, going: impl FnOnce(u64) -> bool, coming: impl Fn(u64) -> bool) -> bool {
        self.now_at(going, coming, Instant::now())
    }

    fn now_at(
        &self,
        going: impl FnOnce(u64) -> bool,
        coming: impl Fn(u64) -> bool,
        at: Instant,
    ) -> bool {
        let (dropped, crossing) = {
            let seen = lock(&self.0.seen);
            let mut own = seen.own.iter().filter(|o| o.leases > 0);
            if seen.buttons != 0 || own.clone().any(|o| o.button != Button::Up) {
                return true;
            }
            let dropped: Vec<u64> = own.by_ref().map(|o| o.id).collect();
            (dropped, seen.crossing.map(|(id, _)| id))
        };
        // Asked without the lock: they take that of the file copy.
        if dropped.into_iter().any(coming) {
            return true;
        }
        let Some(id) = crossing else {
            return false;
        };
        let going = going(id);
        let mut seen = lock(&self.0.seen);
        let grace = if seen.away { HELD_GRACE } else { SENT_GRACE };
        match &mut seen.crossing {
            Some((of, sent)) if *of == id => {
                if going {
                    *sent = None;
                    return true;
                }
                at.saturating_duration_since(*sent.get_or_insert(at)) < grace
            }
            _ => false,
        }
    }
}

/// Hands out the leases that keep a copy's drag this client's own.
#[derive(Clone)]
pub(crate) struct OwnDrags(Arc<Shared>);

impl OwnDrags {
    /// A lease on copy `id` (see [`dnd::sink::Host::lease`]).
    pub fn lease(&self, id: u64) -> Lease {
        self.0.take_lease(id);
        let shared = self.0.clone();
        Lease::new(Box::new(move || shared.let_go(id)))
    }

    /// Has `holder` keep the button-up of a drag that crosses back.
    pub fn held_with(&self, holder: Holder) {
        let _ = self.0.holder.set(holder);
    }
}

impl Shared {
    /// The drag of copy `id`, which crossed to the server, is over there.
    fn crossed(&self, id: u64) {
        let mut seen = lock(&self.seen);
        if seen.crossing.is_some_and(|(of, _)| of == id) {
            seen.crossing = None;
        }
    }

    /// The cursor goes to `at`, with a button held perhaps: has the sources
    /// look at once as it comes near a border. Waits for nobody, being on the
    /// way of the motion: the next move does as well.
    fn dragged(&self, at: (i32, i32)) {
        let Ok(mut seen) = self.seen.try_lock() else {
            return;
        };
        let seen = &mut *seen;
        if seen.buttons == 0 || seen.by_helper {
            self.held.store(false, Ordering::Relaxed);
            return;
        }
        seen.comes_to(at);
        // Elsewhere the sources look at the button themselves.
        if !cfg!(any(windows, test)) {
            return;
        }
        let near = SIDES.map(|side| {
            let borders = &seen.borders[usize::from(number(side))];
            near(side, Some(at), seen.size, borders, NEAR_BORDER)
        });
        if seen.approach.moved(near, Instant::now()) {
            seen.stir();
        }
    }

    /// Copy `id` from the server, with its files in `dirs`, is this
    /// client's own.
    fn own(&self, id: u64, dirs: Vec<PathBuf>) {
        let mut seen = lock(&self.seen);
        match seen.own.iter_mut().find(|o| o.id == id) {
            Some(o) => o.dirs = dirs,
            None => seen.own.push(Own {
                id,
                dirs,
                leases: 0,
                button: Button::Comes,
                over: None,
                settle: None,
            }),
        }
    }

    fn take_lease(&self, id: u64) {
        let mut seen = lock(&self.seen);
        let held = seen.buttons != 0;
        let o = match seen.own.iter().position(|o| o.id == id) {
            Some(i) => &mut seen.own[i],
            None => {
                seen.own.push(Own {
                    id,
                    dirs: Vec::new(),
                    leases: 0,
                    button: Button::Comes,
                    over: None,
                    settle: None,
                });
                seen.own.last_mut().expect("pushed above")
            }
        };
        if o.leases == 0 {
            o.button = match held {
                true => Button::Down,
                false => Button::Comes,
            };
        }
        o.leases += 1;
        o.settle = None;
    }

    fn let_go(&self, id: u64) {
        let mut seen = lock(&self.seen);
        let n = seen.catch_up + 1;
        let Some(o) = seen.own.iter_mut().find(|o| o.id == id) else {
            return;
        };
        o.leases = o.leases.saturating_sub(1);
        if o.leases == 0 {
            o.settle = Some(n);
            seen.catch_up = n;
        }
        seen.sweep();
    }

    /// The copy of this client's own, if any, whose drag has all of
    /// `paths`. The file system is asked without the lock.
    fn own_of(&self, paths: &[PathBuf]) -> Option<u64> {
        let dirs: Vec<(u64, Vec<PathBuf>)> = lock(&self.seen)
            .own
            .iter()
            .map(|o| (o.id, o.dirs.clone()))
            .collect();
        dirs.into_iter()
            .find(|(_, dirs)| from_sink(paths, dirs))
            .map(|(id, _)| id)
    }

    /// Has the button-up that comes next wait until `declined` tells.
    fn hold_until(&self, declined: Receiver<()>) {
        let declined = match self.holder.get() {
            Some(h) => h.hold(declined),
            None => Some(declined),
        };
        if declined.is_some_and(|d| d.recv_timeout(DECLINE_WAIT).is_err()) {
            log("file drag: the drop target did not decline the drag in time");
        }
    }

    /// Starts `source`, one of `of` ([`Seen::watching`]), on the borders
    /// `mine` on `side`; `None` when it does not, or is not wanted any more.
    fn start(
        self: &Arc<Shared>,
        mut source: Box<dyn DragSource>,
        side: Side,
        of: u64,
        mine: Vec<Edge>,
    ) -> Option<Started> {
        let report = {
            let shared = self.clone();
            Box::new(move |paths: Vec<PathBuf>| shared.report(side, of, paths))
        };
        let watch = Arc::new(Watch {
            side,
            of,
            shared: self.clone(),
        });
        let n = mine.len();
        {
            let mut seen = lock(&self.seen);
            if seen.watching != of {
                return None;
            }
            seen.caught[usize::from(number(side))] = source.catches_up().then_some(0);
        }
        match source.start(mine, OnFiles::new(report, watch)) {
            Ok(()) => Some(Started::Source(side, n, source)),
            Err(e) => {
                let mut seen = lock(&self.seen);
                if seen.watching == of {
                    seen.caught[usize::from(number(side))] = None;
                    seen.sweep();
                    log(format!("file drag out at the {side} border is off: {e}"));
                }
                None
            }
        }
    }

    /// The source on `side`, one of `of` ([`Seen::watching`]), reports the
    /// drag over it (`paths` empty: gone). Sent with the lock held, so
    /// reports of two sides go out in order.
    fn report(&self, side: Side, of: u64, paths: Vec<PathBuf>) {
        let own = if paths.is_empty() {
            None
        } else {
            self.own_of(&paths)
        };
        let mut seen = lock(&self.seen);
        if seen.watching != of {
            // Stopped, though it goes on: another watches in its place.
            return;
        }
        // Not let go of between the two looks: a source that reports late
        // answers the catch-up after this call, and any other reports while
        // the drag runs, which outlasts this call.
        if let Some(o) = own.and_then(|id| seen.own.iter_mut().find(|o| o.id == id)) {
            o.over = Some(side);
            log(format!(
                "file drag at the {side} border is the one of copy {:016x} from the server: \
                 not reported",
                o.id
            ));
            return;
        }
        seen.gone_from(side);
        let names = names_of(&paths);
        if names.is_empty() {
            if seen.over.as_ref().is_some_and(|(s, _)| *s == side) {
                let left = seen.over.take();
                seen.left = left
                    .filter(|_| seen.by_helper || seen.thrown.is_some() || seen.helper_left)
                    .map(|(s, paths)| (s, paths, Instant::now()));
                log(format!("file drag left the {side} border"));
                (self.send)(Msg::DragOver {
                    side: number(side),
                    names,
                });
            }
            return;
        }
        log(format!(
            "file drag of {} item(s) at the {side} border",
            names.len()
        ));
        seen.over = Some((side, paths));
        seen.last = Some((side, Instant::now()));
        (self.send)(Msg::DragOver {
            side: number(side),
            names,
        });
    }
}

/// The drags out of this screen for one connection; see the module comment.
/// Its sources stop when it is dropped.
pub(crate) struct DragOut {
    system: Arc<System>,
    shared: Arc<Shared>,
    /// What [`DragOut::watch`] began on a thread of its own and has not
    /// heard the end of.
    starting: Option<Starting>,
    /// The running sources, one per side.
    sources: Vec<(Side, Box<dyn DragSource>)>,
    /// The edges they watch.
    edges: Vec<Edge>,
    /// The monitors `Hello` listed, which `DragExits` numbers.
    hello: Vec<proto::Monitor>,
    /// The side whose drag crossed, until the source is told it is over.
    crossed: Option<Side>,
    /// The copy the last crossed drag is being sent as.
    sending: Option<u64>,
    /// This system has no source; logged once.
    no_source: bool,
    /// Whether it watches the borders itself (see [`DragOut::for_helper`]).
    watches: bool,
}

/// How far [`DragOut::watch`] got.
enum Starting {
    /// The monitors are asked for, to watch these borders of them.
    Monitors(Vec<DragExit>, Receiver<Vec<Rect>>),
    /// The sources start, one after the other: how many borders each that
    /// did watches.
    Sources(Vec<String>, Receiver<Started>),
}

/// What the thread that starts the sources tells.
enum Started {
    Source(Side, usize, Box<dyn DragSource>),
    /// This system has none.
    NoSource,
}

impl DragOut {
    /// The leases that keep the drags of copies from the server, which this
    /// takes in `DragFiles`, its own.
    pub fn own_drags(&self) -> OwnDrags {
        OwnDrags(self.shared.clone())
    }

    /// `send` takes messages to the server; it may be called on any thread.
    pub fn new(mut system: System, send: Box<dyn Fn(Msg) + Send + Sync>) -> DragOut {
        let local = std::mem::replace(&mut system.local, Box::new(|| None));
        DragOut {
            system: Arc::new(system),
            starting: None,
            shared: Arc::new(Shared {
                seen: Mutex::new(Seen {
                    away: true,
                    ..Seen::default()
                }),
                send,
                at: AtomicU64::new(NOWHERE),
                held: AtomicBool::new(false),
                local,
                holder: OnceLock::new(),
                look_again: OnceLock::new(),
            }),
            sources: Vec::new(),
            edges: Vec::new(),
            hello: Vec::new(),
            crossed: None,
            sending: None,
            no_source: false,
            watches: true,
        }
    }

    /// `look` has the system look again at what is under the cursor
    /// ([`CursorState::look_again`]); without one the sources ask for nothing.
    pub fn look_again_by(&self, look: LookAgain) {
        let _ = self.shared.look_again.set(look);
    }

    /// Where the motion channel tells the cursor's moves.
    pub fn pointer(&self) -> Pointer {
        Pointer(self.shared.clone())
    }

    /// Whether a button or a drag is on its way at the moment.
    pub fn busy(&self) -> Busy {
        Busy(self.shared.clone())
    }

    /// This screen is `w` x `h` with `monitors`, as `Hello` told the
    /// server and its positions and `DragExits` see it.
    pub fn set_screen(&mut self, w: u32, h: u32, monitors: Vec<proto::Monitor>) {
        lock(&self.shared.seen).size = Some((w, h));
        self.hello = monitors;
    }

    /// A control message from the server, in order: true when it was for
    /// the drags out only. `files` sends the files of a drag that crossed.
    pub fn msg(&mut self, msg: &Msg, files: &dyn Outbox) -> bool {
        if self.starting.is_some() {
            self.go_on(Instant::now());
        }
        match msg {
            Msg::DragExits { exits } => {
                self.watch(exits);
                true
            }
            Msg::DragSend { transfer_id } => {
                self.send(*transfer_id, files);
                true
            }
            Msg::DragFiles { transfer_id, .. } => {
                // Its own may come back.
                self.shared.crossed(*transfer_id);
                let dirs = files
                    .dir_of(*transfer_id)
                    .into_iter()
                    .chain((self.system.sink_dirs)(*transfer_id))
                    .collect();
                self.shared.own(*transfer_id, dirs);
                false
            }
            Msg::DragLanded { transfer_id, taken } => {
                self.shared.crossed(*transfer_id);
                log(format!(
                    "drop of copy {transfer_id:016x} {} over there",
                    if *taken { "taken" } else { "not taken" }
                ));
                if *taken {
                    clip::files::notice::drop_taken(*transfer_id);
                } else {
                    clip::files::notice::drop_not_taken(*transfer_id);
                }
                true
            }
            Msg::DragCancel { transfer_id } => {
                self.shared.crossed(*transfer_id);
                if self.sending == Some(*transfer_id) {
                    self.sending = None;
                    log(format!(
                        "file drag of copy {transfer_id:016x} called off over there: \
                         stopped sending it"
                    ));
                    files.cancel(*transfer_id);
                }
                false
            }
            Msg::Enter { x, y } => {
                self.shared.at.store(pack(*x, *y), Ordering::Relaxed);
                lock(&self.shared.seen).here(false);
                self.end_crossed();
                false
            }
            Msg::Helper(HelperNote::Here) => {
                let mut seen = lock(&self.shared.seen);
                seen.here(true);
                seen.left = None;
                drop(seen);
                self.end_crossed();
                false
            }
            // Let go of here as the input goes to the other connection, or
            // held on there.
            Msg::Turn { mine: false } | Msg::Helper(HelperNote::Kept) => {
                lock(&self.shared.seen).hold(0);
                false
            }
            Msg::Helper(HelperNote::HoldsButton { button, down }) => {
                let bit = 1u32 << u32::from(*button).min(31);
                let mut seen = lock(&self.shared.seen);
                let held = match down {
                    true => seen.buttons | bit,
                    false => seen.buttons & !bit,
                };
                seen.hold(held);
                false
            }
            Msg::Helper(HelperNote::Off) => {
                lock(&self.shared.seen).by_helper = false;
                false
            }
            Msg::Leave | Msg::Helper(HelperNote::Away) => {
                let mut seen = lock(&self.shared.seen);
                seen.away = true;
                seen.helper_left |= seen.by_helper;
                seen.by_helper = false;
                seen.crossings += 1;
                seen.hold(0);
                if let Some(t) = &mut seen.thrown {
                    t.left = true;
                }
                false
            }
            Msg::Button { button, down } => {
                let bit = 1u32 << u32::from(*button).min(31);
                let mut seen = lock(&self.shared.seen);
                if *down {
                    let held = seen.buttons | bit;
                    seen.hold(held);
                    seen.approach.pressed(Instant::now());
                    self.shared.held.store(true, Ordering::Relaxed);
                } else {
                    let held = seen.buttons & !bit;
                    seen.hold(held);
                }
                false
            }
            _ => false,
        }
    }

    /// The input helper's: the user's Floe watches the borders, and only the
    /// buttons come here ([`DragOut::let_go`]).
    pub fn for_helper(&mut self) {
        self.watches = false;
    }

    /// A button goes down next, at `at` if that is told with it.
    pub fn press(&mut self, at: Option<(i32, i32)>) {
        let at = at.or_else(|| unpack(self.shared.at.load(Ordering::Relaxed)));
        let mut seen = lock(&self.shared.seen);
        if seen.buttons == 0 {
            seen.press_at(at);
        }
    }

    /// Watches the borders of `exits`, in place of the ones before: at once,
    /// or where the system takes longer than [`START_WAIT`] to answer, as
    /// soon as a message comes after it did.
    fn watch(&mut self, exits: &[DragExit]) {
        {
            let mut seen = lock(&self.shared.seen);
            seen.borders = borders(exits, &self.hello);
            seen.exits = SIDES.map(|side| exits.iter().any(|e| e.side == number(side)));
        }
        if !self.watches {
            return;
        }
        // Sources of borders before that still start are not wanted.
        if let Some(Starting::Sources(..)) = self.starting {
            self.stop();
        }
        let system = self.system.clone();
        self.starting = apart("drag-out-look", move |tell| {
            let _ = tell.send((system.monitors)());
        })
        .map(|told| Starting::Monitors(exits.to_vec(), told));
        self.go_on(Instant::now() + START_WAIT);
        if self.starting.is_some() {
            log(
                "file drag out: the system does not answer yet; the borders are watched once it does",
            );
        }
    }

    /// Takes in what of [`DragOut::watch`] is done, waiting for the rest
    /// until `until`, not counting how long the sources of before take to stop.
    fn go_on(&mut self, mut until: Instant) {
        while let Some(starting) = self.starting.take() {
            let left = until.saturating_duration_since(Instant::now());
            match starting {
                Starting::Monitors(exits, told) => match told.recv_timeout(left) {
                    Ok(source) => {
                        let at = Instant::now();
                        self.start(&exits, &source);
                        until += at.elapsed();
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        self.starting = Some(Starting::Monitors(exits, told));
                        return;
                    }
                    Err(RecvTimeoutError::Disconnected) => {}
                },
                Starting::Sources(mut watching, told) => match told.recv_timeout(left) {
                    Ok(Started::Source(side, n, source)) => {
                        watching.push(format!("{side} ({n})"));
                        self.sources.push((side, source));
                        self.starting = Some(Starting::Sources(watching, told));
                    }
                    Ok(Started::NoSource) => {
                        if !self.no_source {
                            log("file drag out is not supported on this system yet");
                            self.no_source = true;
                        }
                        self.starting = Some(Starting::Sources(watching, told));
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        self.starting = Some(Starting::Sources(watching, told));
                        return;
                    }
                    Err(RecvTimeoutError::Disconnected) if watching.is_empty() => {}
                    Err(RecvTimeoutError::Disconnected) => log(format!(
                        "file drag out: watching the borders {}",
                        watching.join(", ")
                    )),
                },
            }
        }
    }

    /// Has sources start on the borders of `exits`, on a desktop the source
    /// sees as `source`.
    fn start(&mut self, exits: &[DragExit], source: &[Rect]) {
        if !exits.is_empty() && !source.is_empty() && numbering(&self.hello, source).is_none() {
            log(format!(
                "file drag out: the {} monitor(s) told to the server are not the {} the drag \
                 source sees; watching the outer borders on the sides that lead on",
                self.hello.len(),
                source.len()
            ));
        }
        let edges = edges(exits, &self.hello, source);
        if edges == self.edges {
            return;
        }
        self.stop();
        if edges.is_empty() {
            log("file drag out: no side of this screen leads to another screen");
            return;
        }
        self.edges = edges.clone();
        let (system, shared) = (self.system.clone(), self.shared.clone());
        let of = lock(&shared.seen).watching;
        self.starting = apart("drag-out-start", move |tell| {
            for side in SIDES {
                let mine: Vec<Edge> = edges.iter().copied().filter(|e| e.side == side).collect();
                if mine.is_empty() {
                    continue;
                }
                let told = match (system.source)() {
                    Some(source) => match shared.start(source, side, of, mine) {
                        Some(started) => tell.send(started),
                        None => Ok(()),
                    },
                    None => {
                        let _ = tell.send(Started::NoSource);
                        return;
                    }
                };
                if told.is_err() {
                    // Not wanted any more: a source not taken stops here.
                    return;
                }
            }
        })
        .map(|told| Starting::Sources(Vec::new(), told));
        if self.starting.is_none() {
            self.edges.clear();
        }
    }

    /// `Msg::DragSend`: the drag over a border crossed as copy `id`.
    fn send(&mut self, id: u64, files: &dyn Outbox) {
        let (over, last) = {
            let mut seen = lock(&self.shared.seen);
            let left = seen
                .left
                .take()
                .filter(|(_, _, at)| at.elapsed() < RECENT)
                .map(|(side, paths, _)| (side, paths));
            (seen.over.take().or(left), seen.last)
        };
        let side = match over {
            Some((side, paths)) => {
                let n = paths.len();
                if files.send_as(id, paths) {
                    log(format!(
                        "file drag crossed the {side} border: sending {n} item(s) as copy {id:016x}"
                    ));
                    self.sending = Some(id);
                    lock(&self.shared.seen).crossing = Some((id, None));
                } else {
                    log(format!(
                        "file drag crossed the {side} border, but file copy is off or has no \
                         channel: called off copy {id:016x}"
                    ));
                    (self.shared.send)(Msg::DragCancel { transfer_id: id });
                }
                Some(side)
            }
            None => {
                // It may have left the strip just before: its button-up
                // still comes, so the drag last seen is ended all the same.
                let side = last.filter(|(_, at)| at.elapsed() < RECENT).map(|(s, _)| s);
                log(format!(
                    "file drag crossed as copy {id:016x}, but none is over a border here: \
                     called off{}",
                    match side {
                        Some(s) => format!(", ending the drag last seen at the {s} border"),
                        None => String::new(),
                    }
                ));
                (self.shared.send)(Msg::DragCancel { transfer_id: id });
                side
            }
        };
        // The cursor is on the other screen either way: the drag here ends.
        self.end_crossed();
        // Kept back until the drag is declined, which is waited for next.
        let thrown = lock(&self.shared.seen).thrown.take();
        let Some(side) = side else {
            return;
        };
        if let Some((_, s)) = self.sources.iter_mut().find(|(s, _)| *s == side) {
            if let Some(declined) = s.crossing() {
                self.shared.hold_until(declined);
            }
            self.crossed = Some(side);
        }
        drop(thrown);
    }

    /// The button-up of `button`, made at `at`, comes next. As soon after the
    /// cursor came to a border that leads on, it may let go of a drag of files
    /// thrown over there, which the source there has yet to see: it is kept
    /// back until the server took that drag over (`Msg::DragSend`), or none
    /// can be seen there any more ([`SEEN_WITHIN`]). The cursor leaving after
    /// it waits as well; on the server it is over at once. Not what was
    /// pressed there already: a click at the border is none.
    pub fn let_go(&mut self, button: u8, at: Option<(i32, i32)>) {
        let mut seen = lock(&self.shared.seen);
        let held = seen.buttons == 1u32 << u32::from(button).min(31);
        let sinking = (seen.own.iter()).any(|o| o.leases > 0 && o.button != Button::Up);
        if !held || sinking || seen.by_helper || seen.away {
            return;
        }
        let Some(at) = at.or_else(|| unpack(self.shared.at.load(Ordering::Relaxed))) else {
            return;
        };
        seen.comes_to(at);
        let Some((side, since)) = seen.edge.filter(|_| !seen.pressed_there) else {
            return;
        };
        let (until, now) = (since + SEEN_WITHIN, Instant::now());
        let (true, Some(holder)) = (until > now, self.shared.holder.get()) else {
            return;
        };
        let (tell, over) = mpsc::channel();
        seen.thrown = Some(Thrown {
            until,
            left: false,
            _over: tell,
        });
        drop(seen);
        log(format!(
            "button let go {} ms after the cursor came to the {side} border: a file drag may be \
             seen there yet",
            (now - since).as_millis()
        ));
        holder.thrown(over, until - now);
    }

    /// Tells the source of the drag that crossed that it is over.
    fn end_crossed(&mut self) {
        let Some(side) = self.crossed.take() else {
            return;
        };
        if let Some((_, s)) = self.sources.iter_mut().find(|(s, _)| *s == side) {
            s.end_drag();
        }
    }

    /// Stops the sources, apart when that takes longer than [`STOP_WAIT`]; a
    /// drag reported over a border is gone with them.
    fn stop(&mut self) {
        self.end_crossed();
        // One that started and was not taken in yet is let go of beside them.
        let starting = self.starting.take();
        if !self.sources.is_empty() || starting.is_some() {
            let mut gone = std::mem::take(&mut self.sources);
            let (stopping, stopped) = mpsc::channel::<()>();
            // Not started, it stops them here as it lets go of them.
            let _ = thread::Builder::new()
                .name("drag-out-stop".into())
                .spawn(move || {
                    for (_, s) in &mut gone {
                        s.stop();
                    }
                    drop(starting);
                    drop(stopping);
                });
            if stopped.recv_timeout(STOP_WAIT) == Err(RecvTimeoutError::Timeout) {
                log("file drag out: the borders watched before are left to end by themselves");
            }
        }
        self.edges.clear();
        let mut seen = lock(&self.shared.seen);
        // Stopped sources see nothing more, and are not heard any more.
        seen.watching += 1;
        seen.caught = [None; 4];
        seen.stirs.clear();
        for o in &mut seen.own {
            o.over = None;
        }
        seen.sweep();
        if let Some((side, _)) = seen.over.take() {
            (self.shared.send)(Msg::DragOver {
                side: number(side),
                names: Vec::new(),
            });
        }
    }
}

impl Drop for DragOut {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drag::{DragHost, NoSink};
    use crate::inject::Cmd;
    use crate::session::command_of;
    use dnd::sink::{Beginner, Drag, DragCtl};

    const MON: Rect = Rect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    const RIGHT_MON: Rect = Rect {
        left: 1920,
        top: -180,
        right: 4480,
        bottom: 1260,
    };

    fn edge(side: Side, m: Option<usize>) -> Edge {
        Edge {
            side,
            server_monitor: m,
        }
    }

    /// `DragExits` with the sides in `sides` (bits in `SIDES` order) of
    /// monitor 0.
    fn exits(sides: u8) -> Msg {
        Msg::DragExits {
            exits: (0..4)
                .filter(|n| sides & (1 << n) != 0)
                .map(|side| DragExit { monitor: 0, side })
                .collect(),
        }
    }

    fn exit(monitor: u16, side: u8) -> DragExit {
        DragExit { monitor, side }
    }

    fn hello(x: i32, y: i32, w: u32, h: u32) -> proto::Monitor {
        proto::Monitor { x, y, w, h }
    }

    fn rect(left: i32, top: i32, w: i32, h: i32) -> Rect {
        Rect {
            left,
            top,
            right: left + w,
            bottom: top + h,
        }
    }

    #[test]
    fn the_monitors_hello_listed_are_found_among_the_sources() {
        // The source counts from the laptop, a second monitor to its left
        // and higher; `Hello` lists from the top left of the box.
        let source = [rect(0, 0, 1512, 982), rect(-2560, -458, 2560, 1440)];
        let listed = [hello(0, 0, 2560, 1440), hello(2560, 458, 1512, 982)];
        assert_eq!(numbering(&listed, &source), Some(vec![1, 0]));
        // A mirror (the same one twice) and one without an area are left
        // out, as `Hello` leaves them out.
        let mirrored = [
            rect(0, 0, 1512, 982),
            rect(0, 0, 0, 0),
            rect(-2560, -458, 2560, 1440),
            rect(0, 0, 1512, 982),
        ];
        assert_eq!(numbering(&listed, &mirrored), Some(vec![2, 0]));
        assert_eq!(numbering(&listed[..1], &source), None, "one is missing");
        assert_eq!(numbering(&[], &source), None);
        assert_eq!(numbering(&listed, &[]), None);
    }

    #[test]
    fn each_exit_is_the_border_of_its_monitor_even_between_two() {
        let source = [rect(0, 0, 1512, 982), rect(-2560, -458, 2560, 1440)];
        let listed = [hello(0, 0, 2560, 1440), hello(2560, 458, 1512, 982)];
        // The second monitor's right border and the laptop's left one meet:
        // exits all the same.
        let (left, right) = (0, 1);
        assert_eq!(
            edges(
                &[exit(0, left), exit(0, right), exit(1, left), exit(1, right)],
                &listed,
                &source
            ),
            vec![
                edge(Side::Left, Some(1)),
                edge(Side::Right, Some(1)),
                edge(Side::Left, Some(0)),
                edge(Side::Right, Some(0)),
            ]
        );
        // The same one twice, a monitor past the list, a side past the
        // bottom: once, and not at all.
        assert_eq!(
            edges(
                &[exit(1, right), exit(1, right), exit(2, left), exit(0, 4)],
                &listed,
                &source
            ),
            vec![edge(Side::Right, Some(0))]
        );
        // The whole desktop's side.
        assert_eq!(
            edges(&[exit(DragExit::DESKTOP, 3)], &listed, &source),
            vec![edge(Side::Bottom, None)]
        );
        // The source sees no monitors: the whole desktop's side.
        assert_eq!(
            edges(&[exit(0, right)], &listed, &[]),
            vec![edge(Side::Right, None)]
        );
        assert!(edges(&[], &listed, &source).is_empty());
    }

    #[test]
    fn exits_on_monitors_not_matched_are_the_outer_borders_of_their_sides() {
        // `Hello` listed one monitor where the source sees two: on each side
        // of an exit, the monitors with nothing against them there.
        let one = [hello(0, 0, 1920, 1080)];
        let all = [exit(0, 0), exit(0, 1), exit(0, 2), exit(0, 3)];
        assert_eq!(
            edges(&all, &one, &[RIGHT_MON, MON]),
            vec![
                edge(Side::Left, Some(1)),
                edge(Side::Right, Some(0)),
                edge(Side::Top, Some(0)),
                edge(Side::Top, Some(1)),
                edge(Side::Bottom, Some(0)),
                edge(Side::Bottom, Some(1)),
            ]
        );
        // Stacked: the lower one is against the upper one on its top.
        let below = Rect {
            top: 1080,
            bottom: 2160,
            ..MON
        };
        assert_eq!(
            edges(&[exit(0, 2), exit(0, 3)], &[], &[MON, below]),
            vec![edge(Side::Top, Some(0)), edge(Side::Bottom, Some(1))]
        );
    }

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Start(Vec<Edge>),
        Crossed,
        EndDrag,
        Stop,
    }

    /// What the fake sources were told, one entry per source made.
    #[derive(Default)]
    struct Made {
        calls: Vec<Vec<Call>>,
        on_files: Vec<Option<Arc<OnFiles>>>,
        /// The sources made from now on catch up.
        catches_up: bool,
        /// What tells that the drag that crosses is declined, once: at once
        /// without.
        declined: Option<Receiver<()>>,
        /// The next stop of a source lasts until this tells.
        stuck: Option<Receiver<()>>,
        /// The next start of a source lasts until this tells.
        slow: Option<Receiver<()>>,
        /// The monitors are told once this tells.
        unseen: Option<Receiver<()>>,
    }

    struct FakeSource {
        n: usize,
        made: Arc<Mutex<Made>>,
    }

    impl DragSource for FakeSource {
        fn start(&mut self, edges: Vec<Edge>, on_files: OnFiles) -> Result<(), String> {
            let slow = lock(&self.made).slow.take();
            if let Some(slow) = slow {
                let _ = slow.recv_timeout(Duration::from_secs(5));
            }
            let mut made = lock(&self.made);
            made.calls[self.n].push(Call::Start(edges));
            made.on_files[self.n] = Some(Arc::new(on_files));
            Ok(())
        }

        fn crossed(&mut self) {
            if let Some(declined) = self.crossing() {
                let _ = declined.recv_timeout(DECLINE_WAIT);
            }
        }

        fn crossing(&mut self) -> Option<Receiver<()>> {
            let mut made = lock(&self.made);
            made.calls[self.n].push(Call::Crossed);
            made.declined.take()
        }

        fn end_drag(&mut self) {
            lock(&self.made).calls[self.n].push(Call::EndDrag);
        }

        fn stop(&mut self) {
            let stuck = {
                let mut made = lock(&self.made);
                made.calls[self.n].push(Call::Stop);
                made.stuck.take()
            };
            if let Some(stuck) = stuck {
                let _ = stuck.recv_timeout(Duration::from_secs(5));
            }
        }

        fn catches_up(&self) -> bool {
            lock(&self.made).catches_up
        }
    }

    impl Drop for FakeSource {
        fn drop(&mut self) {
            let stopped = matches!(lock(&self.made).calls[self.n].last(), Some(Call::Stop));
            if !stopped {
                self.stop();
            }
        }
    }

    #[derive(Default)]
    struct FakeFiles {
        refuse: bool,
        /// Where copies come in; `/incoming` when `None`.
        root: Option<PathBuf>,
        sent: Mutex<Vec<(u64, Vec<PathBuf>)>>,
        cancelled: Mutex<Vec<u64>>,
    }

    impl Outbox for FakeFiles {
        fn send_as(&self, id: u64, paths: Vec<PathBuf>) -> bool {
            if self.refuse {
                return false;
            }
            lock(&self.sent).push((id, paths));
            true
        }

        fn dir_of(&self, id: u64) -> Option<PathBuf> {
            let root = self
                .root
                .clone()
                .unwrap_or_else(|| PathBuf::from("/incoming"));
            Some(root.join(format!("{id:x}")))
        }

        fn cancel(&self, id: u64) {
            lock(&self.cancelled).push(id);
        }
    }

    struct Rig {
        out: DragOut,
        made: Arc<Mutex<Made>>,
        to_server: Arc<Mutex<Vec<Msg>>>,
        /// What [`System::local`] tells.
        here: Arc<Mutex<Option<((i32, i32), bool)>>>,
        files: FakeFiles,
    }

    /// A drag out whose `Hello` listed `hellos`, on a system with a source
    /// when `has_source`, whose monitors are `monitors`.
    fn rig_with(has_source: bool, monitors: Vec<Rect>, hellos: Vec<proto::Monitor>) -> Rig {
        let made: Arc<Mutex<Made>> = Arc::default();
        let to_server: Arc<Mutex<Vec<Msg>>> = Arc::default();
        let here: Arc<Mutex<Option<((i32, i32), bool)>>> = Arc::default();
        let system = System {
            source: {
                let made = made.clone();
                Box::new(move || {
                    if !has_source {
                        return None;
                    }
                    let mut m = lock(&made);
                    m.calls.push(Vec::new());
                    m.on_files.push(None);
                    Some(Box::new(FakeSource {
                        n: m.calls.len() - 1,
                        made: made.clone(),
                    }) as Box<dyn DragSource>)
                })
            },
            monitors: {
                let made = made.clone();
                Box::new(move || {
                    let unseen = lock(&made).unseen.take();
                    if let Some(unseen) = unseen {
                        let _ = unseen.recv_timeout(Duration::from_secs(5));
                    }
                    monitors.clone()
                })
            },
            sink_dirs: Box::new(|id| vec![PathBuf::from(format!("/stream/{id:016x}"))]),
            local: {
                let here = here.clone();
                Box::new(move || *lock(&here))
            },
        };
        let mut out = {
            let to_server = to_server.clone();
            DragOut::new(system, Box::new(move |m| lock(&to_server).push(m)))
        };
        out.hello = hellos;
        Rig {
            out,
            made,
            to_server,
            here,
            files: FakeFiles::default(),
        }
    }

    fn rig() -> Rig {
        rig_with(true, vec![MON], vec![hello(0, 0, 1920, 1080)])
    }

    impl Rig {
        fn msg(&mut self, m: Msg) -> bool {
            self.out.msg(&m, &self.files)
        }

        /// [`Rig::msg`], and then what it has the sources do: they start and
        /// stop apart, and on a busy machine later than they are waited for.
        fn settled(&mut self, m: Msg) -> bool {
            let own = self.msg(m);
            until(self, |r| {
                let made = lock(&r.made);
                let on = |calls: &&Vec<Call>| calls.last() != Some(&Call::Stop);
                r.out.starting.is_none()
                    && made.calls.iter().filter(on).count() == r.out.sources.len()
            });
            own
        }

        /// Source number `n` reports `paths`, as from its thread.
        fn report(&self, n: usize, paths: &[&str]) {
            let on = lock(&self.made).on_files[n].clone().expect("started");
            on(paths.iter().map(PathBuf::from).collect());
        }

        fn calls(&self, n: usize) -> Vec<Call> {
            lock(&self.made).calls[n].clone()
        }

        fn sources(&self) -> usize {
            lock(&self.made).calls.len()
        }

        fn to_server(&self) -> Vec<Msg> {
            std::mem::take(&mut *lock(&self.to_server))
        }

        fn away(&self) -> (bool, u64) {
            let on = lock(&self.made).on_files[0].clone().expect("started");
            (on.away(), on.crossings())
        }

        /// Source number `n` handles what it had queued and answers the
        /// catch-up asked last.
        fn catch_up(&self, n: usize) {
            let on = lock(&self.made).on_files[n].clone().expect("started");
            on.caught_up(on.catch_up());
        }

        /// The copies whose drags are this client's own.
        fn owned(&self) -> Vec<u64> {
            lock(&self.out.shared.seen)
                .own
                .iter()
                .map(|o| o.id)
                .collect()
        }

        /// Copy `id` of `names` comes from the server.
        fn drag_files(&mut self, id: u64, names: &[&str]) -> PathBuf {
            let names = names.iter().map(|n| n.to_string()).collect();
            self.msg(Msg::DragFiles {
                transfer_id: id,
                names,
            });
            self.files.dir_of(id).unwrap()
        }
    }

    fn over(side: u8, names: &[&str]) -> Msg {
        Msg::DragOver {
            side,
            names: names.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// The way of the messages from the drags out through the drag core to
    /// the injector, as in the control thread.
    struct Way {
        r: Rig,
        ctl: DragCtl,
        cmds: mpsc::Sender<Cmd>,
        got: Receiver<Cmd>,
    }

    impl Way {
        /// With a drag of files over the right border, its button held.
        fn dragging() -> (Way, mpsc::Sender<()>) {
            let r = rig();
            let (cmds, got) = mpsc::channel();
            let sink = Beginner::start(Arc::new(Mutex::new(Box::new(NoSink)))).unwrap();
            let host = DragHost {
                cmds: cmds.clone().into(),
                own: r.out.own_drags(),
                count: Arc::default(),
                direct: None,
                order: Arc::default(),
                moved: Default::default(),
            };
            let drag = Drag::new(sink.sink().clone(), host, Box::new(|_| {})).apart(&sink);
            let ctl = DragCtl::start(drag).unwrap();
            let mut w = Way { r, ctl, cmds, got };
            w.r.settled(exits(0b0010));
            w.msg(Msg::Enter { x: 5, y: 5 });
            w.msg(LEFT_DOWN);
            w.msg(KEY_DOWN);
            w.r.report(0, &["/home/u/a.txt"]);
            let (decline, declined) = mpsc::channel();
            lock(&w.r.made).declined = Some(declined);
            assert_eq!(w.got.try_iter().count(), 3);
            (w, decline)
        }

        /// The cursor on this screen, no button down.
        fn idle() -> (Way, mpsc::Sender<()>) {
            let (mut w, decline) = Way::dragging();
            w.r.report(0, &[]);
            w.msg(LEFT_UP);
            w.msg(KEY_UP);
            w.got.try_iter().count();
            w.r.to_server();
            w.r.out
                .set_screen(1920, 1080, vec![hello(0, 0, 1920, 1080)]);
            (w, decline)
        }

        fn moved(&mut self, x: i32, y: i32) {
            self.r.out.pointer().moved(x, y);
        }

        fn press(&mut self) {
            self.msg(LEFT_DOWN);
        }

        /// A button pressed inside, taken to the right border and let go
        /// there, no drag seen yet.
        fn thrown() -> (Way, mpsc::Sender<()>) {
            let (mut w, decline) = Way::idle();
            w.moved(900, 500);
            w.press();
            w.moved(1919, 500);
            w.got.try_iter().count();
            w.msg(LEFT_UP);
            (w, decline)
        }

        fn msg(&mut self, m: Msg) {
            match m {
                Msg::Button { down: true, .. } => self.r.out.press(None),
                Msg::Button { button, .. } => self.r.out.let_go(button, None),
                _ => {}
            }
            if !self.r.msg(m.clone())
                && let Some(c) = command_of(&m).and_then(|c| self.ctl.cmd(c))
            {
                self.cmds.send(c).unwrap();
            }
        }

        /// The server's messages as the drag crosses.
        fn cross(&mut self) {
            self.msg(Msg::DragSend { transfer_id: 7 });
            self.msg(KEY_UP);
            self.msg(LEFT_UP);
            self.msg(Msg::Leave);
        }

        /// The next `n` commands to the injector.
        fn next(&self, n: usize) -> Vec<Option<Cmd>> {
            let wait = Duration::from_secs(5);
            (0..n).map(|_| self.got.recv_timeout(wait).ok()).collect()
        }
    }

    /// Thrown over: the button goes up as the cursor came to the border, and
    /// the source sees the drag only then, with the cursor gone already.
    #[test]
    fn the_button_up_of_a_drag_thrown_over_waits_until_the_drag_is_seen_and_crossed() {
        let (mut w, decline) = Way::thrown();
        w.msg(Msg::Leave);
        assert_eq!(w.got.try_iter().count(), 0, "neither goes in yet");
        assert_eq!(w.r.away(), (false, 0), "to the sources it is here");
        w.r.report(0, &["/home/u/a.txt"]);
        assert!(w.r.to_server().contains(&over(1, &["a.txt"])));
        w.msg(Msg::DragSend { transfer_id: 7 });
        assert_eq!(lock(&w.r.files.sent).len(), 1, "its files go out");
        assert_eq!(w.r.away(), (true, 1));
        assert_eq!(w.got.try_iter().count(), 0, "it would still drop here");
        drop(decline);
        let up = command_of(&LEFT_UP);
        assert_eq!(w.next(2), [up, Some(Cmd::Leave)]);
    }

    /// The button-up may have to go in before the server answers: the strip
    /// then reports the drag gone, whose files go out all the same.
    #[test]
    fn a_drag_thrown_over_goes_out_though_it_was_let_go_at_the_border_by_then() {
        let (mut w, _decline) = Way::thrown();
        w.msg(Msg::Leave);
        w.r.report(0, &["/home/u/a.txt"]);
        let up = command_of(&LEFT_UP);
        assert_eq!(w.next(2), [up, Some(Cmd::Leave)], "after SEEN_WITHIN");
        w.r.report(0, &[]);
        w.msg(Msg::DragSend { transfer_id: 7 });
        assert_eq!(lock(&w.r.files.sent).len(), 1);
    }

    /// With the input helper's input the buttons go there, and it only tells
    /// that the cursor left.
    #[test]
    fn a_drag_thrown_over_by_the_helpers_button_goes_out_once_it_was_let_go_here() {
        let mut r = rig();
        r.settled(exits(0b0010));
        r.msg(Msg::Helper(HelperNote::Here));
        r.msg(Msg::Helper(HelperNote::Away));
        r.report(0, &["/home/u/a.txt"]);
        r.report(0, &[]);
        r.msg(Msg::DragSend { transfer_id: 7 });
        assert_eq!(lock(&r.files.sent).len(), 1);
    }

    /// The helper watches no border, and keeps the button-up back at those it
    /// is told of.
    #[test]
    fn a_helper_keeps_a_button_up_back_as_well() {
        let mut r = rig();
        r.out.for_helper();
        r.msg(exits(0b0010));
        assert_eq!(r.sources(), 0);
        r.out.set_screen(1920, 1080, vec![hello(0, 0, 1920, 1080)]);
        r.msg(Msg::Enter { x: 5, y: 5 });
        r.out.press(None);
        r.msg(LEFT_DOWN);
        r.out.pointer().moved(1919, 5);
        r.out.let_go(0, None);
        let seen = lock(&r.out.shared.seen);
        assert_eq!(seen.edge.map(|e| e.0), Some(Side::Right));
    }

    #[test]
    fn a_button_up_waits_only_just_after_the_cursor_came_to_a_border_that_leads_on() {
        type Before = fn(&mut Way);
        let cases: [(&str, Before); 4] = [
            ("inside", |w| {
                w.moved(5, 5);
                w.press();
                w.moved(900, 5);
            }),
            ("at a border that leads nowhere", |w| {
                w.moved(5, 5);
                w.press();
                w.moved(0, 5);
            }),
            ("pressed there", |w| {
                w.moved(1919, 5);
                w.press();
                w.moved(1919, 9);
            }),
            ("there for long", |w| {
                w.moved(5, 5);
                w.press();
                w.moved(1919, 5);
                thread::sleep(SEEN_WITHIN);
            }),
        ];
        for (what, before) in cases {
            let (mut w, _decline) = Way::idle();
            before(&mut w);
            w.got.try_iter().count();
            w.msg(LEFT_UP);
            assert_eq!(w.got.try_recv().ok(), command_of(&LEFT_UP), "{what}");
        }
    }

    const LEFT_DOWN: Msg = Msg::Button {
        button: proto::BUTTON_LEFT,
        down: true,
    };
    const LEFT_UP: Msg = Msg::Button {
        button: proto::BUTTON_LEFT,
        down: false,
    };
    const KEY_DOWN: Msg = Msg::Key {
        code: 29,
        down: true,
    };
    const KEY_UP: Msg = Msg::Key {
        code: 29,
        down: false,
    };

    #[test]
    fn only_what_lets_the_button_go_waits_for_a_drag_that_crosses_to_be_declined() {
        let (mut w, decline) = Way::dragging();
        let started = Instant::now();
        w.cross();
        let took = started.elapsed();
        assert!(took < DECLINE_WAIT / 2, "held up {took:?}");
        assert_eq!(
            w.got.try_iter().collect::<Vec<_>>(),
            [command_of(&KEY_UP).unwrap()]
        );
        assert!(w.r.away().0, "the cursor left all the same");
        decline.send(()).unwrap();
        assert_eq!(w.next(2), [command_of(&LEFT_UP), Some(Cmd::Leave)]);
        w.msg(Msg::Enter { x: 9, y: 9 });
        assert_eq!(w.next(1), [Some(Cmd::Enter { x: 9, y: 9 })]);
        w.msg(LEFT_DOWN);
        assert_eq!(
            w.next(1),
            [command_of(&LEFT_DOWN)],
            "nothing waits any more"
        );
    }

    #[test]
    fn a_drag_that_is_not_declined_is_waited_for_only_so_long() {
        // On a Mac nothing that comes next waits for it: the button is let go
        // of before that.
        let waits = !cfg!(target_os = "macos");
        let back = Cmd::Enter { x: 9, y: 9 };
        for next in [None, Some(back), Some(Cmd::Disconnected)] {
            let (mut w, decline) = Way::dragging();
            let started = Instant::now();
            w.cross();
            assert_eq!(w.next(1), [command_of(&KEY_UP)]);
            match &next {
                // The cursor comes back: after what waits.
                Some(Cmd::Enter { x, y }) => w.msg(Msg::Enter { x: *x, y: *y }),
                Some(c) => w.cmds.send(w.ctl.cmd(*c).unwrap()).unwrap(),
                None => {}
            }
            assert_eq!(w.next(2), [command_of(&LEFT_UP), Some(Cmd::Leave)]);
            let took = started.elapsed();
            match next.is_none() || waits {
                true => assert!(took >= DECLINE_WAIT, "{next:?}: {took:?}"),
                false => assert!(took < DECLINE_WAIT / 4, "{next:?}: {took:?}"),
            }
            if next.is_some() {
                assert_eq!(w.next(1), [next]);
                // A button pressed then is not let go of by the one that waited.
                let _ = decline.send(());
                thread::sleep(Duration::from_millis(50));
                assert_eq!(w.got.try_recv().ok(), None, "{next:?}");
            }
            drop(decline);
        }
    }

    /// Has `r` take messages until `done`.
    fn until(r: &mut Rig, done: impl Fn(&Rig) -> bool) {
        let since = Instant::now();
        while !done(r) {
            assert!(since.elapsed() < Duration::from_secs(5));
            r.msg(Msg::Ping { t_us: 1 });
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_system_that_does_not_answer_holds_no_message_up() {
        for monitors in [true, false] {
            let mut r = rig();
            let (answer, waits) = mpsc::channel();
            if monitors {
                lock(&r.made).unseen = Some(waits);
            } else {
                lock(&r.made).slow = Some(waits);
            }
            let asked = Instant::now();
            r.msg(exits(0b0010));
            r.msg(Msg::Enter { x: 1, y: 1 });
            assert!(
                asked.elapsed() < Duration::from_secs(2),
                "{:?}",
                asked.elapsed()
            );
            assert!(r.out.sources.is_empty());
            // It answers: the border is watched, and a drag crosses there.
            answer.send(()).unwrap();
            until(&mut r, |r| r.out.sources.len() == 1);
            r.report(0, &["/home/u/a"]);
            r.msg(Msg::DragSend { transfer_id: 7 });
            assert_eq!(
                r.calls(0),
                [Call::Start(vec![edge(Side::Right, Some(0))]), Call::Crossed]
            );
        }
    }

    #[test]
    fn a_source_that_starts_too_late_is_stopped() {
        let mut r = rig();
        let (answer, waits) = mpsc::channel();
        lock(&r.made).slow = Some(waits);
        r.msg(exits(0b0010));
        // The borders changed meanwhile.
        r.msg(exits(0b0001));
        until(&mut r, |r| r.out.sources.len() == 1);
        assert_eq!(r.calls(1), [Call::Start(vec![edge(Side::Left, Some(0))])]);
        answer.send(()).unwrap();
        until(&mut r, |r| r.calls(0).last() == Some(&Call::Stop));
        assert_eq!(r.out.sources.len(), 1);
        // What it still sees is not told.
        lock(&r.to_server).clear();
        r.report(0, &["/home/u/a"]);
        assert!(lock(&r.to_server).is_empty());
    }

    #[test]
    fn a_source_hears_of_the_cursor_coming_until_it_is_stopped() {
        use std::sync::atomic::AtomicUsize;
        let mut r = rig();
        r.settled(exits(0b0010));
        let stirs = Arc::new(AtomicUsize::new(0));
        let on = |r: &Rig| {
            let stirs = stirs.clone();
            let on = lock(&r.made).on_files[0].clone().unwrap();
            assert!(on.on_stir(Arc::new(move || {
                stirs.fetch_add(1, Ordering::Relaxed);
            })));
        };
        on(&r);
        let heard = |r: &mut Rig, m| {
            r.msg(m);
            stirs.swap(0, Ordering::Relaxed)
        };
        assert_eq!(heard(&mut r, Msg::Enter { x: 1, y: 1 }), 1);
        assert_eq!(heard(&mut r, Msg::Leave), 0);
        assert_eq!(heard(&mut r, Msg::Helper(HelperNote::Here)), 1);
        assert_eq!(heard(&mut r, Msg::Helper(HelperNote::Away)), 0);
        // Stopped, though it goes on, and asks too late.
        r.settled(exits(0));
        on(&r);
        assert_eq!(heard(&mut r, Msg::Enter { x: 1, y: 1 }), 0);
    }

    #[test]
    fn a_source_hears_of_a_held_button_near_a_border_and_of_no_other_move() {
        use std::sync::atomic::AtomicUsize;
        let mut r = rig();
        r.out.set_screen(1920, 1080, vec![hello(0, 0, 1920, 1080)]);
        r.settled(exits(0b0010));
        let stirs = Arc::new(AtomicUsize::new(0));
        let n = stirs.clone();
        let on = lock(&r.made).on_files[0].clone().unwrap();
        assert!(on.on_stir(Arc::new(move || {
            n.fetch_add(1, Ordering::Relaxed);
        })));
        let told = || stirs.swap(0, Ordering::Relaxed);
        let pointer = r.out.pointer();
        r.msg(Msg::Enter { x: 1000, y: 500 });
        told();
        let (near, far) = (1920 - NEAR_BORDER, 1000);
        pointer.moved(near, 500);
        assert_eq!(told(), 0, "no button");
        let button = |down| Msg::Button { button: 1, down };
        r.msg(button(true));
        pointer.moved(near, 500);
        assert_eq!(told(), 0, "the press has yet to land");
        thread::sleep(dnd::source::PRESS_LANDED);
        pointer.moved(near - 1, 500);
        assert_eq!(told(), 0, "not near yet");
        for x in near..1920 {
            pointer.moved(x, 500);
        }
        assert_eq!(told(), 2, "once near, not at every move");
        pointer.moved(far, 500);
        // Held up by nobody: the next move tells.
        let seen = lock(&r.out.shared.seen);
        pointer.moved(near, 500);
        assert_eq!(told(), 0);
        drop(seen);
        pointer.moved(near, 501);
        assert_eq!(told(), 1);
        r.msg(button(false));
        pointer.moved(far, 500);
        pointer.moved(near, 500);
        assert_eq!(told(), 0, "let go");
    }

    #[test]
    fn a_source_slow_to_stop_holds_nothing_up_and_is_not_heard_any_more() {
        let mut r = rig();
        lock(&r.made).catches_up = true;
        r.settled(exits(0b0010));
        r.report(0, &["/home/u/old.txt"]);
        let (go, stuck) = mpsc::channel();
        lock(&r.made).stuck = Some(stuck);
        r.to_server();
        r.settled(exits(0b0011));
        assert_eq!(r.calls(0).last(), Some(&Call::Stop));
        assert_eq!(r.to_server(), [over(1, &[])], "its drag is gone");
        assert_eq!(r.sources(), 3);
        // Number 2 watches the right border now, number 0 no more.
        r.report(0, &["/home/u/old.txt"]);
        assert_eq!(r.to_server(), []);
        r.report(2, &["/home/u/new.txt"]);
        assert_eq!(r.to_server(), [over(1, &["new.txt"])]);
        r.report(0, &[]);
        assert_eq!(r.to_server(), [], "the drag of the new one goes on");
        let old = lock(&r.made).on_files[0].clone().unwrap();
        old.caught_up(u64::MAX);
        assert_eq!(lock(&r.out.shared.seen).caught[1], Some(0));
        go.send(()).expect("nothing waited for it to stop");
    }

    #[test]
    fn drag_exits_start_a_source_for_each_side_and_again_only_on_a_change() {
        let mut r = rig();
        assert!(r.settled(exits(0b0101)));
        assert_eq!(r.sources(), 2);
        assert_eq!(
            r.calls(0),
            vec![Call::Start(vec![edge(Side::Left, Some(0))])]
        );
        assert_eq!(
            r.calls(1),
            vec![Call::Start(vec![edge(Side::Top, Some(0))])]
        );

        assert!(r.settled(exits(0b0101)));
        assert_eq!(r.sources(), 2, "the same sides: kept");

        assert!(r.settled(exits(0b0010)));
        assert_eq!(r.calls(0).last(), Some(&Call::Stop));
        assert_eq!(r.calls(1).last(), Some(&Call::Stop));
        assert_eq!(
            r.calls(2),
            vec![Call::Start(vec![edge(Side::Right, Some(0))])]
        );

        assert!(r.settled(exits(0)));
        assert_eq!(r.calls(2).last(), Some(&Call::Stop));
        assert_eq!(r.sources(), 3);
        assert!(r.to_server().is_empty());

        assert!(!r.msg(Msg::Ping { t_us: 1 }), "not for the drag");
    }

    #[test]
    fn a_drag_over_a_border_goes_to_the_server_with_its_side() {
        let mut r = rig();
        r.settled(exits(0b1010));
        r.report(0, &["/home/u/a.txt", "/home/u/Dir", "/tmp/A.TXT"]);
        assert_eq!(r.to_server(), vec![over(1, &["a.txt", "Dir", "A (2).TXT"])]);

        // Gone from another side than the one it is at: nothing.
        r.report(1, &[]);
        assert!(r.to_server().is_empty());
        r.report(0, &[]);
        assert_eq!(r.to_server(), vec![over(1, &[])]);
        r.report(0, &[]);
        assert!(r.to_server().is_empty(), "told once");

        r.report(1, &["/x/b"]);
        assert_eq!(r.to_server(), vec![over(3, &["b"])]);
        // The borders change under the drag: it is gone with them.
        r.settled(exits(0b0001));
        assert_eq!(r.to_server(), vec![over(3, &[])]);
    }

    #[test]
    fn drag_send_sends_the_files_as_that_copy_and_ends_the_drag_here() {
        let mut r = rig();
        r.settled(exits(0b0011));
        r.report(1, &["/d/a", "/d/b"]);
        r.to_server();
        assert!(r.msg(Msg::DragSend { transfer_id: 7 }));
        assert_eq!(
            *lock(&r.files.sent),
            vec![(7, vec![PathBuf::from("/d/a"), PathBuf::from("/d/b")])]
        );
        assert_eq!(r.calls(1).last(), Some(&Call::Crossed));
        assert!(!r.calls(0).contains(&Call::Crossed), "only the drag's side");
        assert!(r.to_server().is_empty(), "no call-off");

        // The button-up and Leave follow; coming back tells the source once.
        assert!(!r.msg(Msg::Leave));
        assert!(!r.msg(Msg::Enter { x: 0, y: 0 }));
        assert_eq!(r.calls(1).last(), Some(&Call::EndDrag));
        r.msg(Msg::Enter { x: 0, y: 0 });
        let ends = r.calls(1).iter().filter(|c| **c == Call::EndDrag).count();
        assert_eq!(ends, 1);

        // That drag is used up: another DragSend has nothing to send.
        r.msg(Msg::DragSend { transfer_id: 8 });
        assert_eq!(r.to_server(), vec![Msg::DragCancel { transfer_id: 8 }]);
        assert_eq!(lock(&r.files.sent).len(), 1);
    }

    #[test]
    fn files_that_cannot_go_call_the_copy_off_and_still_end_the_drag() {
        let mut r = rig();
        r.files.refuse = true;
        r.settled(exits(0b0001));
        r.report(0, &["/d/a"]);
        r.to_server();
        r.msg(Msg::DragSend { transfer_id: 9 });
        assert_eq!(r.to_server(), vec![Msg::DragCancel { transfer_id: 9 }]);
        assert_eq!(r.calls(0).last(), Some(&Call::Crossed));
    }

    #[test]
    fn the_drag_the_sink_started_is_not_reported() {
        let mut r = rig();
        r.settled(exits(0b0001));
        let names = vec!["a".to_string()];
        assert!(
            !r.msg(Msg::DragFiles {
                transfer_id: 0x2a,
                names
            }),
            "the sink still gets it"
        );
        let dir = r.files.dir_of(0x2a).unwrap();
        let inside = dir.join("a");
        r.report(0, &[inside.to_str().unwrap()]);
        r.report(0, &[]);
        assert!(r.to_server().is_empty());
        // Nor where the sink mounted the copy still coming.
        r.report(0, &["/stream/000000000000002a/a"]);
        r.report(0, &[]);
        assert!(r.to_server().is_empty());
        r.report(0, &["/stream/000000000000002b/a"]);
        r.report(0, &[]);
        assert_eq!(r.to_server(), vec![over(0, &["a"]), over(0, &[])]);

        r.report(0, &["/home/u/a"]);
        assert_eq!(r.to_server(), vec![over(0, &["a"])]);
    }

    #[test]
    fn a_crossing_just_after_the_drag_left_still_ends_it_here() {
        let mut r = rig();
        r.settled(exits(0b0011));
        r.report(1, &["/d/a"]);
        r.report(1, &[]);
        r.to_server();
        r.msg(Msg::DragSend { transfer_id: 4 });
        assert_eq!(r.to_server(), vec![Msg::DragCancel { transfer_id: 4 }]);
        assert!(lock(&r.files.sent).is_empty());
        assert_eq!(r.calls(1).last(), Some(&Call::Crossed));
        assert!(!r.calls(0).contains(&Call::Crossed));
        r.msg(Msg::Enter { x: 0, y: 0 });
        assert_eq!(r.calls(1).last(), Some(&Call::EndDrag));
    }

    #[test]
    fn a_call_off_from_the_server_stops_sending_that_copy_only() {
        let mut r = rig();
        r.settled(exits(0b0001));
        r.report(0, &["/d/a"]);
        r.msg(Msg::DragSend { transfer_id: 7 });
        assert!(
            !r.msg(Msg::DragCancel { transfer_id: 99 }),
            "the sink's drags still get it"
        );
        assert!(lock(&r.files.cancelled).is_empty());
        assert!(!r.msg(Msg::DragCancel { transfer_id: 7 }));
        assert_eq!(*lock(&r.files.cancelled), vec![7]);
        r.msg(Msg::DragCancel { transfer_id: 7 });
        assert_eq!(*lock(&r.files.cancelled), vec![7], "once");
    }

    #[test]
    fn sink_paths_compare_as_windows_paths() {
        let dirs = [PathBuf::from(r"C:\Users\U\AppData\Local\floe\incoming\2A")];
        let p = |s: &str| vec![PathBuf::from(s)];
        assert!(from_sink(
            &p(r"\\?\c:\users\u\appdata\local\floe\incoming\2a\a.txt"),
            &dirs
        ));
        assert!(from_sink(
            &p("C:/Users/U/AppData/Local/floe/incoming/2a/Dir/"),
            &dirs
        ));
        assert!(!from_sink(
            &p(r"C:\Users\U\AppData\Local\floe\incoming\2ab\a"),
            &dirs
        ));
        assert!(!from_sink(
            &[
                PathBuf::from(r"C:\Users\U\AppData\Local\floe\incoming\2a\a"),
                PathBuf::from(r"C:\Users\U\Desktop\b"),
            ],
            &dirs
        ));
        assert!(from_sink(
            &p(r"\\?\UNC\host\share\in\1\x"),
            &[PathBuf::from(r"\\host\Share\in\1")]
        ));
        assert!(!from_sink(&p(r"C:\a"), &[]));
    }

    #[cfg(unix)]
    #[test]
    fn sink_paths_compare_by_where_they_really_are() {
        let root = std::env::temp_dir().join(format!("floe-drag-out-{}", std::process::id()));
        let real = root.join("real");
        let link = root.join("link");
        let file = real.join("2a").join("a.txt");
        std::fs::create_dir_all(real.join("2a")).unwrap();
        std::fs::write(&file, b"x").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let got = (
            from_sink(std::slice::from_ref(&file), &[link.join("2a")]),
            from_sink(std::slice::from_ref(&file), &[link.join("2b")]),
        );
        std::fs::remove_file(&file).unwrap();
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir(real.join("2a")).unwrap();
        std::fs::remove_dir(&real).unwrap();
        std::fs::remove_dir(&root).unwrap();
        assert_eq!(got, (true, false));
    }

    #[test]
    fn the_sources_learn_when_the_cursor_leaves_this_screen() {
        let mut r = rig();
        r.settled(exits(0b0001));
        assert_eq!(r.away(), (true, 0), "not entered yet");
        r.msg(Msg::Enter { x: 5, y: 5 });
        assert_eq!(r.away(), (false, 0));
        r.msg(Msg::Leave);
        assert_eq!(r.away(), (true, 1));
    }

    #[test]
    fn near_is_within_near_of_that_border() {
        let size = Some((1920, 1080));
        let at = |x, y| Some((x, y));
        assert!(near(Side::Left, at(0, 500), size, &[], NEAR));
        assert!(near(Side::Left, at(NEAR - 1, 500), size, &[], NEAR));
        assert!(!near(Side::Left, at(NEAR, 500), size, &[], NEAR));
        assert!(near(Side::Right, at(1919, 0), size, &[], NEAR));
        assert!(near(Side::Right, at(1920 - NEAR, 0), size, &[], NEAR));
        assert!(!near(Side::Right, at(1920 - NEAR - 1, 0), size, &[], NEAR));
        assert!(near(Side::Top, at(900, NEAR - 1), size, &[], NEAR));
        assert!(!near(Side::Top, at(900, NEAR), size, &[], NEAR));
        assert!(near(Side::Bottom, at(5, 1080 - NEAR), size, &[], NEAR));
        assert!(!near(Side::Bottom, at(5, 1080 - NEAR - 1), size, &[], NEAR));
        // Not known: near.
        assert!(near(Side::Left, None, size, &[], NEAR));
        assert!(near(Side::Left, at(1000, 500), None, &[], NEAR));
        // Positions off the screen, as a negative one, pack and unpack.
        for (x, y) in [(0, 0), (-5, 7), (i32::MAX, i32::MIN), (1919, -1)] {
            assert_eq!(unpack(pack(x, y)), Some((x, y)));
        }
        assert_eq!(unpack(NOWHERE), None);
    }

    #[test]
    fn near_a_monitor_border_is_on_that_monitor_within_near_of_it() {
        // A second monitor, then the laptop lower right of it: the borders
        // where they meet lead on.
        let desk = [hello(0, 0, 2560, 1440), hello(2560, 458, 1512, 982)];
        let size = Some((4072, 1440));
        let at = |x, y| Some((x, y));
        let right = &desk[..1];
        assert!(near(Side::Right, at(2559, 700), size, right, NEAR));
        assert!(near(Side::Right, at(2560 - NEAR, 0), size, right, NEAR));
        assert!(!near(
            Side::Right,
            at(2560 - NEAR - 1, 700),
            size,
            right,
            NEAR
        ));
        assert!(
            !near(Side::Right, at(2560, 700), size, right, NEAR),
            "the laptop"
        );
        assert!(
            !near(Side::Right, at(4071, 700), size, right, NEAR),
            "the right of the screen"
        );
        let left = &desk[1..];
        assert!(near(Side::Left, at(2560, 900), size, left, NEAR));
        assert!(near(Side::Left, at(2560 + NEAR - 1, 458), size, left, NEAR));
        assert!(!near(Side::Left, at(2560 + NEAR, 900), size, left, NEAR));
        assert!(
            !near(Side::Left, at(2560, 457), size, left, NEAR),
            "above it"
        );
        assert!(!near(Side::Left, at(0, 900), size, left, NEAR));
        // The laptop's top, lower than the screen's.
        assert!(near(Side::Top, at(3000, 458), size, left, NEAR));
        assert!(!near(Side::Top, at(3000, 458 + NEAR), size, left, NEAR));
        assert!(!near(Side::Top, at(100, 0), size, left, NEAR));
        assert!(near(Side::Bottom, at(100, 1439), size, &desk, NEAR));
        assert!(near(Side::Bottom, at(3000, 1439), size, &desk, NEAR));
        assert!(near(Side::Left, None, size, left, NEAR));

        let (l, r, t) = (0, 1, 2);
        let b = borders(&[exit(0, r), exit(1, l), exit(0, t), exit(1, t)], &desk);
        assert_eq!(
            b,
            [
                desk[1..].to_vec(),
                desk[..1].to_vec(),
                desk.to_vec(),
                vec![]
            ]
        );
        // The whole desktop, or a monitor not listed: the whole side.
        let b = borders(&[exit(1, l), exit(DragExit::DESKTOP, l), exit(2, r)], &desk);
        assert_eq!(b, [vec![], vec![], vec![], vec![]]);
        let b = borders(&[exit(0, r), exit(0, 4)], &[]);
        assert_eq!(b, [vec![], vec![], vec![], vec![]]);
    }

    #[test]
    fn a_held_button_near_a_border_between_monitors_says_a_drag_may_come_there() {
        let desk = vec![hello(0, 0, 2560, 1440), hello(2560, 458, 1512, 982)];
        let source = vec![rect(0, 0, 1512, 982), rect(-2560, -458, 2560, 1440)];
        let mut r = rig_with(true, source, desk.clone());
        r.out.set_screen(4072, 1440, desk);
        let (left, right) = (0, 1);
        r.settled(Msg::DragExits {
            exits: vec![exit(1, left), exit(0, right)],
        });
        let on = |n: usize| lock(&r.made).on_files[n].clone().expect("started");
        let (to_left, to_right) = (on(0), on(1));
        let pointer = r.out.pointer();
        r.msg(Msg::Enter { x: 2559, y: 700 });
        r.msg(Msg::Button {
            button: 1,
            down: true,
        });
        assert!(to_right.near() && !to_left.near());
        pointer.moved(2560, 900);
        assert!(to_left.near() && !to_right.near());
        pointer.moved(4071, 900);
        assert!(!to_left.near() && !to_right.near());
        pointer.moved(10, 900);
        assert!(!to_left.near() && !to_right.near());
    }

    #[test]
    fn a_cursor_the_helper_moves_is_watched_where_the_system_has_it() {
        let mut r = rig();
        r.out.set_screen(1920, 1080, vec![hello(0, 0, 1920, 1080)]);
        r.settled(exits(0b0011));
        let on = |n: usize| lock(&r.made).on_files[n].clone().expect("started");
        let (left, right) = (on(0), on(1));
        let here = r.here.clone();
        let is = |at, held| *lock(&here) = Some((at, held));
        is((1900, 500), true);
        assert!(!right.near(), "not asked for while the server says");
        r.msg(Msg::Helper(HelperNote::Here));
        assert!(right.near() && !left.near());
        is((40, 500), true);
        assert!(left.near() && !right.near());
        is((40, 500), false);
        assert!(!left.near(), "no button");
        is((40, 500), true);
        r.msg(Msg::Helper(HelperNote::Away));
        assert!(!left.near(), "the cursor left");
        // The input comes here: the server's messages tell again.
        r.msg(Msg::Helper(HelperNote::Here));
        r.msg(Msg::Enter { x: 1900, y: 500 });
        assert!(!left.near() && !right.near());
        r.msg(Msg::Helper(HelperNote::Here));
        assert!(left.near());
        r.msg(Msg::Helper(HelperNote::Off));
        assert!(!left.near());
    }

    #[test]
    fn a_drag_the_helper_let_go_of_before_its_crossing_is_told_still_goes() {
        let mut r = rig();
        r.settled(exits(0b0011));
        r.msg(Msg::Helper(HelperNote::Here));
        r.report(1, &["/d/a"]);
        r.report(1, &[]);
        r.to_server();
        r.msg(Msg::DragSend { transfer_id: 7 });
        assert_eq!(*lock(&r.files.sent), [(7, vec![PathBuf::from("/d/a")])]);
        assert!(r.to_server().is_empty(), "no call-off");
        // Used up, and not kept past the next time the cursor comes.
        r.msg(Msg::DragSend { transfer_id: 8 });
        assert_eq!(r.to_server(), [Msg::DragCancel { transfer_id: 8 }]);
        r.report(1, &["/d/b"]);
        r.report(1, &[]);
        r.msg(Msg::Helper(HelperNote::Away));
        r.msg(Msg::Helper(HelperNote::Here));
        r.to_server();
        r.msg(Msg::DragSend { transfer_id: 9 });
        assert_eq!(r.to_server(), [Msg::DragCancel { transfer_id: 9 }]);
    }

    #[test]
    fn a_drag_at_rest_is_on_the_last_pixel_of_the_border_with_its_button_held() {
        let mut r = rig();
        r.out.set_screen(1920, 1080, vec![hello(0, 0, 1920, 1080)]);
        r.settled(exits(0b0011));
        let on = |n: usize| lock(&r.made).on_files[n].clone().expect("started");
        let (left, right) = (on(0), on(1));
        let pointer = r.out.pointer();
        let press = |down| Msg::Button { button: 1, down };
        r.msg(Msg::Enter { x: 1919, y: 500 });
        assert_eq!(right.at_border(), None, "no button");
        r.msg(press(true));
        assert_eq!(right.at_border(), Some((1919, 500)));
        assert_eq!(left.at_border(), None);
        pointer.moved(1918, 500);
        assert_eq!(right.at_border(), None, "the server does not cross here");
        pointer.moved(0, 7);
        assert_eq!((left.at_border(), right.at_border()), (Some((0, 7)), None));
        r.msg(press(false));
        assert_eq!(left.at_border(), None, "let go of");
        r.msg(press(true));
        r.msg(Msg::Leave);
        assert_eq!(left.at_border(), None, "gone over");
        // A drag the server carries in: its button is the sink's.
        r.msg(Msg::Enter { x: 0, y: 7 });
        r.drag_files(0x81, &["a"]);
        let lease = r.out.own_drags().lease(0x81);
        r.msg(press(true));
        assert_eq!(left.at_border(), None, "the sink's drag");
        drop(lease);
        assert_eq!(left.at_border(), Some((0, 7)));

        let looks = Arc::new(AtomicU64::new(0));
        left.look_again();
        let n = looks.clone();
        r.out.look_again_by(Box::new(move || {
            n.fetch_add(1, Ordering::Relaxed);
        }));
        left.look_again();
        assert_eq!(looks.load(Ordering::Relaxed), 1);
        assert!(r.to_server().is_empty());
    }

    #[test]
    fn a_held_button_near_a_border_says_a_drag_may_come_there() {
        let mut r = rig();
        r.out.set_screen(1920, 1080, vec![hello(0, 0, 1920, 1080)]);
        r.settled(exits(0b0011));
        let on = |n: usize| lock(&r.made).on_files[n].clone().expect("started");
        let (left, right) = (on(0), on(1));
        let pointer = r.out.pointer();
        r.msg(Msg::Enter { x: 1000, y: 500 });
        assert!(!left.near() && !right.near(), "no button");
        r.msg(Msg::Button {
            button: 1,
            down: true,
        });
        assert!(!left.near() && !right.near(), "away from both borders");
        pointer.moved(40, 500);
        assert!(left.near() && !right.near());
        pointer.moved(1900, 500);
        assert!(!left.near() && right.near());
        // Another button goes up: the first is still held.
        r.msg(Msg::Button {
            button: 3,
            down: true,
        });
        r.msg(Msg::Button {
            button: 3,
            down: false,
        });
        assert!(right.near());
        r.msg(Msg::Button {
            button: 1,
            down: false,
        });
        assert!(!right.near(), "all up");
        // Leaving lets go of the buttons; Enter tells where the cursor is.
        r.msg(Msg::Button {
            button: 1,
            down: true,
        });
        r.msg(Msg::Leave);
        assert!(!right.near());
        r.msg(Msg::Enter { x: 0, y: 300 });
        r.msg(Msg::Button {
            button: 1,
            down: true,
        });
        assert!(left.near() && !right.near());
        r.msg(Msg::Button {
            button: 1,
            down: false,
        });
        // A drag the server carries in: its button is the sink's.
        let own = r.out.own_drags();
        r.drag_files(0x81, &["a"]);
        let lease = own.lease(0x81);
        r.msg(Msg::Button {
            button: 1,
            down: true,
        });
        assert!(!left.near(), "the sink's drag");
        drop(lease);
        assert!(left.near(), "over");
        assert!(r.to_server().is_empty());
    }

    #[test]
    fn a_drop_that_never_ends_does_not_keep_later_drags_here() {
        let mut r = rig();
        r.out.set_screen(1920, 1080, vec![hello(0, 0, 1920, 1080)]);
        r.settled(exits(0b0001));
        let left = lock(&r.made).on_files[0].clone().expect("started");
        let button = |down| Msg::Button { button: 1, down };
        for before in [false, true] {
            r.msg(Msg::Enter { x: 0, y: 300 });
            let id = 0x91 + u64::from(before);
            if before {
                r.msg(button(true));
            }
            let own = r.out.own_drags();
            let core = own.lease(id);
            if !before {
                r.msg(button(true));
            }
            let sink = own.lease(id);
            drop(core);
            assert!(!left.near(), "the sink's drag");
            r.msg(button(false));
            // Its thread begins late.
            let late = own.lease(id);
            r.msg(button(true));
            assert!(left.near(), "a drag of a program here");
            r.msg(button(false));
            std::mem::forget((sink, late));
        }
    }

    #[test]
    fn without_a_source_drags_out_are_off_and_a_crossing_is_called_off() {
        let mut r = rig_with(false, Vec::new(), Vec::new());
        assert!(r.settled(exits(0b1111)));
        assert_eq!(r.sources(), 0);
        assert!(r.msg(Msg::DragSend { transfer_id: 3 }));
        assert_eq!(r.to_server(), vec![Msg::DragCancel { transfer_id: 3 }]);
        assert!(lock(&r.files.sent).is_empty());
    }

    #[test]
    fn dropping_it_stops_the_sources() {
        let mut r = rig();
        r.settled(exits(0b0001));
        let made = r.made.clone();
        drop(r.out);
        assert_eq!(lock(&made).calls[0].last(), Some(&Call::Stop));
    }

    #[test]
    fn quick_drags_of_the_sink_a_source_sees_late_are_never_reported() {
        let mut r = rig();
        lock(&r.made).catches_up = true;
        r.settled(exits(0b0001));
        let own = r.out.own_drags();
        let ids = [0x11, 0x12, 0x13, 0x14, 0x15];
        let mut dirs = Vec::new();
        for id in ids {
            dirs.push(r.drag_files(id, &["a", "Dir"]));
            let core = own.lease(id);
            let sink = own.lease(id);
            // The core is done with it, then the sink's drag thread.
            drop(core);
            drop(sink);
        }
        assert_eq!(r.owned(), ids, "the source has not caught up");
        // The source, behind, sees each of them only now.
        for dir in &dirs {
            r.report(
                0,
                &[
                    dir.join("a").to_str().unwrap(),
                    dir.join("Dir").to_str().unwrap(),
                ],
            );
            r.report(0, &[]);
        }
        assert!(r.to_server().is_empty());
        r.catch_up(0);
        assert!(r.owned().is_empty(), "let go once caught up");
    }

    #[test]
    fn a_source_that_saw_the_sink_s_drag_has_to_see_it_go() {
        let mut r = rig();
        lock(&r.made).catches_up = true;
        r.settled(exits(0b0011));
        let own = r.out.own_drags();
        let dir = r.drag_files(0x21, &["a"]);
        let lease = own.lease(0x21);
        r.report(1, &[dir.join("a").to_str().unwrap()]);
        drop(lease);
        r.catch_up(0);
        r.catch_up(1);
        assert_eq!(r.owned(), [0x21], "still over the right border");
        // Another side going empty is not that drag going.
        r.report(0, &[]);
        assert_eq!(r.owned(), [0x21]);
        r.report(1, &[]);
        assert!(r.owned().is_empty());
        assert!(r.to_server().is_empty());
    }

    #[test]
    fn a_source_that_reports_only_while_the_drag_runs_lets_go_with_the_leases() {
        let mut r = rig();
        r.settled(exits(0b0001));
        let own = r.out.own_drags();
        r.drag_files(0x31, &["a"]);
        let lease = own.lease(0x31);
        assert_eq!(r.owned(), [0x31]);
        drop(lease);
        assert!(r.owned().is_empty());
    }

    #[test]
    fn the_user_s_drag_is_reported_while_the_sink_s_go_on_and_after() {
        let mut r = rig();
        lock(&r.made).catches_up = true;
        r.settled(exits(0b0001));
        let own = r.out.own_drags();
        let dir = r.drag_files(0x41, &["a"]);
        let lease = own.lease(0x41);
        r.report(0, &["/home/u/a", "/home/u/Dir"]);
        assert_eq!(r.to_server(), vec![over(0, &["a", "Dir"])]);
        r.report(0, &[]);
        assert_eq!(r.to_server(), vec![over(0, &[])]);
        // Files of the copy with one from elsewhere: the user's.
        r.report(0, &[dir.join("a").to_str().unwrap(), "/home/u/b"]);
        assert_eq!(r.to_server(), vec![over(0, &["a", "b"])]);
        r.report(0, &[]);
        r.to_server();
        // Over: the copy's own files are the user's to drag now.
        drop(lease);
        r.catch_up(0);
        assert!(r.owned().is_empty());
        r.report(0, &[dir.join("a").to_str().unwrap()]);
        assert_eq!(r.to_server(), vec![over(0, &["a"])]);
    }

    /// A folder removed again when dropped.
    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_drag_of_folders_and_files_from_the_sink_is_one_and_not_reported() {
        let t = TempDir(
            std::env::temp_dir().join(format!("floe-drag-out-mixed-{}", std::process::id())),
        );
        let mut r = rig();
        r.files.root = Some(t.0.clone());
        lock(&r.made).catches_up = true;
        r.settled(exits(0b0001));
        let own = r.out.own_drags();
        let mut names: Vec<String> = (0..3).map(|i| format!("Folder {i}")).collect();
        names.extend((0..50).map(|i| format!("file {i}.txt")));
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let dir = r.drag_files(0x51, &refs);
        // The copy comes in: folders with folders in them, and files.
        for n in &names[..3] {
            let deep = dir.join(n).join("sub").join("deeper");
            std::fs::create_dir_all(&deep).unwrap();
            std::fs::write(deep.join("x.bin"), b"x").unwrap();
            std::fs::write(dir.join(n).join("top.txt"), b"t").unwrap();
        }
        for n in &names[3..] {
            std::fs::write(dir.join(n), b"f").unwrap();
        }
        let lease = own.lease(0x51);
        let paths: Vec<String> = names
            .iter()
            .map(|n| dir.join(n).to_string_lossy().into_owned())
            .collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        r.report(0, &refs);
        r.report(0, &[]);
        assert!(r.to_server().is_empty());
        assert_eq!(r.owned(), [0x51]);
        drop(lease);
        r.catch_up(0);
        assert!(r.owned().is_empty());
    }

    /// A sink whose drag runs on until the test lets its lease go.
    #[derive(Clone, Default)]
    struct LongSink {
        kept: Arc<Mutex<Vec<Lease>>>,
        cancelled: Arc<Mutex<u32>>,
    }

    impl dnd::sink::DragSink for LongSink {
        fn begin(&mut self, _paths: Vec<PathBuf>) -> Result<(), String> {
            Ok(())
        }

        fn cancel(&mut self) {
            *lock(&self.cancelled) += 1;
        }

        fn press_after_begin(&self) -> bool {
            true
        }

        fn keep(&mut self, lease: Lease) {
            lock(&self.kept).push(lease);
        }
    }

    #[test]
    fn the_sink_s_drag_called_off_or_cut_lets_its_copy_go() {
        use crate::drag::DragHost;
        use crate::inject::Cmd;
        use dnd::sink::Drag;

        let mut r = rig();
        lock(&r.made).catches_up = true;
        r.settled(exits(0b0001));
        let sink = LongSink::default();
        let (tx, _injected) = std::sync::mpsc::channel::<Cmd>();
        let count: Arc<crate::drag::DragCount> = Arc::default();
        let host = DragHost {
            cmds: tx.into(),
            own: r.out.own_drags(),
            count: count.clone(),
            direct: None,
            order: Arc::default(),
            moved: Default::default(),
        };
        let mut core = Drag::new(
            Arc::new(Mutex::new(Box::new(sink.clone()))),
            host,
            Box::new(|_| {}),
        );
        let ends: [(&str, Cmd); 3] = [
            (
                "Escape",
                Cmd::Key {
                    code: 1,
                    down: true,
                },
            ),
            ("leave", Cmd::Leave),
            ("disconnected", Cmd::Disconnected),
        ];
        for (i, (why, end)) in ends.into_iter().enumerate() {
            let id = 0x61 + i as u64;
            let dir = r.drag_files(id, &["a"]);
            core.files(id, &["a".to_string()], Some(&dir));
            assert_eq!(r.owned(), [id], "{why}");
            assert_eq!(count.over(), i as u32, "{why}: going on");
            core.cmd(end, Instant::now());
            assert_eq!(count.over(), i as u32 + 1, "{why}: over for the core");
            assert_eq!(*lock(&sink.cancelled), i as u32 + 1, "{why}");
            r.catch_up(0);
            assert_eq!(r.owned(), [id], "{why}: its drag still runs");
            lock(&sink.kept).clear();
            r.catch_up(0);
            assert!(r.owned().is_empty(), "{why}");
        }
        // The connection ends with a drag going on; its thread ends later.
        let dir = r.drag_files(0x71, &["a"]);
        core.files(0x71, &["a".to_string()], Some(&dir));
        core.close();
        lock(&sink.kept).clear();
        r.catch_up(0);
        assert!(r.owned().is_empty(), "closed");
        // A drag refused at once lets go at once.
        core.files(0x72, &["../x".to_string()], Some(&dir));
        r.catch_up(0);
        assert!(r.owned().is_empty(), "refused");
        assert_eq!(count.over(), 5);
        assert!(r.to_server().is_empty());
    }

    #[test]
    fn it_is_busy_while_a_button_is_held_and_until_the_server_tells_of_the_drop() {
        let mut r = rig();
        r.settled(exits(0b0001));
        r.msg(Msg::Enter { x: 9, y: 9 });
        let busy = r.out.busy();
        assert!(!busy.now(|_| true, |_| false));
        r.msg(Msg::Button {
            button: 1,
            down: true,
        });
        assert!(busy.now(|_| true, |_| false));
        r.report(0, &["/a"]);
        r.msg(Msg::DragSend { transfer_id: 7 });
        r.msg(Msg::Leave);
        assert!(
            busy.now(|id| id == 7, |_| false),
            "its files are on their way"
        );
        let landed = |transfer_id| Msg::DragLanded {
            transfer_id,
            taken: true,
        };
        r.msg(landed(6));
        assert!(busy.now(|_| true, |_| false), "of another drag");
        r.msg(landed(7));
        assert!(!busy.now(|_| true, |_| false));
    }

    #[test]
    fn it_is_busy_no_more_once_the_button_is_let_go_of_or_told_to_be_up() {
        let press = Msg::Button {
            button: 1,
            down: true,
        };
        let holds = |down| Msg::Helper(HelperNote::HoldsButton { button: 1, down });
        let ways = [
            ("turn", vec![press.clone(), Msg::Turn { mine: false }]),
            ("kept", vec![press.clone(), Msg::Helper(HelperNote::Kept)]),
            ("left", vec![press.clone(), Msg::Leave]),
            ("told to be up", vec![holds(true), holds(false)]),
        ];
        for (way, msgs) in ways {
            let mut r = rig();
            r.settled(exits(0b0001));
            r.msg(Msg::Enter { x: 9, y: 9 });
            let busy = r.out.busy();
            let (last, held) = msgs.split_last().unwrap();
            for m in held {
                r.msg(m.clone());
            }
            assert!(busy.now(|_| false, |_| false), "{way}: held");
            r.msg(last.clone());
            assert!(!busy.now(|_| false, |_| false), "{way}");
        }
        // Another button is held still.
        let mut r = rig();
        r.msg(Msg::Enter { x: 9, y: 9 });
        let busy = r.out.busy();
        r.msg(holds(true));
        r.msg(Msg::Helper(HelperNote::HoldsButton {
            button: 2,
            down: true,
        }));
        r.msg(holds(false));
        assert!(busy.now(|_| false, |_| false));
    }

    #[test]
    fn a_drag_that_crossed_is_busy_while_it_may_be_held_there_though_the_server_tells_nothing() {
        let mut r = rig();
        r.settled(exits(0b0001));
        r.msg(Msg::Enter { x: 9, y: 9 });
        let busy = r.out.busy();
        r.msg(Msg::Button {
            button: 1,
            down: true,
        });
        r.report(0, &["/a"]);
        r.msg(Msg::DragSend { transfer_id: 7 });
        r.msg(Msg::Leave);
        let t = Instant::now();
        let ms = Duration::from_millis;
        assert!(busy.now_at(|id| id == 7, |_| false, t), "it goes out");
        assert!(busy.now_at(|_| false, |_| false, t + ms(10)), "just sent");
        // Its button is held on the server, which calls it off with the end
        // of the connection.
        assert!(busy.now_at(|_| false, |_| false, t + SENT_GRACE * 2));
        assert!(busy.now_at(|_| false, |_| false, t + HELD_GRACE));
        assert!(!busy.now_at(|_| false, |_| false, t + ms(10) + HELD_GRACE));
        // Going out again, as one that waited its turn, it counts anew.
        let t = t + ms(20) + HELD_GRACE;
        assert!(busy.now_at(|_| true, |_| false, t));
        assert!(busy.now_at(|_| false, |_| false, t + SENT_GRACE * 2));
        // The cursor is back: that is soon over, and not before the button
        // that may come with it.
        r.msg(Msg::Enter { x: 9, y: 9 });
        let t = t + SENT_GRACE * 3;
        assert!(busy.now_at(|_| false, |_| false, t));
        assert!(busy.now_at(|_| false, |_| false, t + SENT_GRACE - ms(1)));
        assert!(!busy.now_at(|_| false, |_| false, t + SENT_GRACE));
    }

    #[test]
    fn a_drag_from_the_server_is_busy_until_it_is_dropped_and_its_copy_is_in() {
        let mut r = rig();
        r.settled(exits(0b0001));
        let own = r.out.own_drags();
        let busy = r.out.busy();
        let button = |down| Msg::Button { button: 1, down };
        let now = |coming: bool| busy.now(|_| false, |id| coming && id == 0x51);
        r.drag_files(0x51, &["a"]);
        let (core, sink) = (own.lease(0x51), own.lease(0x51));
        assert!(now(false), "its button comes");
        r.msg(Msg::Enter { x: 9, y: 9 });
        r.msg(button(true));
        assert!(now(false), "dragged");
        r.msg(button(false));
        drop(core);
        assert!(now(true), "dropped, its files come yet");
        // The program it was dropped on never says it is done: the sink's
        // drag goes on, and its lease with it.
        assert!(!now(false));
        assert_eq!(r.owned(), [0x51], "its own still");
        drop(sink);
        assert!(!now(true));
    }
}
