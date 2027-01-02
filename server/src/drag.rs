//! Dragging files from the server onto a client screen.
//!
//! A [`DragSource`] (one per OS) puts a drop target along the server borders
//! that lead to clients and reports the files of a drag that reaches one.
//! While it does, [`DragState`] has their paths and the engine lets the
//! cursor cross with the mouse button held (a held button blocks crossing
//! otherwise, so moving a window or selecting text stays on the server). On
//! crossing, the engine starts sending the files over the file channel and
//! tells the client with `Msg::DragFiles`; the client starts a drag of its
//! own and holds the drop until the files are in. The local drag lives on
//! (the local system never sees the release) until the source ends it at
//! [`DragSource::end_drag`].
//!
//! The other way round, a client reports a file drag over a side of its
//! screen; [`RemoteDrag`] has it, and the engine lets the cursor leave that
//! client through that side with the button held.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use dnd::source::{Approach, CursorState, DragSource, Edge, OnFiles, Stir, names_of};
use proto::{DragExit, Msg};

use crate::Side;
use crate::layout::{self, Piece, Plan, Present};

/// Starts sending `paths` to the client; returns the transfer id, `None`
/// when they cannot be sent (no file channel).
pub(crate) type Starter = Box<dyn Fn(Vec<PathBuf>) -> Option<u64> + Send + Sync>;

/// File drag off.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) struct NoSource;

impl DragSource for NoSource {
    fn start(&mut self, _edges: Vec<Edge>, _on_files: OnFiles) -> Result<(), String> {
        Err("dragging files to a client is not supported on this system yet".into())
    }

    fn end_drag(&mut self) {}

    fn stop(&mut self) {}
}

/// The drag source of this system.
pub(crate) fn open_source() -> Box<dyn DragSource> {
    #[cfg(windows)]
    {
        Box::new(dnd::WinSource::new(crate::log_line).pressing(crate::win::press_again))
    }
    #[cfg(target_os = "linux")]
    {
        if crate::x11::x11_session() {
            Box::new(dnd::source_x11::X11Source::new(crate::log_line))
        } else if crate::wlr::running() {
            // Its capture edges are layer-shell strips of their own, which
            // a drop target strip on top would cover.
            Box::new(NoSource)
        } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            Box::new(dnd::source_wayland::WaylandSource::new(
                crate::log_line,
                crate::engine::LATE_DRAG,
                || Box::new(crate::drag_escape::DragEscape::start()),
            ))
        } else {
            Box::new(NoSource)
        }
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(dnd::source_mac::MacDragSource::new(crate::log_line))
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Box::new(NoSource)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Inner {
    /// The files of the drag over an edge now.
    paths: Option<Vec<PathBuf>>,
    /// The transfer of the drag that crossed last, until it ends.
    crossed: Option<u64>,
    /// The drag that crossed last while the local system's drag of it
    /// lives on (until [`DragState::end_local`]).
    local: Option<u64>,
    /// The files of that one.
    files: Vec<PathBuf>,
}

/// Told the transfer id of a crossed drag that is over on the client side, or
/// `None` for one that never went over ([`DragState::end_unsent`]).
pub(crate) type Ender = Box<dyn Fn(Option<u64>) + Send + Sync>;

/// Told the files of a crossed drag that goes on on the server
/// ([`DragState::goes_on`]).
pub(crate) type Returner = Box<dyn Fn(u64, Vec<PathBuf>) + Send + Sync>;

/// Called as the source reports a file drag over an edge, on the source's
/// thread; see [`DragState::wake_with`]. Must not wait.
pub(crate) type Waker = Arc<dyn Fn() + Send + Sync>;

/// What the source reported, shared by the source, the engine and the hub.
#[derive(Default)]
pub(crate) struct DragState {
    /// `inner.paths` is `Some`: lets the engine look without the lock.
    over: AtomicBool,
    /// [`DragState::tell`] since [`DragState::take_told`].
    told: AtomicBool,
    waker: Mutex<Option<Waker>>,
    /// The cursor is on a client.
    away: AtomicBool,
    /// How many times the cursor went over to a client.
    crossings: AtomicU64,
    /// The source found the drag that crossed last called off here.
    called_off: AtomicBool,
    /// A drag that came over from a client is being dropped on the server.
    sinking: AtomicBool,
    inner: Mutex<Inner>,
    starter: Mutex<Option<Starter>>,
    ender: Mutex<Option<Ender>>,
    returner: Mutex<Option<Returner>>,
    /// The source's, to hear of a press.
    stir: Mutex<Option<Stir>>,
    approach: Mutex<Approach>,
}

impl DragState {
    pub fn new() -> Arc<DragState> {
        Arc::new(DragState::default())
    }

    /// What a source reports: the files of a drag over an edge, or none.
    /// Ignored while [`DragState::set_sinking`] is on.
    pub fn set_files(&self, paths: Vec<PathBuf>) {
        let mut inner = lock(&self.inner);
        let over = !paths.is_empty() && !self.sinking.load(Ordering::Acquire);
        inner.paths = over.then_some(paths);
        let was = self.over.swap(over, Ordering::AcqRel);
        drop(inner);
        if over && !was {
            self.tell();
        }
    }

    /// Has the capture look at a file drag reported just now: one of the
    /// source's, or a client's ([`RemoteDrag::set_over`]).
    pub fn tell(&self) {
        self.told.store(true, Ordering::Release);
        let waker = lock(&self.waker).clone();
        if let Some(wake) = waker {
            wake();
        }
    }

    /// Calls `waker` from now on as a file drag comes over an edge, for the
    /// capture to look at it with the mouse at rest: the source may know of
    /// the files only after the last move of the drag.
    pub fn wake_with(&self, waker: Waker) {
        *lock(&self.waker) = Some(waker);
    }

    /// `waker` is not called any more, unless another one took its place.
    pub fn wake_no_more(&self, waker: &Waker) {
        lock(&self.waker).take_if(|w| Arc::ptr_eq(w, waker));
    }

    /// Whether a file drag was reported since the last call.
    pub fn take_told(&self) -> bool {
        self.told.load(Ordering::Relaxed) && self.told.swap(false, Ordering::AcqRel)
    }

    /// A drag that came over from a client starts being dropped on the
    /// server (`true`), or that is over. Meanwhile the drag a source sees is
    /// that one, which must not go back out to a client: its reports are
    /// ignored.
    pub fn set_sinking(&self, on: bool) {
        let mut inner = lock(&self.inner);
        self.sinking.store(on, Ordering::Release);
        if on {
            inner.paths = None;
            self.over.store(false, Ordering::Release);
        }
    }

    /// A drag that came over from a client is being dropped here (see
    /// [`DragState::set_sinking`]).
    pub fn sinking(&self) -> bool {
        self.sinking.load(Ordering::Acquire)
    }

    /// The callback for [`DragSource::start`].
    pub fn on_files(self: &Arc<Self>) -> OnFiles {
        let me = self.clone();
        OnFiles::new(Box::new(move |paths| me.set_files(paths)), self.clone())
    }

    /// The engine moved the cursor onto a client (`true`) or back.
    pub fn set_away(&self, away: bool) {
        if !self.away.swap(away, Ordering::AcqRel) && away {
            self.crossings.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Whether a file drag is over an edge; no lock.
    pub fn file_drag(&self) -> bool {
        self.over.load(Ordering::Acquire)
    }

    /// Sends the files of crossing drags through `starter` from now on.
    pub fn set_starter(&self, starter: Option<Starter>) {
        *lock(&self.starter) = starter;
    }

    /// Tells `ender` from now on when a crossed drag is over.
    pub fn set_ender(&self, ender: Option<Ender>) {
        *lock(&self.ender) = ender;
    }

    /// Tells `returner` from now on when a crossed drag goes on here.
    pub fn set_returner(&self, returner: Returner) {
        *lock(&self.returner) = Some(returner);
    }

    /// The crossed drag whose local drag is not over yet.
    pub fn local(&self) -> Option<u64> {
        lock(&self.inner).local
    }

    /// The crossed drag is over on the client side (dropped there, called
    /// off, or the cursor came back): tells the ender once.
    pub fn end_local(&self) {
        let Some(id) = lock(&self.inner).local.take() else {
            return;
        };
        if let Some(e) = lock(&self.ender).as_ref() {
            e(Some(id));
        }
    }

    /// The cursor came back with the button of the crossed drag held: it goes
    /// on here, in place of [`DragState::end_local`], and can cross again.
    /// False when there is none, or nobody to tell.
    pub fn goes_on(&self) -> bool {
        let returner = lock(&self.returner);
        let mut inner = lock(&self.inner);
        let (Some(tell), Some(id)) = (returner.as_ref(), inner.local) else {
            return false;
        };
        inner.local = None;
        let files = std::mem::take(&mut inner.files);
        drop(inner);
        tell(id, files);
        true
    }

    /// The button of a drag that did not go over, and will not, may have gone
    /// up on a client: tells the ender.
    pub fn end_unsent(&self) {
        if let Some(e) = lock(&self.ender).as_ref() {
            e(None);
        }
    }

    /// The cursor crosses to a client with the drag over the edge: starts
    /// sending its files and returns the message that tells the client, or
    /// `None` when there is no file drag or the files cannot be sent (then
    /// the cursor does not cross).
    pub fn cross(&self) -> Option<Msg> {
        let paths = lock(&self.inner).paths.clone()?;
        let names = names_of(&paths);
        if names.is_empty() {
            return None;
        }
        let id = {
            let starter = lock(&self.starter);
            (starter.as_ref()?)(paths.clone())?
        };
        let mut inner = lock(&self.inner);
        // The drag is the client's now; a new one has to reach an edge again.
        inner.paths = None;
        inner.crossed = Some(id);
        inner.local = Some(id);
        inner.files = paths;
        self.over.store(false, Ordering::Release);
        self.called_off.store(false, Ordering::Release);
        Some(Msg::DragFiles {
            transfer_id: id,
            names,
        })
    }

    /// Whether the source found the drag that crossed last called off here,
    /// since the last call.
    pub fn take_called_off(&self) -> bool {
        self.called_off.swap(false, Ordering::AcqRel)
    }

    /// The transfer of the drag that crossed last, while it goes on.
    #[cfg(test)]
    pub fn crossed(&self) -> Option<u64> {
        lock(&self.inner).crossed
    }

    /// The crossed drag `id` goes on with the cursor from the client it
    /// went to on to another one, its local drag living on: its files are
    /// sent anew, to that one, and it ends as if it crossed again. Returns
    /// whether they were still being sent to the one it left.
    pub fn hand_on(&self, id: u64) -> bool {
        let mut inner = lock(&self.inner);
        let sending = inner.crossed == Some(id);
        inner.crossed = Some(id);
        sending
    }

    /// Transfer `id` ended (sent, failed or called off): true when it was
    /// the crossed drag's, which is then over.
    pub fn end(&self, id: u64) -> bool {
        let mut inner = lock(&self.inner);
        if inner.crossed == Some(id) {
            inner.crossed = None;
            return true;
        }
        false
    }

    /// A button goes down on the server: a drag may begin with it.
    pub fn button_down(&self) {
        lock(&self.approach).pressed(Instant::now());
        self.stir();
    }

    /// The cursor moves on the server with a button held, to `near` an edge
    /// on each side or not ([`dnd::source::near_edges`]): a drag there is
    /// seen once the source looks.
    pub fn moved(&self, near: [bool; 4]) {
        if lock(&self.approach).moved(near, Instant::now()) {
            self.stir();
        }
    }

    fn stir(&self) {
        if let Some(stir) = lock(&self.stir).as_ref() {
            stir();
        }
    }

    /// The local buttons all went up: a drag still over an edge is over.
    pub fn buttons_up(&self) {
        if self.file_drag() {
            self.set_files(Vec::new());
        }
    }
}

impl CursorState for DragState {
    fn away(&self) -> bool {
        self.away.load(Ordering::Acquire)
    }

    fn crossings(&self) -> u64 {
        self.crossings.load(Ordering::Acquire)
    }

    fn called_off(&self) {
        self.called_off.store(true, Ordering::Release);
        self.tell();
    }

    fn on_stir(&self, stir: Stir) -> bool {
        *lock(&self.stir) = Some(stir);
        true
    }
}

/// The side a side number of `Msg::DragOver` and `Msg::DragExits` stands
/// for (0 left, 1 right, 2 top, 3 bottom); `None` for any other number.
pub(crate) fn side_of(n: u8) -> Option<Side> {
    match n {
        0 => Some(Side::Left),
        1 => Some(Side::Right),
        2 => Some(Side::Top),
        3 => Some(Side::Bottom),
        _ => None,
    }
}

/// The side number of `side` in `Msg::DragOver` and `Msg::DragExits`.
pub(crate) fn side_number(side: Side) -> u8 {
    match side {
        Side::Left => 0,
        Side::Right => 1,
        Side::Top => 2,
        Side::Bottom => 3,
    }
}

/// The sides of the screen of the client in `slot` that a drag of files
/// may leave by, as bits (bit [`side_number`] set): the side back to the
/// screen it is placed next to and each side with a connected client next
/// to it. The way back leads to the server when it is placed next to the
/// server or to a client that is not connected; it counts only when
/// `to_server`: the server can take the drop.
pub(crate) fn drag_sides(
    plan: &Plan,
    live: &[Option<Present>],
    slot: usize,
    to_server: bool,
) -> u8 {
    let Some(p) = plan.placements().get(slot) else {
        return 0;
    };
    let back_to_client = plan
        .parent(slot)
        .is_some_and(|i| live.get(i).copied().flatten().is_some());
    let mut sides = child_sides(plan, live, slot);
    if back_to_client || to_server {
        sides |= 1 << side_number(p.side.opposite());
    }
    sides
}

/// The sides of the screen of the client in `slot` with a connected client
/// next to them, as bits (bit [`side_number`] set).
fn child_sides(plan: &Plan, live: &[Option<Present>], slot: usize) -> u8 {
    let mut sides = 0;
    for (i, c) in plan.placements().iter().enumerate() {
        if plan.parent(i) == Some(slot) && live.get(i).copied().flatten().is_some() {
            sides |= 1 << side_number(c.side);
        }
    }
    sides
}

/// The borders of the screen of the client in `slot` that a drag of files
/// may leave by, as `Msg::DragExits` has them: [`outer_exits`] of its
/// monitors on the [`drag_sides`]. A client cut in two (see
/// [`layout::cut`]) leads to the server only at the cut: there, the
/// [`layout::split_exits`] when `to_server`, and elsewhere the outer
/// borders of each piece on the sides with a client next to them, which
/// the cursor goes on to from that piece.
pub(crate) fn drag_exits(
    plan: &Plan,
    live: &[Option<Present>],
    slot: usize,
    to_server: bool,
) -> Vec<DragExit> {
    let Some(here) = live.get(slot).copied().flatten() else {
        return outer_exits(drag_sides(plan, live, slot, to_server), &[]);
    };
    let monitors = here.monitors.list();
    let cut = plan
        .placements()
        .get(slot)
        .and_then(|p| Some((p.side, p.split?)))
        .and_then(|(side, n)| Some((side, n, layout::cut(side, n, monitors)?)));
    let Some((side, n, pieces)) = cut else {
        return outer_exits(drag_sides(plan, live, slot, to_server), monitors);
    };
    let mut out: Vec<DragExit> = outer_exits(child_sides(plan, live, slot), monitors)
        .into_iter()
        .filter(|e| {
            let m = &monitors[usize::from(e.monitor)];
            side_of(e.side) != Some(door_of(&pieces, m))
        })
        .collect();
    if to_server {
        out.extend(
            layout::split_exits(side, n, monitors)
                .into_iter()
                .map(|(i, s)| DragExit {
                    monitor: i as u16,
                    side: side_number(s),
                }),
        );
    }
    out.sort_unstable_by_key(|e| (e.side, e.monitor));
    out
}

/// The side to the server of the piece of `pieces` that monitor `m` is in.
fn door_of(pieces: &[Piece; 2], m: &proto::Monitor) -> Side {
    let a = pieces[0].area;
    let (left, top) = (i64::from(m.x), i64::from(m.y));
    let (right, bottom) = (left + i64::from(m.w), top + i64::from(m.h));
    let inside = left >= i64::from(a.left)
        && top >= i64::from(a.top)
        && right <= i64::from(a.right)
        && bottom <= i64::from(a.bottom);
    if inside {
        pieces[0].door
    } else {
        pieces[1].door
    }
}

/// Whether `n` lies against `m` on `side` of `m`, sharing part of that
/// border.
fn against(side: Side, m: &proto::Monitor, n: &proto::Monitor) -> bool {
    let (ml, mt) = (i64::from(m.x), i64::from(m.y));
    let (mr, mb) = (ml + i64::from(m.w), mt + i64::from(m.h));
    let (nl, nt) = (i64::from(n.x), i64::from(n.y));
    let (nr, nb) = (nl + i64::from(n.w), nt + i64::from(n.h));
    let rows = nt < mb && mt < nb;
    let columns = nl < mr && ml < nr;
    match side {
        Side::Left => nr == ml && rows,
        Side::Right => nl == mr && rows,
        Side::Top => nb == mt && columns,
        Side::Bottom => nt == mb && columns,
    }
}

/// The borders on `sides` (bits [`side_number`]) of a client desktop of
/// `monitors` (numbered as its `Hello` lists them): on each side, every
/// monitor with no other monitor against it there, where the cursor stops
/// when pushed past that side; the side of the whole desktop when the
/// monitors are not known. Sides in order, then monitors.
pub(crate) fn outer_exits(sides: u8, monitors: &[proto::Monitor]) -> Vec<DragExit> {
    let mut out = Vec::new();
    for n in 0..4 {
        let Some(side) = side_of(n) else {
            continue;
        };
        if sides & (1 << n) == 0 {
            continue;
        }
        if monitors.is_empty() {
            out.push(DragExit {
                monitor: DragExit::DESKTOP,
                side: n,
            });
            continue;
        }
        for (i, m) in monitors.iter().enumerate().take(proto::MAX_MONITORS) {
            if m.w == 0 || m.h == 0 {
                continue;
            }
            if !monitors.iter().any(|o| against(side, m, o)) {
                out.push(DragExit {
                    monitor: i as u16,
                    side: n,
                });
            }
        }
    }
    out
}

#[derive(Default)]
struct RemoteInner {
    /// The session whose screen the cursor is on.
    on: Option<u64>,
    /// The side and names of the drag that session reported last.
    over: Option<(Side, Vec<String>)>,
    /// The session and side a button went up at that may have held a drag
    /// not reported yet, and the names once it is (see [`RemoteDrag::throw`]).
    thrown: Option<(u64, Side, Option<Vec<String>>)>,
}

/// A file drag a client reports over a side of its screen
/// (`Msg::DragOver`), written by the hub and read by the engine. The
/// engine lets the cursor leave that client with a button held only
/// through a side such a drag is over.
#[derive(Default)]
pub(crate) struct RemoteDrag {
    /// `inner.over` is `Some`: lets the engine look without the lock.
    over: AtomicBool,
    inner: Mutex<RemoteInner>,
    /// The copy of the last drag from a client the engine carried on from
    /// the server to a client (see [`RemoteDrag::carry_on`]).
    carried_on: Mutex<Option<u64>>,
    /// The copy of the last drag relayed to a client that went on from it
    /// with the cursor, and where (see [`RemoteDrag::hand_on`]), until the
    /// hub takes it.
    handed_on: Mutex<Option<(u64, Option<u64>)>>,
}

impl RemoteDrag {
    pub fn new() -> Arc<RemoteDrag> {
        Arc::new(RemoteDrag::default())
    }

    /// The engine moved the cursor onto the screen of session `on`, or
    /// back to the server (`None`): a drag reported by another session is
    /// forgotten.
    pub fn set_on(&self, on: Option<u64>) {
        let mut inner = lock(&self.inner);
        if inner.on == on {
            return;
        }
        inner.on = on;
        inner.over = None;
        self.over.store(false, Ordering::Release);
    }

    /// What client `session` reports: a file drag of `names` over `side`
    /// (a side number), or none when `names` is empty. Ignored, returning
    /// false, unless the cursor is on that client and `side` is a side.
    pub fn set_over(&self, session: u64, side: u8, names: Vec<String>) -> bool {
        let Some(side) = side_of(side) else {
            return false;
        };
        let mut inner = lock(&self.inner);
        // Kept as its strip reports it gone: with the button up, it was let
        // go there.
        let thrown = match &mut inner.thrown {
            Some((of, at, told)) if (*of, *at) == (session, side) && !names.is_empty() => {
                *told = Some(names.clone());
                true
            }
            _ => false,
        };
        if inner.on != Some(session) {
            return thrown;
        }
        let over = !names.is_empty();
        inner.over = over.then_some((side, names));
        self.over.store(over, Ordering::Release);
        true
    }

    /// The button went up with the cursor stopped at `side` of the screen of
    /// `session`, before the drag it may have held crossed: what is reported
    /// there is kept, also once the cursor left it, for
    /// [`RemoteDrag::take_thrown`].
    pub fn throw(&self, session: u64, side: Side) {
        let mut inner = lock(&self.inner);
        let told = (inner.over.as_ref())
            .filter(|(at, _)| inner.on == Some(session) && *at == side)
            .map(|(_, names)| names.clone());
        inner.thrown = Some((session, side, told));
    }

    /// The names of the drag reported since [`RemoteDrag::throw`]; then, and
    /// with `done`, no more is waited for.
    pub fn take_thrown(&self, done: bool) -> Option<Vec<String>> {
        let mut inner = lock(&self.inner);
        let told = inner.thrown.as_mut().and_then(|t| t.2.take());
        if done || told.is_some() {
            inner.thrown = None;
        }
        told
    }

    /// Whether a file drag is reported over a side; no lock.
    pub fn file_drag(&self) -> bool {
        self.over.load(Ordering::Acquire)
    }

    /// A button goes down on the client, with none held: what was reported
    /// before is the drag of an earlier press, which a busy client may see
    /// over the side, and off it again, only long after its button went up.
    pub fn pressed(&self) {
        if self.file_drag() {
            lock(&self.inner).over = None;
            self.over.store(false, Ordering::Release);
        }
    }

    /// Client `session` went away: a drag it reported is forgotten.
    pub fn forget(&self, session: u64) {
        let mut inner = lock(&self.inner);
        if inner.on == Some(session) {
            inner.over = None;
            self.over.store(false, Ordering::Release);
        }
    }

    /// The cursor crosses `side` of the screen of `session` with a button
    /// held: the names of the drag reported over that side, which goes over
    /// with the cursor (a new one has to be reported again), or `None` when
    /// there is none there (then the cursor does not cross).
    pub fn cross(&self, session: u64, side: Side) -> Option<Vec<String>> {
        if !self.file_drag() {
            return None;
        }
        let mut inner = lock(&self.inner);
        if inner.on != Some(session) || inner.over.as_ref().map(|o| o.0) != Some(side) {
            return None;
        }
        self.over.store(false, Ordering::Release);
        inner.over.take().map(|o| o.1)
    }

    /// The drag of copy `id`, which came over from a client to the server,
    /// went on to a client with the cursor, its button still held: the
    /// server sink lets go of it without calling it off, and its copy goes
    /// on to that client. Told before the sink hears that the cursor left.
    pub fn carry_on(&self, id: u64) {
        *lock(&self.carried_on) = Some(id);
    }

    /// Whether the drag of copy `id` went on from the server to a client
    /// (see [`RemoteDrag::carry_on`]).
    pub fn carried_on(&self, id: u64) -> bool {
        *lock(&self.carried_on) == Some(id)
    }

    /// The drag of copy `id`, relayed to the client the cursor is on, goes
    /// on with the cursor, its button still held, to the client of session
    /// `to` or to the server (`None`). Told before that client is sent the
    /// `DragCancel` that lets go of its drag of it: the hub takes this for
    /// it ([`RemoteDrag::take_handed_on`]) and sends the copy on instead of
    /// calling it off at its source.
    pub fn hand_on(&self, id: u64, to: Option<u64>) {
        *lock(&self.handed_on) = Some((id, to));
    }

    /// Where the drag of copy `id` went on to, if it did (see
    /// [`RemoteDrag::hand_on`]); once.
    pub fn take_handed_on(&self, id: u64) -> Option<Option<u64>> {
        let mut handed = lock(&self.handed_on);
        match *handed {
            Some((h, to)) if h == id => {
                *handed = None;
                Some(to)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|n| PathBuf::from("/src").join(n))
            .collect()
    }

    #[test]
    fn crossing_starts_the_files_once_and_clears_the_drag() {
        let d = DragState::new();
        assert_eq!(d.cross(), None, "no drag");
        d.on_files()(paths(&["x", "y"]));
        assert!(d.file_drag());
        assert_eq!(d.cross(), None, "no file channel");
        assert!(d.file_drag(), "still over the edge");

        let sent = Arc::new(Mutex::new(Vec::new()));
        let next = Arc::new(AtomicU64::new(41));
        {
            let (sent, next) = (sent.clone(), next.clone());
            d.set_starter(Some(Box::new(move |p| {
                lock(&sent).push(p);
                Some(next.fetch_add(1, Ordering::Relaxed))
            })));
        }
        assert_eq!(
            d.cross(),
            Some(Msg::DragFiles {
                transfer_id: 41,
                names: vec!["x".into(), "y".into()]
            })
        );
        assert_eq!(*lock(&sent), [paths(&["x", "y"])]);
        assert!(!d.file_drag());
        assert_eq!(d.cross(), None, "the drag went over once");
        assert_eq!(d.crossed(), Some(41));
        assert!(!d.end(7));
        assert!(d.end(41));
        assert_eq!(d.crossed(), None);
    }

    #[test]
    fn the_end_of_a_crossed_drag_is_told_once() {
        let d = DragState::new();
        let ended = Arc::new(Mutex::new(Vec::new()));
        {
            let ended = ended.clone();
            d.set_ender(Some(Box::new(move |id| lock(&ended).extend(id))));
        }
        d.set_starter(Some(Box::new(|_| Some(5))));
        d.end_local();
        assert!(lock(&ended).is_empty(), "nothing crossed");
        d.set_files(paths(&["x"]));
        assert!(d.cross().is_some());
        d.end_local();
        d.end_local();
        assert_eq!(*lock(&ended), [5]);
    }

    #[test]
    fn a_crossed_drag_goes_on_or_is_over_never_both() {
        let d = DragState::new();
        let (ended, back) = (Arc::new(Mutex::new(Vec::new())), Arc::default());
        {
            let ended = ended.clone();
            d.set_ender(Some(Box::new(move |id| lock(&ended).extend(id))));
        }
        d.set_starter(Some(Box::new(|_| Some(5))));
        d.set_files(paths(&["x"]));
        assert!(d.cross().is_some());
        assert!(!d.goes_on(), "nobody to tell");
        {
            let back: Arc<Mutex<Vec<_>>> = Arc::clone(&back);
            d.set_returner(Box::new(move |id, files| lock(&back).push((id, files))));
        }
        assert!(d.goes_on());
        assert!(!d.goes_on());
        d.end_local();
        assert!(lock(&ended).is_empty());
        assert_eq!(*lock(&back), [(5, paths(&["x"]))]);
    }

    #[test]
    fn the_source_hears_where_the_cursor_is() {
        let d = DragState::new();
        let f = d.on_files();
        assert!(!f.away());
        assert_eq!(f.crossings(), 0);
        d.set_away(true);
        d.set_away(true);
        assert!(f.away());
        assert_eq!(f.crossings(), 1, "one crossing");
        d.set_away(false);
        assert!(!f.away());
        d.set_away(true);
        d.set_away(false);
        assert_eq!(f.crossings(), 2, "seen after the cursor came back");
        f(vec![PathBuf::from("/x")]);
        assert!(d.file_drag(), "still reports the files");
    }

    #[test]
    fn a_drag_that_leaves_the_edge_or_ends_is_forgotten() {
        let d = DragState::new();
        d.set_files(paths(&["x"]));
        d.set_files(Vec::new());
        assert!(!d.file_drag());
        d.set_files(paths(&["x"]));
        d.buttons_up();
        assert!(!d.file_drag());
    }

    #[test]
    fn side_numbers_go_both_ways() {
        for side in [Side::Left, Side::Right, Side::Top, Side::Bottom] {
            assert_eq!(side_of(side_number(side)), Some(side));
        }
        assert_eq!(side_of(0), Some(Side::Left));
        assert_eq!(side_of(1), Some(Side::Right));
        assert_eq!(side_of(2), Some(Side::Top));
        assert_eq!(side_of(3), Some(Side::Bottom));
        assert_eq!(side_of(4), None);
    }

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_remote_drag_counts_only_from_the_client_the_cursor_is_on() {
        let r = RemoteDrag::new();
        assert!(
            !r.set_over(7, 1, names(&["a"])),
            "the cursor is on the server"
        );
        r.set_on(Some(7));
        assert!(!r.set_over(8, 1, names(&["a"])), "another client");
        assert!(!r.file_drag());
        assert!(!r.set_over(7, 4, names(&["a"])), "not a side");
        assert!(!r.file_drag());
        assert!(r.set_over(7, 1, names(&["a", "b"])));
        assert!(r.file_drag());
        assert_eq!(r.cross(8, Side::Right), None, "not that client");
        assert_eq!(r.cross(7, Side::Left), None, "not that side");
        assert_eq!(r.cross(7, Side::Right), Some(names(&["a", "b"])));
        assert!(!r.file_drag());
        assert_eq!(r.cross(7, Side::Right), None, "the drag went over once");
    }

    #[test]
    fn a_remote_drag_that_leaves_or_whose_client_the_cursor_leaves_is_forgotten() {
        let r = RemoteDrag::new();
        r.set_on(Some(7));
        assert!(r.set_over(7, 2, names(&["a"])));
        assert!(r.set_over(7, 2, Vec::new()));
        assert!(!r.file_drag());
        assert_eq!(r.cross(7, Side::Top), None);

        assert!(r.set_over(7, 2, names(&["a"])));
        r.set_on(Some(7));
        assert!(r.file_drag(), "still on that client");
        r.set_on(Some(8));
        assert!(!r.file_drag());
        r.set_on(Some(7));
        assert_eq!(r.cross(7, Side::Top), None);

        assert!(r.set_over(7, 2, names(&["a"])));
        r.set_on(None);
        assert!(!r.file_drag());
        assert!(!r.set_over(7, 2, names(&["a"])));
    }

    #[test]
    fn a_remote_drag_of_a_client_that_went_away_is_forgotten() {
        let r = RemoteDrag::new();
        r.set_on(Some(7));
        assert!(r.set_over(7, 1, names(&["a"])));
        r.forget(8);
        assert!(r.file_drag(), "another client went away");
        r.forget(7);
        assert!(!r.file_drag());
        assert_eq!(r.cross(7, Side::Right), None);
    }

    #[test]
    fn the_source_is_not_heard_while_a_drag_from_a_client_is_dropped() {
        let d = DragState::new();
        d.set_starter(Some(Box::new(|_| Some(5))));
        d.set_files(paths(&["x"]));
        d.set_sinking(true);
        assert!(!d.file_drag(), "the drag over the edge is dropped");
        d.set_files(paths(&["x"]));
        assert!(!d.file_drag());
        assert_eq!(d.cross(), None);
        d.set_sinking(false);
        d.set_files(paths(&["x"]));
        assert!(d.file_drag());
        assert!(d.cross().is_some());
    }

    #[test]
    fn drag_sides_are_the_sides_that_lead_to_another_screen() {
        use crate::edge::{Align, Size};
        use crate::layout::{Monitors, Placement};
        let at = |name: &str, of: Option<&str>, side: Side| Placement {
            name: Some(name.into()),
            of: of.map(String::from),
            side,
            align: Align::Proportional,
            offset: 0,
            server_monitor: None,
            split: None,
        };
        // c above a | server | a | b, d below b.
        let plan = Plan::new(vec![
            at("a", None, Side::Right),
            at("b", Some("a"), Side::Right),
            at("c", Some("a"), Side::Top),
            at("d", Some("b"), Side::Bottom),
        ])
        .unwrap();
        let present = |id| {
            Some(Present {
                id,
                size: Size { w: 100, h: 100 },
                scale_pct: 100,
                monitors: Monitors::default(),
            })
        };
        let (left, right, top, bottom) = (1, 2, 4, 8);
        let all = [present(1), present(2), present(3), present(4)];
        assert_eq!(drag_sides(&plan, &all, 0, true), left | right | top);
        assert_eq!(drag_sides(&plan, &all, 1, true), left | bottom);
        assert_eq!(drag_sides(&plan, &all, 2, true), bottom);
        assert_eq!(drag_sides(&plan, &all, 3, true), top);
        assert_eq!(drag_sides(&plan, &all, 4, true), 0, "no such placement");

        // Screens that are not connected lead nowhere; the way back leads
        // to the server when the screen there is gone.
        let some = [present(1), present(2), None, None];
        assert_eq!(drag_sides(&plan, &some, 0, true), left | right);
        assert_eq!(drag_sides(&plan, &some, 1, true), left);
        let none = [None, None, None, None];
        assert_eq!(drag_sides(&plan, &none, 0, true), left);
        assert_eq!(drag_sides(&plan, &none, 3, true), top);

        // A server that takes no drop: the way back to it is closed, the
        // way back to a connected client is not.
        assert_eq!(drag_sides(&plan, &all, 0, false), right | top);
        assert_eq!(drag_sides(&plan, &all, 1, false), left | bottom);
        assert_eq!(drag_sides(&plan, &all, 3, false), top);
        assert_eq!(drag_sides(&plan, &some, 0, false), right);
        assert_eq!(drag_sides(&plan, &none, 3, false), 0, "b is gone");
    }

    fn mon(x: i32, y: i32, w: u32, h: u32) -> proto::Monitor {
        proto::Monitor { x, y, w, h }
    }

    /// `(monitor, side)` of each exit.
    fn pairs(exits: &[DragExit]) -> Vec<(u16, u8)> {
        exits.iter().map(|e| (e.monitor, e.side)).collect()
    }

    #[test]
    fn each_side_exits_by_the_monitors_with_nothing_against_them_there() {
        let (left, right, top, bottom) = (0, 1, 2, 3);
        let one = [mon(0, 0, 1920, 1080)];
        assert_eq!(
            pairs(&outer_exits(0b1111, &one)),
            [(0, left), (0, right), (0, top), (0, bottom)]
        );
        // A taller monitor to the right, reaching higher and lower.
        let two = [mon(1920, 0, 2560, 1440), mon(0, 180, 1920, 1080)];
        assert_eq!(
            pairs(&outer_exits(0b1111, &two)),
            [
                (1, left),
                (0, right),
                (0, top),
                (1, top),
                (0, bottom),
                (1, bottom)
            ]
        );
        // Stacked: the lower one is against the upper one on its top.
        let stacked = [mon(0, 0, 1920, 1080), mon(0, 1080, 1920, 1080)];
        assert_eq!(
            pairs(&outer_exits(0b1100, &stacked)),
            [(0, top), (1, bottom)]
        );
        // A second monitor left of a laptop, the laptop lower: the border
        // between them is no exit.
        let desk = [mon(0, 0, 2560, 1440), mon(2560, 458, 1512, 982)];
        assert_eq!(pairs(&outer_exits(0b0011, &desk)), [(0, left), (1, right)]);
        // Only touching at a corner is not against.
        let corner = [mon(0, 0, 100, 100), mon(100, 100, 100, 100)];
        assert_eq!(
            pairs(&outer_exits(0b0011, &corner)),
            [(0, left), (1, left), (0, right), (1, right)]
        );
        assert_eq!(
            pairs(&outer_exits(0b0010, &[])),
            [(DragExit::DESKTOP, right)]
        );
        assert!(outer_exits(0, &one).is_empty());
    }

    #[test]
    fn drag_exits_are_the_outer_borders_of_the_monitors_on_the_open_sides() {
        use crate::edge::{Align, Size};
        use crate::layout::{Monitors, Placement};
        let at = |name: &str, of: Option<&str>, side: Side| Placement {
            name: Some(name.into()),
            of: of.map(String::from),
            side,
            align: Align::Proportional,
            offset: 0,
            server_monitor: None,
            split: None,
        };
        // server | a | b
        let plan = Plan::new(vec![
            at("a", None, Side::Right),
            at("b", Some("a"), Side::Right),
        ])
        .unwrap();
        let present = |id, monitors: &[proto::Monitor]| {
            Some(Present {
                id,
                size: Size { w: 4072, h: 1440 },
                scale_pct: 100,
                monitors: Monitors::new(monitors),
            })
        };
        let desk = [mon(0, 0, 2560, 1440), mon(2560, 458, 1512, 982)];
        let (left, right) = (0, 1);
        let live = [present(1, &desk), present(2, &[])];
        assert_eq!(
            pairs(&drag_exits(&plan, &live, 0, true)),
            [(0, left), (1, right)]
        );
        assert_eq!(pairs(&drag_exits(&plan, &live, 0, false)), [(1, right)]);
        assert_eq!(
            pairs(&drag_exits(&plan, &live, 1, false)),
            [(DragExit::DESKTOP, left)],
            "its monitors are not known"
        );
        let gone = [present(1, &desk), None];
        assert_eq!(pairs(&drag_exits(&plan, &gone, 0, false)), []);
        assert!(
            drag_exits(&plan, &live, 2, true).is_empty(),
            "no such placement"
        );
    }

    #[test]
    fn a_client_cut_in_two_is_left_at_the_cut_and_for_its_clients() {
        use crate::edge::{Align, Size};
        use crate::layout::{Monitors, Placement};
        let at = |name: &str, of: Option<&str>, side: Side| Placement {
            name: Some(name.into()),
            of: of.map(String::from),
            side,
            align: Align::Proportional,
            offset: 0,
            server_monitor: None,
            split: None,
        };
        let mac = Placement {
            split: Some(1),
            ..at("mac", None, Side::Left)
        };
        let present = |id, monitors: &[proto::Monitor]| {
            Some(Present {
                id,
                size: Size { w: 4072, h: 1440 },
                scale_pct: 100,
                monitors: Monitors::new(monitors),
            })
        };
        // A second monitor, then the laptop: the second monitor left of
        // the server, the laptop right of it.
        let desk = [mon(0, 0, 2560, 1440), mon(2560, 458, 1512, 982)];
        let (left, right, top) = (0, 1, 2);

        // A pc above it: its outer left and right borders lead nowhere.
        let plan = Plan::new(vec![mac.clone(), at("pc", Some("mac"), Side::Top)]).unwrap();
        let alone = [present(1, &desk), None];
        assert_eq!(
            pairs(&drag_exits(&plan, &alone, 0, true)),
            [(1, left), (0, right)]
        );
        assert!(drag_exits(&plan, &alone, 0, false).is_empty());
        let both = [present(1, &desk), present(2, &[])];
        assert_eq!(
            pairs(&drag_exits(&plan, &both, 0, true)),
            [(1, left), (0, right), (0, top), (1, top)]
        );
        assert_eq!(
            pairs(&drag_exits(&plan, &both, 0, false)),
            [(0, top), (1, top)]
        );

        // A pc on each outer side: there the border is its way.
        let plan = Plan::new(vec![
            mac.clone(),
            at("east", Some("mac"), Side::Right),
            at("west", Some("mac"), Side::Left),
        ])
        .unwrap();
        let all = [present(1, &desk), present(2, &[]), present(3, &[])];
        assert_eq!(
            pairs(&drag_exits(&plan, &all, 0, true)),
            [(0, left), (1, left), (0, right), (1, right)]
        );
        assert_eq!(
            pairs(&drag_exits(&plan, &all, 0, false)),
            [(0, left), (1, right)]
        );
        // Apart, the second monitor's right border is not against the
        // laptop: still the cut, not the way to the pc on the right.
        let apart = [mon(0, 0, 1920, 1080), mon(2000, 0, 1920, 1080)];
        let east = [present(1, &apart), present(2, &[]), None];
        assert_eq!(pairs(&drag_exits(&plan, &east, 0, false)), [(1, right)]);
        assert_eq!(
            pairs(&drag_exits(&plan, &east, 0, true)),
            [(1, left), (0, right), (1, right)]
        );

        // The laptop alone cannot be cut: whole on its side, as without
        // split.
        let laptop = [mon(0, 0, 1512, 982)];
        for live in [
            [present(1, &laptop), present(2, &[]), None],
            [present(1, &laptop), None, None],
        ] {
            for to_server in [true, false] {
                let sides = drag_sides(&plan, &live, 0, to_server);
                assert_eq!(
                    drag_exits(&plan, &live, 0, to_server),
                    outer_exits(sides, &laptop)
                );
            }
        }
        assert_eq!(
            pairs(&drag_exits(
                &plan,
                &[present(1, &laptop), None, None],
                0,
                true
            )),
            [(0, right)]
        );
    }

    #[test]
    fn a_hand_on_is_taken_once_and_only_for_its_copy() {
        let r = RemoteDrag::new();
        assert_eq!(r.take_handed_on(7), None);
        r.hand_on(7, None);
        assert_eq!(r.take_handed_on(8), None, "another copy");
        assert_eq!(r.take_handed_on(7), Some(None));
        assert_eq!(r.take_handed_on(7), None, "taken");
        r.hand_on(7, Some(20));
        r.hand_on(9, Some(10));
        assert_eq!(r.take_handed_on(7), None, "the newer one counts");
        assert_eq!(r.take_handed_on(9), Some(Some(10)));
    }
}
