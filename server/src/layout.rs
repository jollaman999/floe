//! Where each client screen sits, next to the server screen or next to another
//! client screen, and which clients are connected while the server runs.
//!
//! The placements form a tree with the server at the root: each client names
//! the screen it is next to (`of`, the server when not given) and the side of
//! that screen it is on. The cursor moves along the tree: from the server to a
//! client next to it, from a client to the screens next to it.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::Side;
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
    /// single-client keys `side`, `align`, `offset`, `server_monitor` for the
    /// unnamed client, `client.NAME.of`, `client.NAME.side`, ... for the others.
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

    /// Clients next to the server, in the order they are placed.
    pub fn roots(&self) -> Vec<Root> {
        (0..self.len())
            .filter(|&i| self.parent[i].is_none())
            .map(|i| Root {
                slot: i,
                side: self.placements[i].side,
                server_monitor: self.placements[i].server_monitor,
            })
            .collect()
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
        self.list[..self.len()].iter().copied().find(|m| {
            let (x, y) = (i64::from(x), i64::from(y));
            let (mx, my) = (i64::from(m.x), i64::from(m.y));
            x >= mx && y >= my && x < mx + i64::from(m.w) && y < my + i64::from(m.h)
        })
    }
}

/// Which placements have a connected client, shared between the session
/// threads and the input capture.
pub struct Live {
    generation: AtomicU64,
    slots: Mutex<Vec<Option<Present>>>,
    /// The last sessions that took over from an older session of the same
    /// client (older id, newer id), newest last.
    successors: Mutex<Vec<(u64, u64)>>,
}

/// How many takeovers [`Live`] remembers.
const SUCCESSORS_KEPT: usize = 8;

impl Live {
    pub fn new(slots: usize) -> Live {
        Live {
            generation: AtomicU64::new(0),
            slots: Mutex::new(vec![None; slots]),
            successors: Mutex::new(Vec::new()),
        }
    }

    /// Puts `present` in `slot` in place of session `from` of the same
    /// client, which connected again or whose other connection has the
    /// turn now: the cursor on `from` goes over to it (see
    /// [`Live::succeeds`]).
    pub fn hand_over(&self, slot: usize, from: u64, present: Present) {
        {
            let mut s = lock(&self.successors);
            if s.len() == SUCCESSORS_KEPT {
                s.remove(0);
            }
            s.push((from, present.id));
        }
        self.set(slot, Some(present));
    }

    /// Whether session `to` took over from session `from`, directly or
    /// through sessions in between.
    pub fn succeeds(&self, from: u64, to: u64) -> bool {
        let s = lock(&self.successors);
        let mut at = from;
        for _ in 0..SUCCESSORS_KEPT {
            match s.iter().rev().find(|(old, _)| *old == at) {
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
        lock(&self.slots).clone()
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
/// server that way.
pub fn hop(plan: &Plan, live: &[Option<Present>], from: usize, side: Side, at: (i32, i32)) -> Hop {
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
    if p.side.opposite() != side {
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
            hop(&plan, &live, 0, Side::Right, (1919, 500)),
            Hop::Client {
                slot: 1,
                v: (0, 400)
            }
        );
        // B's left border, row 400: back to A row 500 on A's right border.
        assert_eq!(
            hop(&plan, &live, 1, Side::Left, (0, 400)),
            Hop::Client {
                slot: 0,
                v: (1919, 500)
            }
        );
        // A's left border: the server.
        assert_eq!(hop(&plan, &live, 0, Side::Left, (0, 10)), Hop::Server);
        // Nothing above, below or right of B, nothing above A.
        assert_eq!(hop(&plan, &live, 1, Side::Right, (1279, 0)), Hop::Stay);
        assert_eq!(hop(&plan, &live, 1, Side::Top, (5, 0)), Hop::Stay);
        assert_eq!(hop(&plan, &live, 0, Side::Top, (5, 0)), Hop::Stay);
    }

    #[test]
    fn rows_without_a_screen_next_to_them_do_not_cross() {
        let (plan, live) = row();
        // A rows 0..100 and 820.. have no B next to them.
        assert_eq!(hop(&plan, &live, 0, Side::Right, (1919, 99)), Hop::Stay);
        assert_eq!(
            hop(&plan, &live, 0, Side::Right, (1919, 100)),
            Hop::Client { slot: 1, v: (0, 0) }
        );
        assert_eq!(
            hop(&plan, &live, 0, Side::Right, (1919, 819)),
            Hop::Client {
                slot: 1,
                v: (0, 719)
            }
        );
        assert_eq!(hop(&plan, &live, 0, Side::Right, (1919, 820)), Hop::Stay);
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
            hop(&plan, &live, 0, Side::Bottom, (960, 1079)),
            Hop::Client {
                slot: 1,
                v: (640, 0)
            }
        );
        assert_eq!(
            hop(&plan, &live, 1, Side::Top, (640, 0)),
            Hop::Client {
                slot: 0,
                v: (960, 1079)
            }
        );
        assert_eq!(hop(&plan, &live, 0, Side::Top, (960, 0)), Hop::Server);
        assert_eq!(hop(&plan, &live, 1, Side::Bottom, (5, 719)), Hop::Stay);
    }

    #[test]
    fn missing_screens_are_passed_over() {
        let (plan, mut live) = row();
        live[1] = None;
        assert_eq!(hop(&plan, &live, 0, Side::Right, (1919, 500)), Hop::Stay);
        let (plan, mut live) = row();
        live[0] = None;
        // B's way back leads through A, which is gone: home to the server.
        assert_eq!(hop(&plan, &live, 1, Side::Left, (0, 10)), Hop::Server);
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
}
