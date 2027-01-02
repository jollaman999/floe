//! Where each client screen sits, next to the server screen or next to another
//! client screen, and which clients are connected while the server runs.
//!
//! The placements form a tree with the server at the root: each client names
//! the screen it is next to (`of`, the server when not given) and the side of
//! that screen it is on. The cursor moves along the tree: from the server to a
//! client next to it, from a client to the screens next to it.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use crate::Side;
use crate::drag::Waker;
use crate::edge::{self, Align, Border, Layout, Rect, Size};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where one client screen sits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// The client's name (`Hello.name`), compared ignoring ASCII case. `None` is
    /// the client of the single-client settings (`side`, `align`, ...): any
    /// client whose name is not placed takes it.
    pub name: Option<String>,
    /// Name of the client screen this one is next to; `None` = the server.
    pub of: Option<String>,
    /// Side of that screen this one is on.
    pub side: Side,
    pub align: Align,
    /// Pixels moved along that side (1:1 alignments only).
    pub offset: i32,
    /// Server monitor whose side it is attached to; only next to the server.
    pub server_monitor: Option<usize>,
    /// Puts the server between the client's monitors: they are cut in two at
    /// the `n`th place (from 1) where a line crosses no monitor, across for
    /// `side` left or right, down for top or bottom, and the part before the
    /// cut goes on the server's left (top) side, the rest on its right
    /// (bottom) side. `side` is where the whole screen goes when the monitors
    /// cannot be cut there (see [`cut`]). Only next to the server.
    pub split: Option<u8>,
}

impl Placement {
    /// A client next to the server, of the single-client settings.
    pub fn unnamed(side: Side) -> Placement {
        Placement {
            name: None,
            of: None,
            side,
            align: Align::Proportional,
            offset: 0,
            server_monitor: None,
            split: None,
        }
    }

    pub fn layout(&self) -> Layout {
        Layout {
            side: self.side,
            align: self.align,
            offset: self.offset,
        }
    }

    /// The name for the log.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or("(unnamed)")
    }

    /// The settings file lines (key, value) that give this placement: the
    /// single-client keys `side`, `align`, `offset`, `server_monitor`, `split`
    /// for the unnamed client, `client.NAME.of`, `client.NAME.side`, ... for
    /// the others.
    /// Defaults (next to the server, proportional, offset 0) are left out.
    pub fn config_lines(&self) -> Vec<(String, String)> {
        let key = |k: &str| match &self.name {
            Some(n) => format!("client.{n}.{k}"),
            None => k.to_string(),
        };
        let mut lines = Vec::new();
        if let Some(of) = &self.of {
            lines.push((key("of"), of.clone()));
        }
        lines.push((key("side"), self.side.to_string()));
        if self.align != Align::Proportional {
            lines.push((key("align"), self.align.to_string()));
        }
        if self.offset != 0 {
            lines.push((key("offset"), self.offset.to_string()));
        }
        if let Some(n) = self.server_monitor {
            lines.push((key("server_monitor"), n.to_string()));
        }
        if let Some(n) = self.split {
            lines.push((key("split"), n.to_string()));
        }
        lines
    }
}

/// A checked arrangement of client screens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    placements: Vec<Placement>,
    /// Index of the placement each one is next to; `None` = the server.
    parent: Vec<Option<usize>>,
}

/// A client screen next to the server: which server border leads to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Root {
    pub slot: usize,
    pub side: Side,
    pub server_monitor: Option<usize>,
}

/// Why placements do not make a [`Plan`]. A client is named by its name,
/// `None` for the unnamed one. Said in English by [`fmt::Display`]; the
/// settings window says it in its own language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    /// No client screen is placed.
    Empty,
    /// A client name is empty.
    EmptyName,
    /// `server` names a client.
    ServerName,
    /// The client is placed twice.
    Twice(Option<String>),
    /// The unnamed client is next to another client.
    UnnamedOf,
    /// The client has an offset with proportional align.
    OffsetProportional(Option<String>),
    /// The client is next to another client and names a server monitor.
    MonitorOf(Option<String>),
    /// The client is next to another client and is split.
    SplitOf(Option<String>),
    /// The client is next to `of`, which is not placed.
    NotPlaced { client: Option<String>, of: String },
    /// The screens the client is next to lead around, not to the server.
    NoWayBack(Option<String>),
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = |n: &Option<String>| n.clone().unwrap_or_else(|| "(unnamed)".into());
        match self {
            Self::Empty => f.write_str("no client screen is placed"),
            Self::EmptyName => f.write_str("a client name is empty"),
            Self::ServerName => f.write_str("\"server\" cannot be a client name"),
            Self::Twice(n) => write!(f, "client {} is placed twice", label(n)),
            Self::UnnamedOf => f.write_str("the unnamed client can only be next to the server"),
            Self::OffsetProportional(n) => write!(
                f,
                "client {}: offset needs align = top, center or bottom",
                label(n)
            ),
            Self::MonitorOf(n) => write!(
                f,
                "client {}: server_monitor is only for a client next to the server",
                label(n)
            ),
            Self::SplitOf(n) => write!(
                f,
                "client {}: split is only for a client next to the server",
                label(n)
            ),
            Self::NotPlaced { client, of } => write!(
                f,
                "client {} is next to {of:?}, which is not placed",
                label(client)
            ),
            Self::NoWayBack(n) => write!(f, "client {} does not lead back to the server", label(n)),
        }
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

impl Plan {
    /// Checks names, the screens they are next to and the values.
    pub fn new(placements: Vec<Placement>) -> Result<Plan, PlanError> {
        if placements.is_empty() {
            return Err(PlanError::Empty);
        }
        for (i, p) in placements.iter().enumerate() {
            let label = || p.name.clone();
            if let Some(name) = &p.name {
                if name.is_empty() {
                    return Err(PlanError::EmptyName);
                }
                if same_name(name, "server") {
                    return Err(PlanError::ServerName);
                }
            }
            let twice = placements[..i].iter().any(|q| match (&p.name, &q.name) {
                (Some(a), Some(b)) => same_name(a, b),
                (None, None) => true,
                _ => false,
            });
            if twice {
                return Err(PlanError::Twice(label()));
            }
            if p.name.is_none() && p.of.is_some() {
                return Err(PlanError::UnnamedOf);
            }
            if p.offset != 0 && p.align == Align::Proportional {
                return Err(PlanError::OffsetProportional(label()));
            }
            if p.of.is_some() && p.server_monitor.is_some() {
                return Err(PlanError::MonitorOf(label()));
            }
            let of_client = p.of.as_deref().is_some_and(|of| !same_name(of, "server"));
            if of_client && p.split.is_some() {
                return Err(PlanError::SplitOf(label()));
            }
        }
        let mut parent = Vec::with_capacity(placements.len());
        for p in &placements {
            let of = match &p.of {
                None => None,
                Some(of) if same_name(of, "server") => None,
                Some(of) => {
                    let found = placements
                        .iter()
                        .position(|q| q.name.as_deref().is_some_and(|n| same_name(n, of)));
                    match found {
                        Some(j) => Some(j),
                        None => {
                            return Err(PlanError::NotPlaced {
                                client: p.name.clone(),
                                of: of.clone(),
                            });
                        }
                    }
                }
            };
            parent.push(of);
        }
        for start in 0..placements.len() {
            let mut at = parent[start];
            for _ in 0..placements.len() {
                match at {
                    Some(j) if j == start => {
                        return Err(PlanError::NoWayBack(placements[start].name.clone()));
                    }
                    Some(j) => at = parent[j],
                    None => break,
                }
            }
            if at.is_some() {
                return Err(PlanError::NoWayBack(placements[start].name.clone()));
            }
        }
        Ok(Plan { placements, parent })
    }

    pub fn placements(&self) -> &[Placement] {
        &self.placements
    }

    pub fn len(&self) -> usize {
        self.placements.len()
    }

    pub fn is_empty(&self) -> bool {
        self.placements.is_empty()
    }

    /// The placement a client called `name` takes: the one with its name, or
    /// else the unnamed one if there is one.
    pub fn slot_for(&self, name: &str) -> Option<usize> {
        let p = &self.placements;
        p.iter()
            .position(|q| q.name.as_deref().is_some_and(|n| same_name(n, name)))
            .or_else(|| p.iter().position(|q| q.name.is_none()))
    }

    /// The placement `slot` is next to; `None` = the server.
    pub fn parent(&self, slot: usize) -> Option<usize> {
        self.parent[slot]
    }

    /// Clients next to the server, in the order they are placed. A split
    /// client is next to two sides: its `side`, then the opposite one.
    pub fn roots(&self) -> Vec<Root> {
        let mut out = Vec::new();
        for (i, p) in self.placements.iter().enumerate() {
            if self.parent[i].is_some() {
                continue;
            }
            let sides = [Some(p.side), p.split.map(|_| p.side.opposite())];
            for side in sides.into_iter().flatten() {
                out.push(Root {
                    slot: i,
                    side,
                    server_monitor: p.server_monitor,
                });
            }
        }
        out
    }

    /// Clients on `side` of the client in `slot`, in the order they are placed.
    fn children(&self, slot: usize, side: Side) -> impl Iterator<Item = usize> + '_ {
        (0..self.len())
            .filter(move |&i| self.parent[i] == Some(slot) && self.placements[i].side == side)
    }
}

/// The server border the cursor touches and the client next to it there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub slot: usize,
    /// The side of the server the client is on there.
    pub side: Side,
    /// The cursor position, moved onto the border.
    pub at: (i32, i32),
    pub border: Border,
}

/// The clients the local cursor at `pt` may enter, nearest first in placement
/// order (see [`edge::probe`]). `desk` is the virtual screen, `monitors` the
/// monitor list `server_monitor` numbers count in, and `monitor_at` gives the
/// monitor under `pt`; it is called at most once.
pub fn probe(
    roots: &[Root],
    pt: (i32, i32),
    desk: Rect,
    monitors: &[Rect],
    mut monitor_at: impl FnMut() -> Option<Rect>,
) -> Vec<Entry> {
    let mut under: Option<Option<Rect>> = None;
    let mut hits = Vec::new();
    for root in roots {
        let target = match root.server_monitor {
            Some(n) => match monitors.get(n) {
                Some(m) => Some(*m),
                None => continue,
            },
            None => None,
        };
        let (x, y, border) = edge::probe(root.side, pt, desk, target, || {
            *under.get_or_insert_with(&mut monitor_at)
        });
        if let Some(border) = border {
            hits.push(Entry {
                slot: root.slot,
                side: root.side,
                at: (x, y),
                border,
            });
        }
    }
    hits
}

/// A connected client in a placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Present {
    /// Session id.
    pub id: u64,
    pub size: Size,
    /// Its display scale in percent.
    pub scale_pct: u16,
    pub monitors: Monitors,
}

/// A client's monitors as its `Hello` listed them, in its screen's pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Monitors {
    n: u8,
    list: [proto::Monitor; proto::MAX_MONITORS],
}

impl Monitors {
    /// The first [`proto::MAX_MONITORS`] of `list` that have an area.
    pub fn new(list: &[proto::Monitor]) -> Monitors {
        let mut m = Monitors::default();
        for r in list.iter().filter(|r| r.w > 0 && r.h > 0) {
            if usize::from(m.n) == proto::MAX_MONITORS {
                break;
            }
            m.list[usize::from(m.n)] = *r;
            m.n += 1;
        }
        m
    }

    pub fn len(&self) -> usize {
        usize::from(self.n)
    }

    /// The monitors with an area, in the order `Hello` listed them.
    pub fn list(&self) -> &[proto::Monitor] {
        &self.list[..self.len()]
    }

    /// The monitor (x, y) is on.
    pub fn at(&self, (x, y): (i32, i32)) -> Option<proto::Monitor> {
        self.list().iter().copied().find(|m| {
            let (x, y) = (i64::from(x), i64::from(y));
            let (mx, my) = (i64::from(m.x), i64::from(m.y));
            x >= mx && y >= my && x < mx + i64::from(m.w) && y < my + i64::from(m.h)
        })
    }
}

/// One of the two parts of a client screen cut by [`Placement::split`]: the
/// box around its monitors, in the client's pixels, and its side that leads
/// to the server (the cut).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Piece {
    pub area: Rect,
    pub door: Side,
}

impl Piece {
    pub fn size(&self) -> Size {
        Size {
            w: self.area.width(),
            h: self.area.height(),
        }
    }

    /// `v` (client pixels) as a position within the piece.
    pub fn to_piece(&self, v: (i32, i32)) -> (i32, i32) {
        (v.0 - self.area.left, v.1 - self.area.top)
    }

    /// A position within the piece as client pixels.
    pub fn to_client(&self, v: (i32, i32)) -> (i32, i32) {
        (v.0 + self.area.left, v.1 + self.area.top)
    }
}

/// Where `m` starts and ends across (left or right `side`) or down.
fn span_of(side: Side, m: &proto::Monitor) -> (i64, i64) {
    let (start, len) = match side {
        Side::Left | Side::Right => (m.x, m.w),
        Side::Top | Side::Bottom => (m.y, m.h),
    };
    (i64::from(start), i64::from(start) + i64::from(len))
}

fn clamp_i32(v: i64) -> i32 {
    v.clamp(i32::MIN.into(), i32::MAX.into()) as i32
}

/// The box around the monitors of `monitors` numbered in `which`.
fn bounds(monitors: &[proto::Monitor], which: &[(i64, i64, usize)]) -> Rect {
    let mut r: Option<(i64, i64, i64, i64)> = None;
    for &(_, _, i) in which {
        let m = &monitors[i];
        let (l, t) = (i64::from(m.x), i64::from(m.y));
        let (rt, b) = (l + i64::from(m.w), t + i64::from(m.h));
        r = Some(match r {
            None => (l, t, rt, b),
            Some((a, c, d, e)) => (a.min(l), c.min(t), d.max(rt), e.max(b)),
        });
    }
    let (left, top, right, bottom) = r.unwrap_or_default();
    Rect {
        left: clamp_i32(left),
        top: clamp_i32(top),
        right: clamp_i32(right),
        bottom: clamp_i32(bottom),
    }
}

/// The monitors with an area, as (start, end, index in `monitors`) across
/// for `side` left or right, down for top or bottom, sorted; at most
/// [`proto::MAX_MONITORS`] of them.
fn spans(
    side: Side,
    monitors: &[proto::Monitor],
) -> ([(i64, i64, usize); proto::MAX_MONITORS], usize) {
    let mut out = [(0, 0, 0); proto::MAX_MONITORS];
    let mut n = 0;
    for (i, m) in monitors.iter().enumerate() {
        if m.w == 0 || m.h == 0 {
            continue;
        }
        if n == out.len() {
            break;
        }
        let (start, end) = span_of(side, m);
        out[n] = (start, end, i);
        n += 1;
    }
    out[..n].sort_unstable();
    (out, n)
}

/// Where `n` (see [`Placement::split`]) cuts the client's `monitors` for a
/// client on `side`: the part before the cut and the part after it. `None`
/// where there are fewer than `n` places to cut (one monitor, monitors
/// above each other for left or right), which leaves the screen whole.
pub fn cut(side: Side, n: u8, monitors: &[proto::Monitor]) -> Option<[Piece; 2]> {
    let (all, len) = spans(side, monitors);
    let all = &all[..len];
    let mut reach = all.first()?.1;
    let mut cuts = 0;
    for k in 1..all.len() {
        if all[k].0 >= reach {
            cuts += 1;
            if cuts == n {
                let (before, after) = match side {
                    Side::Left | Side::Right => (Side::Right, Side::Left),
                    Side::Top | Side::Bottom => (Side::Bottom, Side::Top),
                };
                return Some([
                    Piece {
                        area: bounds(monitors, &all[..k]),
                        door: before,
                    },
                    Piece {
                        area: bounds(monitors, &all[k..]),
                        door: after,
                    },
                ]);
            }
        }
        reach = reach.max(all[k].1);
    }
    None
}

/// The piece of `pieces` for the client on `side` of the server: the one
/// before the cut on the left or top, the other on the right or bottom.
pub fn piece_on(pieces: &[Piece; 2], side: Side) -> Piece {
    match side {
        Side::Left | Side::Top => pieces[0],
        Side::Right | Side::Bottom => pieces[1],
    }
}

/// The piece of `pieces` the client position `v` belongs to, and `v` moved
/// into it: by the side of the cut it is on.
pub fn piece_at(pieces: &[Piece; 2], v: (i32, i32)) -> (Piece, (i32, i32)) {
    let [a, b] = pieces;
    let (at, end, start) = match a.door {
        Side::Right | Side::Left => (v.0, a.area.right, b.area.left),
        Side::Bottom | Side::Top => (v.1, a.area.bottom, b.area.top),
    };
    let mid = (i64::from(end) + i64::from(start)).div_euclid(2);
    let p = if i64::from(at) < mid { *a } else { *b };
    (p, p.area.clamp(v.0, v.1))
}

/// The monitors of a client on `side` split at `n` (see
/// [`Placement::split`]) whose side leads to the server, as (index in
/// `monitors`, that side): those of each piece that reach the cut. Empty
/// where `n` does not cut the monitors.
pub fn split_exits(side: Side, n: u8, monitors: &[proto::Monitor]) -> Vec<(usize, Side)> {
    let Some(pieces) = cut(side, n, monitors) else {
        return Vec::new();
    };
    let (all, len) = spans(side, monitors);
    let after_start = match pieces[1].door {
        Side::Left => pieces[1].area.left,
        _ => pieces[1].area.top,
    };
    let mut out = Vec::new();
    for &(start, end, i) in &all[..len] {
        let (piece, at) = if start < i64::from(after_start) {
            (pieces[0], end)
        } else {
            (pieces[1], start)
        };
        let door = match piece.door {
            Side::Left => piece.area.left,
            Side::Right => piece.area.right,
            Side::Top => piece.area.top,
            Side::Bottom => piece.area.bottom,
        };
        if at == i64::from(door) {
            out.push((i, piece.door));
        }
    }
    out.sort_unstable_by_key(|&(i, _)| i);
    out
}

/// Which placements have a connected client, shared between the session
/// threads and the input capture.
pub struct Live {
    generation: AtomicU64,
    slots: Mutex<Vec<Option<Present>>>,
    /// The last sessions that took over from an older session of the same
    /// client (older id, newer id), newest last.
    successors: Mutex<Vec<(u64, u64)>>,
    /// The two connections of each client whose input helper takes its
    /// input, or did, newest last.
    pairs: Mutex<Vec<Pair>>,
    /// The session the capture took the cursor to with a drag, ahead of the
    /// hub: (slot, session).
    ahead: Mutex<Option<(usize, u64)>>,
    /// [`Live::goes_now`] since [`Live::take_passed`].
    passed: AtomicBool,
    /// [`Live::moves_again`] since [`Live::take_again`].
    again: AtomicBool,
    waker: Mutex<Option<Waker>>,
    /// Whether the client of each session takes where a button was made
    /// (`Msg::ButtonAt`), as far as it told; the session holds the other end.
    places: Mutex<Vec<(u64, Weak<AtomicBool>)>>,
    /// What a test has the hub do once, right after the next [`Live::read`].
    #[cfg(test)]
    pub(crate) after_read: Mutex<Option<fn(&Live)>>,
}

/// See [`Live::set_pair`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pair {
    /// The input helper's session and the user's Floe's.
    pub helper: u64,
    pub user: u64,
    /// Whether each can take input now.
    pub helper_can: bool,
    pub user_can: bool,
    /// Whether a drag of files can go to the user's Floe now: that one alone
    /// drops them, whosever window is in front.
    pub user_drags: bool,
    /// The helper takes the client's input.
    pub on: bool,
}

impl Pair {
    fn same(&self, other: &Pair) -> bool {
        (self.helper, self.user) == (other.helper, other.user)
    }
}

/// How many takeovers [`Live`] remembers.
const SUCCESSORS_KEPT: usize = 8;

impl Live {
    pub fn new(slots: usize) -> Live {
        Live {
            generation: AtomicU64::new(0),
            slots: Mutex::new(vec![None; slots]),
            successors: Mutex::new(Vec::new()),
            pairs: Mutex::new(Vec::new()),
            ahead: Mutex::new(None),
            passed: AtomicBool::new(false),
            again: AtomicBool::new(false),
            waker: Mutex::new(None),
            places: Mutex::default(),
            #[cfg(test)]
            after_read: Mutex::default(),
        }
    }

    /// The two connections of a client whose input helper takes its input
    /// are as `pair` says now.
    pub fn set_pair(&self, pair: Pair) {
        {
            let mut pairs = lock(&self.pairs);
            if let Some(p) = pairs.iter_mut().find(|p| p.same(&pair)) {
                if *p == pair {
                    return;
                }
                *p = pair;
            } else {
                if pairs.len() == SUCCESSORS_KEPT {
                    pairs.remove(0);
                }
                pairs.push(pair);
            }
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Session `id` is gone: it can take no input any more.
    pub fn gone(&self, id: u64) {
        let mut any = false;
        for p in lock(&self.pairs).iter_mut() {
            p.helper_can &= p.helper != id;
            p.user_can &= p.user != id;
            p.user_drags &= p.user != id;
            any |= p.helper == id || p.user == id;
        }
        if any {
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// The session a drag of files onto the client of session `id` goes to:
    /// its user's Floe's, with the input while the drag lasts, when its
    /// helper takes the input.
    pub fn drags_by(&self, id: u64) -> u64 {
        lock(&self.pairs)
            .iter()
            .rev()
            .find(|p| p.helper == id && p.on && p.user_drags)
            .map_or(id, |p| p.user)
    }

    /// `takes` says from now on whether the client of session `id` takes
    /// where a button was made.
    pub(crate) fn tells_places(&self, id: u64, takes: &Arc<AtomicBool>) {
        let mut places = lock(&self.places);
        places.retain(|(_, t)| t.strong_count() > 0);
        places.push((id, Arc::downgrade(takes)));
    }

    /// Whether the client of session `id` takes where a button was made.
    pub(crate) fn takes_places(&self, id: u64) -> bool {
        lock(&self.places)
            .iter()
            .find(|(s, _)| *s == id)
            .and_then(|(_, t)| t.upgrade())
            .is_some_and(|t| t.load(Ordering::Relaxed))
    }

    /// Whether `a` and `b` are the two connections of one client that pass
    /// the input on to each other with what is held down.
    pub fn paired(&self, a: u64, b: u64) -> bool {
        lock(&self.pairs)
            .iter()
            .any(|p| (p.helper, p.user) == (a, b) || (p.helper, p.user) == (b, a))
    }

    /// Whether session `id`, one of a pair, can still take input.
    pub fn can(&self, id: u64) -> bool {
        lock(&self.pairs)
            .iter()
            .any(|p| (p.helper == id && p.helper_can) || (p.user == id && p.user_can))
    }

    /// The capture takes the cursor to session `id` of the client in `slot`
    /// with a drag, though another session of it is in the placement: until
    /// [`Live::caught_up`], the cursor stays there.
    pub fn go_ahead(&self, slot: usize, id: u64) {
        *lock(&self.ahead) = Some((slot, id));
    }

    /// A capture starts: what the one before did ahead of the hub is over,
    /// also when that ended before the hub heard.
    pub fn starts(&self) {
        *lock(&self.ahead) = None;
    }

    /// Whether the capture went to session `id` ahead of the hub.
    pub fn is_ahead(&self, id: u64) -> bool {
        lock(&self.ahead).is_some_and(|(_, a)| a == id)
    }

    /// The hub heard that the cursor went to session `id`, and put in the
    /// placement whichever gets the input: when that is another one, the
    /// cursor goes over to it.
    pub fn caught_up(&self, id: u64) {
        let slot = {
            let mut ahead = lock(&self.ahead);
            match *ahead {
                Some((slot, a)) if a == id => {
                    *ahead = None;
                    slot
                }
                _ => return,
            }
        };
        if let Some(p) = self.read().get(slot).copied().flatten()
            && p.id != id
        {
            self.hand_over(slot, id, p);
        }
    }

    /// Puts `present` in `slot` in place of session `from` of the same
    /// client, which connected again or whose other connection has the
    /// turn now: the cursor on `from` goes over to it (see
    /// [`Live::succeeds`]).
    pub fn hand_over(&self, slot: usize, from: u64, present: Present) {
        self.hand_over_by(slot, from, None, present);
    }

    /// [`Live::hand_over`] as if session `by` had had the input in between.
    pub(crate) fn hand_over_by(&self, slot: usize, from: u64, by: Option<u64>, present: Present) {
        {
            let mut s = lock(&self.successors);
            let mut from = from;
            for to in by.into_iter().chain([present.id]) {
                if s.len() == SUCCESSORS_KEPT {
                    s.remove(0);
                }
                s.push((from, to));
                from = to;
            }
        }
        self.set(slot, Some(present));
    }

    /// Has the capture go along to where the input of a client went
    /// ([`Live::hand_over`]) also with the mouse at rest: what the connection
    /// before had yet to put in goes in there.
    pub(crate) fn goes_now(&self) {
        self.passed.store(true, Ordering::Release);
        let waker = lock(&self.waker).clone();
        if let Some(wake) = waker {
            wake();
        }
    }

    /// Calls `waker` from now on at each [`Live::goes_now`].
    pub(crate) fn wake_with(&self, waker: Waker) {
        *lock(&self.waker) = Some(waker);
    }

    /// `waker` is not called any more, unless another one took its place.
    pub(crate) fn wake_no_more(&self, waker: &Waker) {
        lock(&self.waker).take_if(|w| Arc::ptr_eq(w, waker));
    }

    /// Has the capture tell the client where the cursor is, also with the mouse
    /// at rest.
    pub(crate) fn moves_again(&self) {
        self.again.store(true, Ordering::Release);
        self.goes_now();
    }

    /// Whether [`Live::moves_again`] was called since the last call.
    pub(crate) fn take_again(&self) -> bool {
        self.again.swap(false, Ordering::AcqRel)
    }

    /// Whether [`Live::goes_now`] was called since the last call.
    pub fn take_passed(&self) -> bool {
        self.passed.load(Ordering::Relaxed) && self.passed.swap(false, Ordering::AcqRel)
    }

    /// Whether session `to` took over from session `from`, directly or
    /// through sessions in between.
    pub fn succeeds(&self, from: u64, to: u64) -> bool {
        self.follows(from, to, |_, _| true)
    }

    /// Whether session `to` took over from session `from` with what is held
    /// down ([`Live::paired`]). An input helper that was killed and the next
    /// one are no pair, but each is one with the user's Floe, which had the
    /// input in between, if only for less than the capture takes to look.
    pub fn takes_along(&self, from: u64, to: u64) -> bool {
        self.paired(from, to) || self.follows(from, to, |a, b| self.paired(a, b))
    }

    /// Whether session `to` took over from session `from`, each in between
    /// from the one before it as `step` says.
    fn follows(&self, from: u64, to: u64, step: impl Fn(u64, u64) -> bool) -> bool {
        let s = lock(&self.successors);
        let mut at = from;
        for _ in 0..SUCCESSORS_KEPT {
            match s.iter().rev().find(|(old, _)| *old == at) {
                Some((_, new)) if !step(at, *new) => return false,
                Some((_, new)) if *new == to => return true,
                Some((_, new)) => at = *new,
                None => return false,
            }
        }
        false
    }

    /// Counts up on every change.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn set(&self, slot: usize, present: Option<Present>) {
        let mut slots = lock(&self.slots);
        if let Some(s) = slots.get_mut(slot) {
            *s = present;
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub fn read(&self) -> Vec<Option<Present>> {
        let slots = lock(&self.slots).clone();
        #[cfg(test)]
        {
            let then = lock(&self.after_read).take();
            if let Some(then) = then {
                then(self);
            }
        }
        slots
    }
}

/// Where a virtual cursor goes when it tries to leave a client screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hop {
    /// Nothing connected lies there; it stays on the screen.
    Stay,
    /// Back to the server.
    Server,
    /// Onto the client in `slot` at `v`.
    Client { slot: usize, v: (i32, i32) },
}

/// Where the cursor at `at` on the `side` border of the client in `from` goes.
/// A client on that side that lies against `at` wins over the screen `from` is
/// next to. A client next to a screen that is not connected goes back to the
/// server that way. A client that is `cut` (see [`cut`]) leads to the server
/// only through the cut, which the caller sees to: its outer borders lead
/// only to the clients next to them.
pub fn hop(
    plan: &Plan,
    live: &[Option<Present>],
    from: usize,
    side: Side,
    at: (i32, i32),
    cut: bool,
) -> Hop {
    let Some(here) = live.get(from).copied().flatten() else {
        return Hop::Server;
    };
    for c in plan.children(from, side) {
        let Some(there) = live.get(c).copied().flatten() else {
            continue;
        };
        let layout = plan.placements[c].layout();
        if let Some(v) = edge::enter_point(layout, at, edge::whole(here.size), there.size) {
            return Hop::Client { slot: c, v };
        }
    }
    let p = &plan.placements[from];
    if cut || p.side.opposite() != side {
        return Hop::Stay;
    }
    let Some(up) = plan.parent[from] else {
        return Hop::Server;
    };
    let Some(there) = live.get(up).copied().flatten() else {
        return Hop::Server;
    };
    let a = edge::return_along(p.layout(), edge::whole(there.size), here.size, at);
    Hop::Client {
        slot: up,
        v: edge::border_pixel(p.side, there.size, a),
    }
}

/// A connected client, for [`Snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub name: String,
    pub w: i32,
    pub h: i32,
    /// False when the name is not in the arrangement: the cursor does not go there.
    pub placed: bool,
}

/// Where the cursor is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Cursor {
    #[default]
    Server,
    Client(String),
}

/// The connected clients and where the cursor is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub clients: Vec<Client>,
    pub cursor: Cursor,
}

/// A [`Snapshot`] the server keeps up to date, for others to read.
#[derive(Debug, Default)]
pub struct Watch(Mutex<Snapshot>);

impl Watch {
    pub fn get(&self) -> Snapshot {
        lock(&self.0).clone()
    }

    pub(crate) fn update(&self, f: impl FnOnce(&mut Snapshot)) {
        f(&mut lock(&self.0));
    }
}

/// Shared handles to the arrangement, for the input capture.
#[derive(Clone)]
pub(crate) struct Shared {
    pub plan: Arc<Plan>,
    pub live: Arc<Live>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(name: &str, of: Option<&str>, side: Side) -> Placement {
        Placement {
            name: Some(name.into()),
            of: of.map(String::from),
            side,
            align: Align::Proportional,
            offset: 0,
            server_monitor: None,
            split: None,
        }
    }

    fn one(align: Align, offset: i32, p: Placement) -> Placement {
        Placement { align, offset, ..p }
    }

    const FHD: Size = Size { w: 1920, h: 1080 };
    const SMALL: Size = Size { w: 1280, h: 720 };

    fn present(id: u64, size: Size) -> Option<Present> {
        Some(Present {
            id,
            size,
            scale_pct: 100,
            monitors: Monitors::default(),
        })
    }

    #[test]
    fn plans_are_checked() {
        let cases: Vec<(Vec<Placement>, &str)> = vec![
            (vec![], "no client screen is placed"),
            (
                vec![at("a", None, Side::Right), at("A", None, Side::Left)],
                "client A is placed twice",
            ),
            (
                vec![
                    Placement::unnamed(Side::Left),
                    Placement::unnamed(Side::Top),
                ],
                "client (unnamed) is placed twice",
            ),
            (
                vec![at("a", Some("b"), Side::Right)],
                "client a is next to \"b\", which is not placed",
            ),
            (
                vec![
                    at("a", Some("b"), Side::Right),
                    at("b", Some("a"), Side::Left),
                ],
                "client a does not lead back to the server",
            ),
            (
                vec![at("a", Some("a"), Side::Right)],
                "client a does not lead back to the server",
            ),
            (
                vec![at("server", None, Side::Right)],
                "\"server\" cannot be a client name",
            ),
            (vec![at("", None, Side::Right)], "a client name is empty"),
            (
                vec![Placement {
                    offset: 5,
                    ..at("a", None, Side::Right)
                }],
                "client a: offset needs align = top, center or bottom",
            ),
            (
                vec![
                    at("a", None, Side::Right),
                    Placement {
                        server_monitor: Some(1),
                        ..at("b", Some("a"), Side::Right)
                    },
                ],
                "client b: server_monitor is only for a client next to the server",
            ),
            (
                vec![
                    at("a", None, Side::Right),
                    Placement {
                        of: Some("a".into()),
                        ..Placement::unnamed(Side::Right)
                    },
                ],
                "the unnamed client can only be next to the server",
            ),
        ];
        for (placements, want) in cases {
            assert_eq!(
                Plan::new(placements.clone()).map_err(|e| e.to_string()),
                Err(want.into()),
                "{placements:?}"
            );
        }
        let plan = Plan::new(vec![
            at("b", Some("A"), Side::Right),
            at("a", Some("server"), Side::Right),
            Placement::unnamed(Side::Left),
        ])
        .unwrap();
        assert_eq!(plan.parent(0), Some(1));
        assert_eq!(plan.parent(1), None);
        assert_eq!(
            plan.roots(),
            [
                Root {
                    slot: 1,
                    side: Side::Right,
                    server_monitor: None
                },
                Root {
                    slot: 2,
                    side: Side::Left,
                    server_monitor: None
                }
            ]
        );
    }

    #[test]
    fn names_take_their_placement_and_others_the_unnamed_one() {
        let plan = Plan::new(vec![
            at("laptop", None, Side::Right),
            Placement::unnamed(Side::Left),
        ])
        .unwrap();
        assert_eq!(plan.slot_for("laptop"), Some(0));
        assert_eq!(plan.slot_for("LAPTOP"), Some(0));
        assert_eq!(plan.slot_for("desk"), Some(1));
        assert_eq!(plan.slot_for(""), Some(1));
        let named = Plan::new(vec![at("laptop", None, Side::Right)]).unwrap();
        assert_eq!(named.slot_for("desk"), None);
    }

    /// server | A | B, all 1920x1080 except B (1280x720, top aligned, 100 down).
    fn row() -> (Plan, Vec<Option<Present>>) {
        let plan = Plan::new(vec![
            at("a", None, Side::Right),
            one(Align::Top, 100, at("b", Some("a"), Side::Right)),
        ])
        .unwrap();
        (plan, vec![present(1, FHD), present(2, SMALL)])
    }

    #[test]
    fn hops_along_a_row_and_back() {
        let (plan, live) = row();
        // A's right border, row 500: B starts 100 down, so B row 400.
        assert_eq!(
            hop(&plan, &live, 0, Side::Right, (1919, 500), false),
            Hop::Client {
                slot: 1,
                v: (0, 400)
            }
        );
        // B's left border, row 400: back to A row 500 on A's right border.
        assert_eq!(
            hop(&plan, &live, 1, Side::Left, (0, 400), false),
            Hop::Client {
                slot: 0,
                v: (1919, 500)
            }
        );
        // A's left border: the server.
        assert_eq!(
            hop(&plan, &live, 0, Side::Left, (0, 10), false),
            Hop::Server
        );
        // Nothing above, below or right of B, nothing above A.
        assert_eq!(
            hop(&plan, &live, 1, Side::Right, (1279, 0), false),
            Hop::Stay
        );
        assert_eq!(hop(&plan, &live, 1, Side::Top, (5, 0), false), Hop::Stay);
        assert_eq!(hop(&plan, &live, 0, Side::Top, (5, 0), false), Hop::Stay);
    }

    #[test]
    fn rows_without_a_screen_next_to_them_do_not_cross() {
        let (plan, live) = row();
        // A rows 0..100 and 820.. have no B next to them.
        assert_eq!(
            hop(&plan, &live, 0, Side::Right, (1919, 99), false),
            Hop::Stay
        );
        assert_eq!(
            hop(&plan, &live, 0, Side::Right, (1919, 100), false),
            Hop::Client { slot: 1, v: (0, 0) }
        );
        assert_eq!(
            hop(&plan, &live, 0, Side::Right, (1919, 819), false),
            Hop::Client {
                slot: 1,
                v: (0, 719)
            }
        );
        assert_eq!(
            hop(&plan, &live, 0, Side::Right, (1919, 820), false),
            Hop::Stay
        );
    }

    #[test]
    fn hops_up_and_down() {
        // A below the server, B below A, proportional.
        let plan = Plan::new(vec![
            at("a", None, Side::Bottom),
            at("b", Some("a"), Side::Bottom),
        ])
        .unwrap();
        let live = vec![present(1, FHD), present(2, SMALL)];
        assert_eq!(
            hop(&plan, &live, 0, Side::Bottom, (960, 1079), false),
            Hop::Client {
                slot: 1,
                v: (640, 0)
            }
        );
        assert_eq!(
            hop(&plan, &live, 1, Side::Top, (640, 0), false),
            Hop::Client {
                slot: 0,
                v: (960, 1079)
            }
        );
        assert_eq!(
            hop(&plan, &live, 0, Side::Top, (960, 0), false),
            Hop::Server
        );
        assert_eq!(
            hop(&plan, &live, 1, Side::Bottom, (5, 719), false),
            Hop::Stay
        );
    }

    #[test]
    fn missing_screens_are_passed_over() {
        let (plan, mut live) = row();
        live[1] = None;
        assert_eq!(
            hop(&plan, &live, 0, Side::Right, (1919, 500), false),
            Hop::Stay
        );
        let (plan, mut live) = row();
        live[0] = None;
        // B's way back leads through A, which is gone: home to the server.
        assert_eq!(
            hop(&plan, &live, 1, Side::Left, (0, 10), false),
            Hop::Server
        );
    }

    #[test]
    fn probe_finds_each_client_next_to_the_server() {
        let mon = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let plan = Plan::new(vec![
            at("r", None, Side::Right),
            at("l", None, Side::Left),
            Placement {
                server_monitor: Some(3),
                ..at("t", None, Side::Top)
            },
        ])
        .unwrap();
        let roots = plan.roots();
        let mut looked = 0;
        let hits = probe(&roots, (1919, 40), mon, &[mon], || {
            looked += 1;
            Some(mon)
        });
        assert_eq!(
            hits,
            [Entry {
                slot: 0,
                side: Side::Right,
                at: (1919, 40),
                border: Border {
                    monitor: mon,
                    desk: mon
                }
            }]
        );
        assert_eq!(looked, 1);
        let hits = probe(&roots, (0, 40), mon, &[mon], || Some(mon));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].slot, 1);
        // Monitor 3 does not exist: the top border leads nowhere.
        assert!(probe(&roots, (40, 0), mon, &[mon], || Some(mon)).is_empty());
        assert!(probe(&roots, (500, 500), mon, &[mon], || Some(mon)).is_empty());
    }

    #[test]
    fn live_counts_changes() {
        let live = Live::new(2);
        let g = live.generation();
        live.set(1, present(7, FHD));
        assert_ne!(live.generation(), g);
        assert_eq!(live.read(), vec![None, present(7, FHD)]);
        live.set(5, None);
        assert_eq!(live.read().len(), 2);
    }

    fn mon(x: i32, y: i32, w: u32, h: u32) -> proto::Monitor {
        proto::Monitor { x, y, w, h }
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    /// A 2560x1440 monitor with a 1512x982 one right of it, bottoms lined up.
    fn desk() -> [proto::Monitor; 2] {
        [mon(0, 0, 2560, 1440), mon(2560, 458, 1512, 982)]
    }

    #[test]
    fn monitors_side_by_side_are_cut_between_them() {
        let want = [
            Piece {
                area: rect(0, 0, 2560, 1440),
                door: Side::Right,
            },
            Piece {
                area: rect(2560, 458, 4072, 1440),
                door: Side::Left,
            },
        ];
        assert_eq!(cut(Side::Left, 1, &desk()), Some(want));
        assert_eq!(cut(Side::Right, 1, &desk()), Some(want));
        // In any order, and no second place.
        let [a, b] = desk();
        assert_eq!(cut(Side::Right, 1, &[b, a]), Some(want));
        assert_eq!(cut(Side::Right, 2, &desk()), None);
        assert_eq!(cut(Side::Right, 0, &desk()), None);
        // For top or bottom they would be cut down: they are side by side.
        assert_eq!(cut(Side::Top, 1, &desk()), None);
        // One monitor, none, or one overlapping both.
        assert_eq!(cut(Side::Right, 1, &desk()[..1]), None);
        assert_eq!(cut(Side::Right, 1, &[]), None);
        let across = mon(1000, 1440, 3000, 100);
        assert_eq!(cut(Side::Right, 1, &[a, b, across]), None);
        // Monitors without an area do not count.
        assert_eq!(cut(Side::Right, 1, &[a, mon(5000, 0, 0, 0), b]), Some(want));
    }

    #[test]
    fn monitors_are_cut_at_the_place_asked_for() {
        // Two stacked on the left, a gap, then two in a row.
        let list = [
            mon(0, 0, 1920, 1080),
            mon(0, 1080, 1280, 1024),
            mon(2000, 0, 1920, 1080),
            mon(3920, 0, 1920, 1080),
        ];
        assert_eq!(
            cut(Side::Left, 1, &list),
            Some([
                Piece {
                    area: rect(0, 0, 1920, 2104),
                    door: Side::Right
                },
                Piece {
                    area: rect(2000, 0, 5840, 1080),
                    door: Side::Left
                },
            ])
        );
        assert_eq!(
            cut(Side::Left, 2, &list),
            Some([
                Piece {
                    area: rect(0, 0, 3920, 2104),
                    door: Side::Right
                },
                Piece {
                    area: rect(3920, 0, 5840, 1080),
                    door: Side::Left
                },
            ])
        );
        assert_eq!(cut(Side::Left, 3, &list), None);
        // Top or bottom: cut down, between the rows.
        assert_eq!(
            cut(Side::Bottom, 1, &list),
            Some([
                Piece {
                    area: rect(0, 0, 5840, 1080),
                    door: Side::Bottom
                },
                Piece {
                    area: rect(0, 1080, 1280, 2104),
                    door: Side::Top
                },
            ])
        );
    }

    #[test]
    fn the_exits_are_the_monitor_sides_at_the_cut() {
        assert_eq!(
            split_exits(Side::Left, 1, &desk()),
            [(0, Side::Right), (1, Side::Left)]
        );
        let list = [
            mon(0, 0, 1920, 1080),
            mon(0, 1080, 1280, 1024),
            mon(2000, 0, 1920, 1080),
            mon(3920, 0, 1920, 1080),
        ];
        // The narrow monitor under the first does not reach the cut.
        assert_eq!(
            split_exits(Side::Right, 1, &list),
            [(0, Side::Right), (2, Side::Left)]
        );
        assert_eq!(
            split_exits(Side::Right, 2, &list),
            [(2, Side::Right), (3, Side::Left)]
        );
        assert_eq!(
            split_exits(Side::Top, 1, &list),
            [
                (0, Side::Bottom),
                (1, Side::Top),
                (2, Side::Bottom),
                (3, Side::Bottom)
            ]
        );
        assert!(split_exits(Side::Right, 1, &desk()[..1]).is_empty());
        assert!(split_exits(Side::Right, 3, &list).is_empty());
    }

    #[test]
    fn the_piece_of_a_position_is_by_the_side_of_the_cut() {
        let pieces = cut(Side::Left, 1, &desk()).unwrap();
        assert_eq!(piece_on(&pieces, Side::Left), pieces[0]);
        assert_eq!(piece_on(&pieces, Side::Right), pieces[1]);
        assert_eq!(piece_at(&pieces, (2559, 10)), (pieces[0], (2559, 10)));
        // Above the laptop: moved down onto it.
        assert_eq!(piece_at(&pieces, (3000, 10)), (pieces[1], (3000, 458)));
    }

    #[test]
    fn a_split_client_is_next_to_both_sides_of_the_server() {
        let plan = Plan::new(vec![
            Placement {
                split: Some(1),
                ..at("mac", Some("server"), Side::Left)
            },
            at("pc", Some("mac"), Side::Top),
        ])
        .unwrap();
        assert_eq!(
            plan.roots(),
            [
                Root {
                    slot: 0,
                    side: Side::Left,
                    server_monitor: None
                },
                Root {
                    slot: 0,
                    side: Side::Right,
                    server_monitor: None
                }
            ]
        );
        assert_eq!(
            plan.placements()[0].config_lines(),
            [
                ("client.mac.of".to_string(), "server".to_string()),
                ("client.mac.side".to_string(), "left".to_string()),
                ("client.mac.split".to_string(), "1".to_string()),
            ]
        );
        assert_eq!(
            Placement {
                split: Some(2),
                ..Placement::unnamed(Side::Top)
            }
            .config_lines(),
            [
                ("side".to_string(), "top".to_string()),
                ("split".to_string(), "2".to_string()),
            ]
        );
        assert_eq!(
            Plan::new(vec![
                at("mac", None, Side::Left),
                Placement {
                    split: Some(1),
                    ..at("pc", Some("mac"), Side::Top)
                },
            ])
            .map_err(|e| e.to_string()),
            Err("client pc: split is only for a client next to the server".into())
        );
        // Without split, one way in, as before.
        let plan = Plan::new(vec![at("mac", None, Side::Left)]).unwrap();
        assert_eq!(plan.roots().len(), 1);
    }

    #[test]
    fn the_outer_borders_of_a_cut_client_lead_only_to_its_clients() {
        let plan = Plan::new(vec![
            Placement {
                split: Some(1),
                ..at("mac", None, Side::Left)
            },
            at("pc", Some("mac"), Side::Top),
        ])
        .unwrap();
        let live = vec![present(1, Size { w: 4072, h: 1440 }), present(2, FHD)];
        // Its right border is the way back when whole, nowhere when cut.
        assert_eq!(
            hop(&plan, &live, 0, Side::Right, (4071, 900), false),
            Hop::Server
        );
        assert_eq!(
            hop(&plan, &live, 0, Side::Right, (4071, 900), true),
            Hop::Stay
        );
        assert!(matches!(
            hop(&plan, &live, 0, Side::Top, (100, 0), true),
            Hop::Client { slot: 1, .. }
        ));
    }
}
