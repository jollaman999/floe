//! Where the client screens go next to the server's monitors and next to each
//! other, as the settings window shows them (like Synergy's screen grid). Only
//! geometry in server pixels, so dragging the boxes around is tested without a
//! window.
//!
//! Each client screen is attached to an edge of something: the server (`of` is
//! [`Of::Server`]) or another client screen. The numbers follow what the server
//! does with them: `side` is the edge of that thing the client is behind,
//! `server_monitor` the server monitor whose edge it is (none = the edge of the
//! whole desktop; only for the server), and `offset` moves the client along
//! that edge from where `align` puts it, positive = down / right. `split`
//! puts the server between the client's monitors (see
//! `server::layout::Placement::split`): the client is drawn as two parts,
//! one on each side.
//!
//! A client's real size is known only from its monitors as the running
//! server last saw them ([`Shapes`]); a client without them is drawn the
//! size of the server monitor it is next to, a split one as that cut in
//! half.

use clip::files::list::composed;
use server::{Align, Side};

use crate::config;

/// Rectangle in server pixels; `right` and `bottom` are exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const fn new(left: i32, top: i32, w: i32, h: i32) -> Rect {
        Rect {
            left,
            top,
            right: left + w,
            bottom: top + h,
        }
    }

    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub fn union(self, o: Rect) -> Rect {
        Rect {
            left: self.left.min(o.left),
            top: self.top.min(o.top),
            right: self.right.max(o.right),
            bottom: self.bottom.max(o.bottom),
        }
    }

    fn center(&self) -> (i64, i64) {
        (
            (i64::from(self.left) + i64::from(self.right)) / 2,
            (i64::from(self.top) + i64::from(self.bottom)) / 2,
        )
    }

    /// Start and length along an edge on `side`.
    fn span(&self, side: Side) -> (i32, i32) {
        match side {
            Side::Left | Side::Right => (self.top, self.height()),
            Side::Top | Side::Bottom => (self.left, self.width()),
        }
    }
}

/// The monitor size assumed when none is known.
pub const FALLBACK_MONITOR: Rect = Rect::new(0, 0, 1920, 1080);

/// Where the client screen is: the settings the layout box edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub side: Side,
    pub align: Align,
    pub offset: i32,
    pub server_monitor: Option<usize>,
    /// The place the client's monitors are cut at, from 1; only next to
    /// the server.
    pub split: Option<u8>,
}

impl Default for Placement {
    fn default() -> Self {
        Placement {
            side: Side::Right,
            align: Align::Proportional,
            offset: 0,
            server_monitor: None,
            split: None,
        }
    }
}

pub const SIDES: [Side; 4] = [Side::Left, Side::Right, Side::Top, Side::Bottom];

/// Bounding box of all monitors (the virtual screen).
pub fn desk(monitors: &[Rect]) -> Rect {
    monitors
        .iter()
        .copied()
        .reduce(Rect::union)
        .unwrap_or(FALLBACK_MONITOR)
}

/// What a client screen is attached to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Of {
    Server,
    /// The client screen of this name.
    Client(String),
}

/// A client screen of the layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub name: String,
    pub of: Of,
    pub placement: Placement,
}

/// The rectangle the client is laid against: the chosen monitor, or the whole
/// desktop when none is chosen or the chosen one does not exist here.
pub fn target(monitors: &[Rect], server_monitor: Option<usize>) -> Rect {
    server_monitor
        .and_then(|n| monitors.get(n))
        .copied()
        .unwrap_or_else(|| desk(monitors))
}

/// Size a client box is drawn with: a client's real size is only known once it
/// connects, so it is taken to be that of the server monitor it is attached
/// to (the first monitor otherwise).
pub fn client_size(monitors: &[Rect], server_monitor: Option<usize>) -> (i32, i32) {
    let m = server_monitor
        .and_then(|n| monitors.get(n))
        .or(monitors.first())
        .copied()
        .unwrap_or(FALLBACK_MONITOR);
    (m.width().max(1), m.height().max(1))
}

/// Each client's monitors as the running server last saw them, by name, in
/// the client's pixels.
pub type Shapes = [(String, Vec<proto::Monitor>)];

/// The monitors with an area that the client of screen `i` listed: the
/// client of its name, or for the only screen, kept in the single-client
/// keys that any client takes, the only client known.
pub fn shape_of<'a>(
    screens: &[Screen],
    i: usize,
    shapes: &'a Shapes,
) -> Option<&'a [proto::Monitor]> {
    let s = screens.get(i)?;
    let list = match shapes.iter().find(|(n, _)| same_name(n, &s.name)) {
        Some((_, list)) => list,
        None if screens.len() == 1
            && s.of == Of::Server
            && s.name == crate::layout_conf::DEFAULT_NAME
            && shapes.len() == 1 =>
        {
            &shapes[0].1
        }
        None => return None,
    };
    let any = list.iter().any(|m| m.w > 0 && m.h > 0);
    any.then_some(list.as_slice())
}

/// The box around `monitors` (those with an area), in the client's pixels.
pub fn bounds(monitors: &[proto::Monitor]) -> Option<Rect> {
    monitors
        .iter()
        .filter(|m| m.w > 0 && m.h > 0)
        .map(|m| {
            let w = i32::try_from(m.w).unwrap_or(i32::MAX);
            let h = i32::try_from(m.h).unwrap_or(i32::MAX);
            Rect {
                left: m.x,
                top: m.y,
                right: m.x.saturating_add(w),
                bottom: m.y.saturating_add(h),
            }
        })
        .reduce(Rect::union)
}

/// The size a part of a client `(w, h)` in its own pixels is drawn with
/// against an edge on `side` that is `len` long: as it is for the 1:1
/// alignments, scaled to the length of the edge for proportional.
fn shaped_size(side: Side, align: Align, len: i32, (w, h): (i32, i32)) -> (i32, i32) {
    let (w, h) = (w.max(1), h.max(1));
    if align != Align::Proportional {
        return (w, h);
    }
    let scaled = |a: i32, b: i32| (i64::from(a) * i64::from(len) / i64::from(b)).max(1) as i32;
    match side {
        Side::Left | Side::Right => (scaled(w, h), len),
        Side::Top | Side::Bottom => (len, scaled(h, w)),
    }
}

/// One box a client screen is drawn as: the whole screen, or a part of a
/// split one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    /// Where it is drawn, in server pixels.
    pub rect: Rect,
    /// The side of what it hangs off it is on.
    pub side: Side,
    /// What of the client's screen it shows, in the client's pixels; `None`
    /// when the client's monitors are not known.
    pub area: Option<Rect>,
}

/// The sides of the server the two parts of a client on `side` split are on:
/// before the cut, after it.
pub fn split_sides(side: Side) -> [Side; 2] {
    match side {
        Side::Left | Side::Right => [Side::Left, Side::Right],
        Side::Top | Side::Bottom => [Side::Top, Side::Bottom],
    }
}

/// The parts of a screen placed by `p` against `t`, drawn `fallback` big
/// when its monitors `shape` are not known; split only when `to_server`.
/// One that cannot be cut where `split` says is drawn whole on its side, as
/// the server takes it; one without known monitors is cut in half.
fn parts_against(
    t: Rect,
    fallback: (i32, i32),
    p: Placement,
    shape: Option<&[proto::Monitor]>,
    to_server: bool,
) -> Vec<Part> {
    let bb = shape.and_then(bounds);
    let one = |side: Side, size: (i32, i32), area: Option<Rect>| {
        let size = match area {
            Some(a) => shaped_size(side, p.align, t.span(side).1, (a.width(), a.height())),
            None => size,
        };
        Part {
            rect: place_against(t, size, Placement { side, ..p }),
            side,
            area,
        }
    };
    if let (Some(n), true) = (p.split, to_server) {
        let sides = split_sides(p.side);
        match shape {
            Some(list) => {
                if let Some(pieces) = server::layout::cut(p.side, n, list) {
                    return (0..2)
                        .map(|k| {
                            let a = pieces[k].area;
                            let area = Rect {
                                left: a.left,
                                top: a.top,
                                right: a.right,
                                bottom: a.bottom,
                            };
                            one(sides[k], fallback, Some(area))
                        })
                        .collect();
                }
            }
            None => {
                let (w, h) = fallback;
                let half = match p.side {
                    Side::Left | Side::Right => ((w / 2).max(1), h),
                    Side::Top | Side::Bottom => (w, (h / 2).max(1)),
                };
                return sides.iter().map(|&side| one(side, half, None)).collect();
            }
        }
    }
    vec![one(p.side, fallback, bb)]
}

/// Length of a `(w, h)` client along an edge on `side`.
fn along_len(side: Side, (w, h): (i32, i32)) -> i32 {
    match side {
        Side::Left | Side::Right => h,
        Side::Top | Side::Bottom => w,
    }
}

/// Where the client's start (top, or left for top / bottom) lies along the
/// edge `start..start + len` for `align` with no offset, `c` its length.
/// The same rule as the server's 1:1 alignments.
fn base(align: Align, start: i32, len: i32, c: i32) -> i32 {
    match align {
        Align::Top | Align::Proportional => start,
        Align::Center => start + (len - c).div_euclid(2),
        Align::Bottom => start + len - c,
    }
}

/// The box of a `size` client placed by `p` against `t`. With
/// `Align::Proportional` the whole edge maps onto the whole client, so the box
/// is drawn as long as the edge.
pub fn place_against(t: Rect, size: (i32, i32), p: Placement) -> Rect {
    let (start, len) = t.span(p.side);
    let (a, c) = match p.align {
        Align::Proportional => (start, len),
        align => {
            let c = along_len(p.side, size);
            (base(align, start, len, c) + p.offset, c)
        }
    };
    let (w, h) = size;
    match p.side {
        Side::Right => Rect::new(t.right, a, w, c),
        Side::Left => Rect::new(t.left - w, a, w, c),
        Side::Bottom => Rect::new(a, t.bottom, c, h),
        Side::Top => Rect::new(a, t.top - h, c, h),
    }
}

/// The box of a client attached to the server by `p`.
pub fn client_rect(monitors: &[Rect], p: Placement) -> Rect {
    place_against(
        target(monitors, p.server_monitor),
        client_size(monitors, p.server_monitor),
        p,
    )
}

/// Whether `a` and `b` name the same screen: as the server tells client
/// names apart, ASCII case aside.
pub fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The screen called `name`, by [`same_name`].
pub fn index_of(screens: &[Screen], name: &str) -> Option<usize> {
    screens.iter().position(|s| same_name(&s.name, name))
}

/// Whether `s` is laid against the screen called `name`.
fn laid_against(s: &Screen, name: &str) -> bool {
    matches!(&s.of, Of::Client(n) if same_name(n, name))
}

/// What screen `i` is laid against and the size it is drawn with, once the
/// box of what it hangs off is in `rects`.
fn anchor(
    monitors: &[Rect],
    screens: &[Screen],
    rects: &[Option<Rect>],
    i: usize,
) -> Option<(Rect, (i32, i32))> {
    let s = &screens[i];
    match &s.of {
        Of::Server => Some((
            target(monitors, s.placement.server_monitor),
            client_size(monitors, s.placement.server_monitor),
        )),
        Of::Client(name) => {
            let k = index_of(screens, name).filter(|k| *k != i)?;
            Some(((*rects.get(k)?)?, client_size(monitors, None)))
        }
    }
}

/// The box of every screen, `None` for one that hangs off a screen that does
/// not exist or, through others, off itself. A split screen's box is its
/// part on its `side`, which the screens next to it hang off.
pub fn screen_rects(monitors: &[Rect], screens: &[Screen], shapes: &Shapes) -> Vec<Option<Rect>> {
    screen_parts(monitors, screens, shapes)
        .iter()
        .zip(screens)
        .map(|(parts, s)| main_part(parts, s.placement.side).map(|p| p.rect))
        .collect()
}

/// The part of `parts` on `side`, else the first.
fn main_part(parts: &[Part], side: Side) -> Option<Part> {
    parts
        .iter()
        .find(|p| p.side == side)
        .or(parts.first())
        .copied()
}

/// The parts every screen is drawn as (see [`Part`]), none for one that
/// hangs off a screen that does not exist or, through others, off itself.
pub fn screen_parts(monitors: &[Rect], screens: &[Screen], shapes: &Shapes) -> Vec<Vec<Part>> {
    let mut rects: Vec<Option<Rect>> = vec![None; screens.len()];
    let mut parts: Vec<Vec<Part>> = vec![Vec::new(); screens.len()];
    for _ in 0..screens.len() {
        let mut changed = false;
        for i in 0..screens.len() {
            if rects[i].is_some() {
                continue;
            }
            if let Some((t, size)) = anchor(monitors, screens, &rects, i) {
                let s = &screens[i];
                let shape = shape_of(screens, i, shapes);
                parts[i] = parts_against(t, size, s.placement, shape, s.of == Of::Server);
                rects[i] = main_part(&parts[i], s.placement.side).map(|p| p.rect);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    parts
}

/// The places a client with the monitors `shape` can be cut at for a
/// `side` (left or right: across, top or bottom: down), from 1, as the
/// monitors on each side of each: all those before the cut and all those
/// after it (numbers in the client's list).
pub fn cut_places(shape: &[proto::Monitor], side: Side) -> Vec<(Vec<usize>, Vec<usize>)> {
    let mut out = Vec::new();
    for n in 1..=crate::config::SPLIT_MAX {
        let Some([before, after]) = server::layout::cut(side, n, shape) else {
            break;
        };
        // Nothing of one piece lies within the other along the cut's way.
        let of = |piece: server::layout::Piece| {
            let inside = |m: &proto::Monitor| {
                bounds(std::slice::from_ref(m)).is_some_and(|r| {
                    r.left >= piece.area.left
                        && r.top >= piece.area.top
                        && r.right <= piece.area.right
                        && r.bottom <= piece.area.bottom
                })
            };
            (0..shape.len()).filter(|&k| inside(&shape[k])).collect()
        };
        out.push((of(before), of(after)));
    }
    out
}

/// True when screen `i` is `k` or hangs off `k`, directly or through others:
/// moving `k` moves it too.
pub fn hangs_off(screens: &[Screen], i: usize, k: usize) -> bool {
    let mut cur = i;
    for _ in 0..=screens.len() {
        if cur == k {
            return true;
        }
        match screens.get(cur).map(|s| &s.of) {
            Some(Of::Client(name)) => match index_of(screens, name) {
                Some(next) => cur = next,
                None => return false,
            },
            _ => return false,
        }
    }
    false
}

/// True when no other monitor lies beyond the `side` edge of monitor `i`, next
/// to it: the cursor leaving there goes nowhere on the server, so the client
/// can be put there.
pub fn open_side(monitors: &[Rect], i: usize, side: Side) -> bool {
    i < monitors.len() && beyond(monitors, i, side).is_none()
}

/// The first monitor that lies beyond the `side` edge of monitor `i`, next
/// to it (see [`open_side`]).
pub fn beyond(monitors: &[Rect], i: usize, side: Side) -> Option<usize> {
    let m = monitors.get(i)?;
    monitors.iter().enumerate().position(|(j, o)| {
        if j == i {
            return false;
        }
        let beside_v = o.top < m.bottom && o.bottom > m.top;
        let beside_h = o.left < m.right && o.right > m.left;
        match side {
            Side::Right => o.left >= m.right && beside_v,
            Side::Left => o.right <= m.left && beside_v,
            Side::Bottom => o.top >= m.bottom && beside_h,
            Side::Top => o.bottom <= m.top && beside_h,
        }
    })
}

/// Whether `a` and `b` share any pixel.
pub fn overlaps(a: Rect, b: Rect) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

/// `offset` as dragged, tidied: within a fortieth of the edge it becomes 0, so
/// lining the ends or middles up is easy, else it is rounded to 10 pixels.
pub fn tidy_offset(offset: i32, edge_len: i32) -> i32 {
    if i64::from(offset).abs() * 40 < i64::from(edge_len) {
        return 0;
    }
    (f64::from(offset) / 10.0).round() as i32 * 10
}

/// The offset that puts a `size` client with its middle at `center` (along the
/// edge) against `t`, tidied, and kept overlapping the edge by a pixel.
fn offset_for(t: Rect, size: (i32, i32), side: Side, align: Align, center: i64) -> i32 {
    if align == Align::Proportional {
        return 0;
    }
    let (start, len) = t.span(side);
    let c = along_len(side, size);
    let b = base(align, start, len, c);
    // An edge of no length (a monitor that says it has no size) still takes
    // the client at its start.
    let (lo, hi) = (start - c + 1, (start + len - 1).max(start - c + 1));
    let a = (center - i64::from(c) / 2).clamp(i64::from(lo), i64::from(hi)) as i32;
    tidy_offset(a - b, len).clamp(lo - b, hi - b)
}

/// Where screen `moving` goes when its box is dropped at `dropped` (server
/// pixels), keeping `align` and, next to the server, `split`: the closest
/// edge it may be attached to. The edges
/// are the open sides of every server monitor (the whole desktop's with one
/// monitor) and the sides of every other client screen that does not hang off
/// `moving`. A place where the box would cover a monitor or another box is only
/// taken when there is no other.
pub fn snap(
    monitors: &[Rect],
    screens: &[Screen],
    moving: usize,
    dropped: Rect,
    align: Align,
    shapes: &Shapes,
) -> (Of, Placement) {
    let rects = screen_rects(monitors, screens, shapes);
    let shape = shape_of(screens, moving, shapes).and_then(bounds);
    let split = screens.get(moving).and_then(|s| s.placement.split);
    let mut anchors: Vec<(Of, Option<usize>, Rect, (i32, i32))> = Vec::new();
    if monitors.len() > 1 {
        for i in 0..monitors.len() {
            anchors.push((
                Of::Server,
                Some(i),
                monitors[i],
                client_size(monitors, Some(i)),
            ));
        }
    } else {
        anchors.push((
            Of::Server,
            None,
            desk(monitors),
            client_size(monitors, None),
        ));
    }
    let free = |k: usize| k != moving && !hangs_off(screens, k, moving);
    for (k, r) in rects.iter().enumerate() {
        if let Some(r) = r
            && free(k)
        {
            let of = Of::Client(screens[k].name.clone());
            anchors.push((of, None, *r, client_size(monitors, None)));
        }
    }
    let obstacles: Vec<Rect> = monitors
        .iter()
        .copied()
        .chain(
            rects
                .iter()
                .enumerate()
                .filter(|(k, _)| free(*k))
                .filter_map(|(_, r)| *r),
        )
        .collect();
    let (cx, cy) = dropped.center();
    let mut best: Option<((bool, i64), Of, Placement)> = None;
    for (of, server_monitor, t, size) in &anchors {
        for side in SIDES {
            if let Some(i) = server_monitor
                && !open_side(monitors, *i, side)
            {
                continue;
            }
            let center = match side {
                Side::Left | Side::Right => cy,
                Side::Top | Side::Bottom => cx,
            };
            let size = &match shape {
                Some(a) => shaped_size(side, align, t.span(side).1, (a.width(), a.height())),
                None => *size,
            };
            let p = Placement {
                side,
                align,
                offset: offset_for(*t, *size, side, align, center),
                server_monitor: *server_monitor,
                split: match of {
                    Of::Server => split,
                    Of::Client(_) => None,
                },
            };
            let placed = place_against(*t, *size, p);
            let (px, py) = placed.center();
            let covers = obstacles.iter().any(|o| overlaps(placed, *o));
            let score = (covers, (px - cx).pow(2) + (py - cy).pow(2));
            if best.as_ref().is_none_or(|(b, _, _)| score < *b) {
                best = Some((score, of.clone(), p));
            }
        }
    }
    best.map(|(_, of, p)| (of, p))
        .unwrap_or((Of::Server, Placement::default()))
}

/// Screen `i`'s placement with `align` changed, keeping its box where it is
/// drawn when the new alignment can (offset recomputed); proportional has no
/// offset.
pub fn with_align(
    monitors: &[Rect],
    screens: &[Screen],
    i: usize,
    align: Align,
    shapes: &Shapes,
) -> Placement {
    let p = screens[i].placement;
    let mut out = Placement { align, ..p };
    if align == Align::Proportional || p.align == Align::Proportional {
        out.offset = 0;
        return out;
    }
    let rects = screen_rects(monitors, screens, shapes);
    let Some((t, size)) = anchor(monitors, screens, &rects, i) else {
        return out;
    };
    let size = match shape_of(screens, i, shapes).and_then(bounds) {
        Some(a) => (a.width(), a.height()),
        None => size,
    };
    let (start, len) = t.span(p.side);
    let c = along_len(p.side, size);
    out.offset = base(p.align, start, len, c) + p.offset - base(align, start, len, c);
    out
}

/// `p` (attached to the server) moved to `server_monitor`: the side is kept
/// when it is open on that monitor, else the first open one is taken, and the
/// offset starts again from 0.
pub fn on_monitor(monitors: &[Rect], p: Placement, server_monitor: Option<usize>) -> Placement {
    let side = match server_monitor {
        Some(n) if n < monitors.len() && !open_side(monitors, n, p.side) => SIDES
            .into_iter()
            .find(|s| open_side(monitors, n, *s))
            .unwrap_or(p.side),
        _ => p.side,
    };
    Placement {
        side,
        offset: 0,
        server_monitor,
        ..p
    }
}

/// Why a name cannot name a screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameError {
    /// Nothing but spaces.
    Empty,
    /// Not made as the settings file takes a client name.
    Made(String),
    /// `server`, the server's own.
    Server(String),
    /// Another screen's name: `by`, the same as `name` ASCII case aside.
    Taken { name: String, by: String },
}

impl std::fmt::Display for NameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NameError::Empty => write!(f, "name is required"),
            NameError::Made(name) => write!(
                f,
                "name {name:?}: use up to {} letters, digits, -, _ or .",
                config::NAME_MAX
            ),
            NameError::Server(name) => write!(f, "name {name:?} is the server's"),
            NameError::Taken { name, by } if name == by => write!(f, "name {name:?} is taken"),
            NameError::Taken { name, by } => {
                write!(f, "name {name:?} is taken: {by:?} differs only in case")
            }
        }
    }
}

/// `name` trimmed and in NFC, if it can name a new screen: made as the settings window
/// takes a new client name ([`config::name_ok`]), not `server`, and not
/// taken by another screen ([`same_name`]).
pub fn check_name(screens: &[Screen], name: &str) -> Result<String, NameError> {
    check_name_beside(screens, None, name)
}

/// [`check_name`], with screen `own`'s name not counted as taken.
fn check_name_beside(
    screens: &[Screen],
    own: Option<usize>,
    name: &str,
) -> Result<String, NameError> {
    let name = &composed(name.trim());
    if name.is_empty() {
        return Err(NameError::Empty);
    }
    if !config::name_ok(name) {
        return Err(NameError::Made(name.to_string()));
    }
    if config::is_server_name(name) {
        return Err(NameError::Server(name.to_string()));
    }
    let taken = screens
        .iter()
        .enumerate()
        .find(|(k, s)| Some(*k) != own && same_name(&s.name, name));
    if let Some((_, s)) = taken {
        return Err(NameError::Taken {
            name: name.to_string(),
            by: s.name.clone(),
        });
    }
    Ok(name.to_string())
}

/// Renames screen `i` to `name`, checked as [`check_name`] does (its own
/// name aside), and the screens laid against it with it.
pub fn rename(screens: &mut [Screen], i: usize, name: &str) -> Result<(), NameError> {
    let Some(old) = screens.get(i).map(|s| s.name.clone()) else {
        return Ok(());
    };
    if name.trim() == old {
        return Ok(());
    }
    let name = check_name_beside(screens, Some(i), name)?;
    for s in screens.iter_mut() {
        if laid_against(s, &old) {
            s.of = Of::Client(name.clone());
        }
    }
    screens[i].name = name;
    Ok(())
}

/// Adds a screen called `name` at the first free place: an open side of the
/// server (right, left, top, bottom; the first monitor's sides first), else to
/// the right of the last screen.
pub fn add(monitors: &[Rect], screens: &mut Vec<Screen>, name: String) {
    let rects: Vec<Rect> = screen_rects(monitors, screens, &[])
        .into_iter()
        .flatten()
        .collect();
    let order = [Side::Right, Side::Left, Side::Top, Side::Bottom];
    let targets: Vec<Option<usize>> = if monitors.len() > 1 {
        (0..monitors.len()).map(Some).collect()
    } else {
        vec![None]
    };
    for server_monitor in targets {
        for side in order {
            if let Some(n) = server_monitor
                && !open_side(monitors, n, side)
            {
                continue;
            }
            let p = Placement {
                side,
                server_monitor,
                ..Placement::default()
            };
            let r = client_rect(monitors, p);
            if !rects.iter().any(|o| overlaps(r, *o)) {
                screens.push(Screen {
                    name,
                    of: Of::Server,
                    placement: p,
                });
                return;
            }
        }
    }
    let of = match screens.last() {
        Some(s) => Of::Client(s.name.clone()),
        None => Of::Server,
    };
    screens.push(Screen {
        name,
        of,
        placement: Placement::default(),
    });
}

/// Adds a screen called `name` next to the server where it comes closest
/// to `at` (server pixels): on an open side of server monitor `only`, or of
/// any of them (the whole desktop's with one monitor), where it covers no
/// monitor and no other screen; where it covers one only when every place
/// does.
pub fn add_near(
    monitors: &[Rect],
    screens: &mut Vec<Screen>,
    name: String,
    at: (i32, i32),
    only: Option<usize>,
    shapes: &Shapes,
) {
    let taken: Vec<Rect> = screen_parts(monitors, screens, shapes)
        .into_iter()
        .flatten()
        .map(|p| p.rect)
        .chain(monitors.iter().copied())
        .collect();
    let targets: Vec<Option<usize>> = match only {
        _ if monitors.len() < 2 => vec![None],
        Some(n) if n < monitors.len() => vec![Some(n)],
        _ => (0..monitors.len()).map(Some).collect(),
    };
    let (ax, ay) = (i64::from(at.0), i64::from(at.1));
    let mut best: Option<((bool, i64), Placement)> = None;
    for server_monitor in targets {
        for side in SIDES {
            if let Some(n) = server_monitor
                && !open_side(monitors, n, side)
            {
                continue;
            }
            let p = Placement {
                side,
                server_monitor,
                ..Placement::default()
            };
            let r = client_rect(monitors, p);
            let (cx, cy) = r.center();
            let covers = taken.iter().any(|o| overlaps(r, *o));
            let score = (covers, (cx - ax).pow(2) + (cy - ay).pow(2));
            if best.as_ref().is_none_or(|(b, _)| score < *b) {
                best = Some((score, p));
            }
        }
    }
    screens.push(Screen {
        name,
        of: Of::Server,
        placement: best.map_or_else(Placement::default, |(_, p)| p),
    });
}

/// Removes screen `i`. The first screen attached to it takes its place (what
/// it was attached to, and how), so nothing is left hanging off a missing
/// screen. The others attached to it lie against that one as they did against
/// it, on a side still free: all in its place, they would lie on each other.
pub fn remove(screens: &mut Vec<Screen>, i: usize) {
    if i >= screens.len() {
        return;
    }
    let gone = screens.remove(i);
    let Some(heir) = screens.iter().position(|s| laid_against(s, &gone.name)) else {
        return;
    };
    screens[heir].of = gone.of;
    screens[heir].placement = gone.placement;
    let name = screens[heir].name.clone();
    // The side that faces what the heir is attached to is not free either.
    let back = match gone.placement.side {
        Side::Left => Side::Right,
        Side::Right => Side::Left,
        Side::Top => Side::Bottom,
        Side::Bottom => Side::Top,
    };
    let mut taken: Vec<Side> = screens
        .iter()
        .filter(|s| laid_against(s, &name))
        .map(|s| s.placement.side)
        .chain([back])
        .collect();
    let (stay, turn): (Vec<usize>, Vec<usize>) = (0..screens.len())
        .filter(|k| laid_against(&screens[*k], &gone.name))
        .partition(|k| !taken.contains(&screens[*k].placement.side));
    taken.extend(stay.iter().map(|k| screens[*k].placement.side));
    for k in turn {
        if let Some(side) = SIDES.into_iter().find(|s| !taken.contains(s)) {
            taken.push(side);
            screens[k].placement = Placement {
                side,
                ..Placement::default()
            };
        }
    }
    for s in screens.iter_mut() {
        if laid_against(s, &gone.name) {
            s.of = Of::Client(name.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: [Rect; 1] = [Rect::new(0, 0, 1920, 1080)];
    /// A 2560x1440 monitor 0 with a 1920x1080 monitor 1 to its right, tops lined up.
    const TWO: [Rect; 2] = [Rect::new(0, 0, 2560, 1440), Rect::new(2560, 0, 1920, 1080)];

    fn place(side: Side, align: Align, offset: i32, server_monitor: Option<usize>) -> Placement {
        Placement {
            side,
            align,
            offset,
            server_monitor,
            split: None,
        }
    }

    /// One screen attached to the server by `p`.
    fn one(p: Placement) -> Vec<Screen> {
        vec![screen("a", Of::Server, p)]
    }

    fn screen(name: &str, of: Of, placement: Placement) -> Screen {
        Screen {
            name: name.into(),
            of,
            placement,
        }
    }

    /// `snap` for the only screen, which stays attached to the server.
    fn snap1(monitors: &[Rect], dropped: Rect, align: Align) -> Placement {
        let (of, p) = snap(monitors, &one(Placement::default()), 0, dropped, align, &[]);
        assert_eq!(of, Of::Server);
        p
    }

    fn with_align1(monitors: &[Rect], p: Placement, align: Align) -> Placement {
        with_align(monitors, &one(p), 0, align, &[])
    }

    fn of(name: &str) -> Of {
        Of::Client(name.into())
    }

    /// The box `p` draws, moved by (dx, dy).
    fn moved(monitors: &[Rect], p: Placement, dx: i32, dy: i32) -> Rect {
        let r = client_rect(monitors, p);
        Rect::new(r.left + dx, r.top + dy, r.width(), r.height())
    }

    #[test]
    fn a_monitor_of_no_size_still_takes_a_dropped_client() {
        let monitors = [Rect::new(0, 0, 1920, 1080), Rect::new(1920, 0, 1920, 0)];
        for align in [Align::Top, Align::Center, Align::Bottom] {
            let screens = one(place(Side::Right, align, 0, Some(1)));
            for dropped in [
                Rect::new(3840, 0, 1920, 1080),
                Rect::new(3840, -5000, 1920, 1080),
                Rect::new(1920, 4000, 1920, 1080),
            ] {
                let (_, p) = snap(&monitors, &screens, 0, dropped, align, &[]);
                let r = place_against(
                    target(&monitors, p.server_monitor),
                    client_size(&monitors, p.server_monitor),
                    p,
                );
                assert!(
                    r.width() > 0 && r.height() > 0,
                    "{align:?} {dropped:?} {r:?}"
                );
            }
            let off = offset_for(monitors[1], (1920, 1), Side::Right, align, 99_999);
            assert_eq!(base(align, 0, 0, 1) + off, 0, "{align:?}");
        }
    }

    #[test]
    fn the_client_box_sits_against_the_edge() {
        let p = |side, align, offset| client_rect(&ONE, place(side, align, offset, None));
        assert_eq!(
            p(Side::Right, Align::Top, 0),
            Rect::new(1920, 0, 1920, 1080)
        );
        assert_eq!(
            p(Side::Left, Align::Top, 200),
            Rect::new(-1920, 200, 1920, 1080)
        );
        assert_eq!(
            p(Side::Top, Align::Bottom, -30),
            Rect::new(-30, -1080, 1920, 1080)
        );
        assert_eq!(
            p(Side::Bottom, Align::Center, 5),
            Rect::new(5, 1080, 1920, 1080)
        );
        // Proportional spans the whole edge.
        assert_eq!(
            client_rect(&TWO, place(Side::Bottom, Align::Proportional, 99, None)),
            Rect::new(0, 1440, 4480, 1440)
        );
        // Attached to monitor 1, the box takes monitor 1's size.
        assert_eq!(
            client_rect(&TWO, place(Side::Right, Align::Center, 0, Some(1))),
            Rect::new(4480, 0, 1920, 1080)
        );
        // On the whole desktop the box has monitor 0's size, centred on the desktop edge.
        assert_eq!(
            client_rect(&TWO, place(Side::Top, Align::Center, 0, None)),
            Rect::new(960, -1440, 2560, 1440)
        );
    }

    #[test]
    fn offsets_follow_the_server_rule_for_a_smaller_client() {
        // A 1920x1080 client against a 2560x1440 monitor: centred is 180 down.
        let small = [Rect::new(0, 0, 2560, 1440), Rect::new(2560, 0, 1920, 1080)];
        // Attached to monitor 1 (1080 tall) the box is 1080 tall: centred at 0.
        let r = client_rect(&small, place(Side::Right, Align::Center, 0, Some(1)));
        assert_eq!((r.top, r.bottom), (0, 1080));
        // On the whole desktop (1440 tall) with a 2560x1440 box: centred at 0 too.
        let r = client_rect(&small, place(Side::Right, Align::Bottom, 0, None));
        assert_eq!((r.top, r.bottom), (0, 1440));
        assert_eq!(base(Align::Center, 0, 1440, 1080), 180);
        assert_eq!(base(Align::Bottom, 0, 1440, 1080), 360);
        assert_eq!(base(Align::Center, 0, 1080, 1441), -181);
    }

    #[test]
    fn dropping_picks_the_nearest_side() {
        let start = place(Side::Right, Align::Top, 0, None);
        let at = |dx, dy| snap1(&ONE, moved(&ONE, start, dx, dy), Align::Top);
        assert_eq!(at(0, 0), start);
        // Dragged down by 300 along the right edge: offset 300.
        assert_eq!(at(0, 300), place(Side::Right, Align::Top, 300, None));
        // Dragged up by 123: rounded to 10 pixels.
        assert_eq!(at(0, -123), place(Side::Right, Align::Top, -120, None));
        // Within a fortieth of the edge (27 px of 1080) it lines up.
        assert_eq!(at(0, 20), start);
        assert_eq!(at(0, -26), start);
        // Moved over to the left of the screen.
        assert_eq!(at(-3840, 0), place(Side::Left, Align::Top, 0, None), "left");
        // Below the screen, 500 to the right.
        assert_eq!(
            at(-1420, 1080),
            place(Side::Bottom, Align::Top, 500, None),
            "bottom"
        );
        // Above, a little to the left.
        assert_eq!(
            at(-2000, -1100),
            place(Side::Top, Align::Top, -80, None),
            "top"
        );
    }

    #[test]
    fn dropping_far_along_keeps_the_client_touching_the_edge() {
        let start = place(Side::Right, Align::Top, 0, None);
        let p = snap1(&ONE, moved(&ONE, start, 0, 5000), Align::Top);
        // Further down than this, the bottom side wins; at most the client
        // starts on the last server row.
        assert_eq!(p.side, Side::Bottom);
        let p = snap1(&ONE, moved(&ONE, start, 100, 1000), Align::Top);
        assert_eq!(p, place(Side::Right, Align::Top, 1000, None));
        let p = snap1(&ONE, moved(&ONE, start, 0, -1000), Align::Top);
        assert_eq!(p, place(Side::Right, Align::Top, -1000, None));
        // Past the corner both sides are about as near; whichever wins, the
        // client still touches the screen.
        for dy in [-1200, -5000, 1200] {
            let p = snap1(&ONE, moved(&ONE, start, 0, dy), Align::Top);
            let r = client_rect(&ONE, p);
            let touches = match p.side {
                Side::Right | Side::Left => r.bottom > 0 && r.top < 1080,
                Side::Top | Side::Bottom => r.right > 0 && r.left < 1920,
            };
            assert!(touches, "{dy}: {p:?} {r:?}");
        }
        // The offset itself is kept to one pixel of overlap.
        let t = ONE[0];
        assert_eq!(
            offset_for(t, (1920, 1080), Side::Right, Align::Top, -5000),
            -1079
        );
        assert_eq!(
            offset_for(t, (1920, 1080), Side::Right, Align::Top, 9000),
            1079
        );
        assert_eq!(
            offset_for(t, (1920, 1080), Side::Right, Align::Bottom, 9000),
            1079
        );
        assert_eq!(
            offset_for(t, (1920, 1080), Side::Right, Align::Proportional, 9000),
            0
        );
    }

    #[test]
    fn dropping_keeps_the_alignment() {
        let start = place(Side::Right, Align::Center, 0, None);
        assert_eq!(snap1(&ONE, moved(&ONE, start, 0, 0), Align::Center), start);
        assert_eq!(
            snap1(&ONE, moved(&ONE, start, 0, -400), Align::Center),
            place(Side::Right, Align::Center, -400, None)
        );
        let b = place(Side::Bottom, Align::Bottom, 0, None);
        assert_eq!(
            snap1(&ONE, moved(&ONE, b, 250, 40), Align::Bottom),
            place(Side::Bottom, Align::Bottom, 250, None)
        );
        // Proportional has no offset: dragging along only picks the side.
        let p = place(Side::Right, Align::Proportional, 0, None);
        assert_eq!(snap1(&ONE, moved(&ONE, p, 0, 300), Align::Proportional), p);
        assert_eq!(
            snap1(&ONE, moved(&ONE, p, -1920, 1200), Align::Proportional).side,
            Side::Bottom
        );
    }

    #[test]
    fn with_more_monitors_the_drop_names_the_monitor() {
        let start = place(Side::Right, Align::Top, 0, Some(1));
        assert_eq!(snap1(&TWO, moved(&TWO, start, 0, 0), Align::Top), start);
        // Under monitor 0.
        let under0 = Rect::new(300, 1500, 2560, 1440);
        assert_eq!(
            snap1(&TWO, under0, Align::Top),
            place(Side::Bottom, Align::Top, 300, Some(0))
        );
        // Under monitor 1.
        let under1 = Rect::new(2700, 1100, 1920, 1080);
        assert_eq!(
            snap1(&TWO, under1, Align::Top),
            place(Side::Bottom, Align::Top, 140, Some(1))
        );
        // Left of monitor 0.
        let left = Rect::new(-2600, 100, 2560, 1440);
        assert_eq!(
            snap1(&TWO, left, Align::Top),
            place(Side::Left, Align::Top, 100, Some(0))
        );
        // Between the two monitors is not offered: dropped on the border it
        // goes to an open side instead.
        let between = Rect::new(1600, 0, 1920, 1080);
        let p = snap1(&TWO, between, Align::Top);
        assert!(
            !(p.side == Side::Right && p.server_monitor == Some(0))
                && !(p.side == Side::Left && p.server_monitor == Some(1)),
            "{p:?}"
        );
    }

    #[test]
    fn open_sides() {
        assert!(SIDES.iter().all(|&s| open_side(&ONE, 0, s)));
        assert!(!open_side(&TWO, 0, Side::Right));
        assert!(!open_side(&TWO, 1, Side::Left));
        assert!(open_side(&TWO, 0, Side::Left));
        assert!(open_side(&TWO, 1, Side::Right));
        assert!(open_side(&TWO, 1, Side::Bottom));
        assert!(!open_side(&TWO, 2, Side::Bottom));
        // Monitor 1 lower down, not beside monitor 0's right edge rows at all.
        let apart = [
            Rect::new(0, 0, 1920, 1080),
            Rect::new(1920, 1080, 1920, 1080),
        ];
        assert!(open_side(&apart, 0, Side::Right));
        // Stacked: monitor 1 below monitor 0.
        let stacked = [Rect::new(0, 0, 1920, 1080), Rect::new(0, 1080, 1920, 1080)];
        assert!(!open_side(&stacked, 0, Side::Bottom));
        assert!(!open_side(&stacked, 1, Side::Top));
        assert!(open_side(&stacked, 0, Side::Right));
    }

    #[test]
    fn tidying_offsets() {
        assert_eq!(tidy_offset(0, 1080), 0);
        assert_eq!(tidy_offset(26, 1080), 0);
        assert_eq!(tidy_offset(-26, 1080), 0);
        assert_eq!(tidy_offset(27, 1080), 30);
        assert_eq!(tidy_offset(-123, 1080), -120);
        assert_eq!(tidy_offset(125, 1080), 130);
        assert_eq!(tidy_offset(1234, 1920), 1230);
    }

    #[test]
    fn changing_the_alignment_keeps_the_box_in_place() {
        // Under the whole two-monitor desktop: a 2560 wide box on a 4480 wide edge.
        let p = place(Side::Bottom, Align::Top, 180, None);
        let before = client_rect(&TWO, p);
        for (align, offset) in [
            (Align::Center, -780),
            (Align::Bottom, -1740),
            (Align::Top, 180),
        ] {
            let q = with_align1(&TWO, p, align);
            assert_eq!(q.offset, offset, "{align:?}");
            assert_eq!(client_rect(&TWO, q), before, "{align:?}");
        }
        let q = with_align1(
            &ONE,
            place(Side::Right, Align::Top, 300, None),
            Align::Center,
        );
        assert_eq!(q.offset, 300);
        let q = with_align1(
            &ONE,
            place(Side::Right, Align::Top, 300, None),
            Align::Proportional,
        );
        assert_eq!(q.offset, 0);
        let q = with_align1(
            &ONE,
            place(Side::Right, Align::Proportional, 0, None),
            Align::Bottom,
        );
        assert_eq!(q, place(Side::Right, Align::Bottom, 0, None));
    }

    #[test]
    fn screens_hang_off_each_other() {
        let r = place(Side::Right, Align::Top, 0, None);
        let screens = vec![
            screen("b", of("a"), place(Side::Bottom, Align::Center, 100, None)),
            screen("a", Of::Server, r),
            screen(
                "c",
                of("b"),
                place(Side::Right, Align::Proportional, 7, None),
            ),
            screen("lost", of("nobody"), r),
            screen("x", of("y"), r),
            screen("y", of("x"), r),
        ];
        let rects = screen_rects(&ONE, &screens, &[]);
        assert_eq!(rects[1], Some(Rect::new(1920, 0, 1920, 1080)));
        assert_eq!(rects[0], Some(Rect::new(2020, 1080, 1920, 1080)));
        // Proportional against b's right edge spans it.
        assert_eq!(rects[2], Some(Rect::new(3940, 1080, 1920, 1080)));
        assert_eq!(&rects[3..], [None, None, None]);
        assert!(hangs_off(&screens, 2, 1));
        assert!(hangs_off(&screens, 2, 2));
        assert!(!hangs_off(&screens, 1, 2));
        assert!(!hangs_off(&screens, 3, 1));
        assert!(!hangs_off(&screens, 4, 1), "a loop ends");
    }

    #[test]
    fn dropping_next_to_another_client() {
        let a = place(Side::Right, Align::Top, 0, None);
        let screens = vec![
            screen("a", Of::Server, a),
            screen("b", Of::Server, place(Side::Left, Align::Top, 0, None)),
        ];
        // b dropped right of a, 200 lower: attached to a's right edge.
        let dropped = Rect::new(3840, 200, 1920, 1080);
        assert_eq!(
            snap(&ONE, &screens, 1, dropped, Align::Top, &[]),
            (of("a"), place(Side::Right, Align::Top, 200, None))
        );
        // Dropped on top of a (where it would cover a): a's side is taken
        // instead of the server's right edge.
        let on_a = Rect::new(1960, 30, 1920, 1080);
        let (o, p) = snap(&ONE, &screens, 1, on_a, Align::Top, &[]);
        assert_eq!(o, of("a"), "{p:?}");
        // a cannot be attached to b while b hangs off a.
        let chain = vec![
            screen("a", Of::Server, a),
            screen("b", of("a"), place(Side::Right, Align::Top, 0, None)),
        ];
        let (o, _) = snap(
            &ONE,
            &chain,
            0,
            Rect::new(3840 + 1920, 0, 1920, 1080),
            Align::Top,
            &[],
        );
        assert_eq!(o, Of::Server);
    }

    #[test]
    fn adding_finds_a_free_side_and_removing_reattaches() {
        let mut screens = Vec::new();
        add(&ONE, &mut screens, "a".into());
        add(&ONE, &mut screens, "b".into());
        add(&ONE, &mut screens, "c".into());
        add(&ONE, &mut screens, "d".into());
        add(&ONE, &mut screens, "e".into());
        let sides: Vec<(Of, Side)> = screens
            .iter()
            .map(|s| (s.of.clone(), s.placement.side))
            .collect();
        assert_eq!(
            sides,
            [
                (Of::Server, Side::Right),
                (Of::Server, Side::Left),
                (Of::Server, Side::Top),
                (Of::Server, Side::Bottom),
                (of("d"), Side::Right),
            ]
        );
        // With two monitors the shared edge is skipped.
        let mut two = Vec::new();
        add(&TWO, &mut two, "a".into());
        add(&TWO, &mut two, "b".into());
        assert_eq!(two[0].placement.server_monitor, Some(0));
        assert_eq!(
            two[0].placement.side,
            Side::Left,
            "monitor 0's right is monitor 1"
        );
        assert_eq!(two[1].placement.side, Side::Top);

        let mut chain = vec![
            screen("a", Of::Server, place(Side::Right, Align::Top, 0, None)),
            screen("b", of("a"), place(Side::Bottom, Align::Top, 50, None)),
            screen("c", of("b"), place(Side::Right, Align::Top, 0, None)),
        ];
        remove(&mut chain, 0);
        assert_eq!(chain[0].of, Of::Server);
        assert_eq!(chain[0].placement, place(Side::Right, Align::Top, 0, None));
        assert_eq!(chain[1].of, of("b"));
        remove(&mut chain, 9);
        assert_eq!(chain.len(), 2);
    }

    #[test]
    fn screens_of_a_removed_one_do_not_lie_on_each_other() {
        let at = |side| place(side, Align::Proportional, 0, None);
        let hub = |rest: &[(&str, &str, Side)]| {
            let mut all = vec![screen("hub", Of::Server, at(Side::Right))];
            all.extend(
                rest.iter()
                    .map(|(n, to, side)| screen(n, of(to), at(*side))),
            );
            remove(&mut all, 0);
            all
        };
        let left = [
            hub(&[
                ("a", "hub", Side::Top),
                ("b", "hub", Side::Bottom),
                ("c", "hub", Side::Right),
            ]),
            // The bottom of the one taking the place is not free.
            hub(&[
                ("a", "hub", Side::Top),
                ("b", "hub", Side::Bottom),
                ("c", "a", Side::Bottom),
            ]),
        ];
        for screens in left {
            assert_eq!(screens[0].of, Of::Server);
            assert_eq!(screens[0].placement, at(Side::Right));
            let rects: Vec<Rect> = screen_rects(&ONE, &screens, &[])
                .into_iter()
                .map(|r| r.expect("attached to something"))
                .chain(ONE)
                .collect();
            for (i, a) in rects.iter().enumerate() {
                for b in &rects[i + 1..] {
                    assert!(!overlaps(*a, *b), "{a:?} on {b:?} in {screens:?}");
                }
            }
        }
    }

    #[test]
    fn renaming_carries_the_screens_laid_against_it() {
        let mut chain = vec![
            screen("a", Of::Server, place(Side::Right, Align::Top, 0, None)),
            screen("b", of("a"), place(Side::Bottom, Align::Top, 50, None)),
        ];
        assert_eq!(rename(&mut chain, 0, " desk "), Ok(()));
        assert_eq!(chain[0].name, "desk");
        assert_eq!(chain[1].of, of("desk"));
        assert_eq!(rename(&mut chain, 0, "desk"), Ok(()));
        assert!(
            rename(&mut chain, 0, "b")
                .unwrap_err()
                .to_string()
                .contains("taken")
        );
        assert!(rename(&mut chain, 1, "").is_err());
        assert_eq!(chain[0].name, "desk");
        assert_eq!(rename(&mut chain, 9, "x"), Ok(()));
    }

    #[test]
    fn names() {
        let s = one(Placement::default());
        assert_eq!(check_name(&s, " desk-2 "), Ok("desk-2".to_string()));
        assert_eq!(check_name(&s, "노트북"), Ok("노트북".to_string()));
        assert!(
            check_name(&s, "a")
                .unwrap_err()
                .to_string()
                .contains("taken")
        );
        assert!(check_name(&s, "  ").is_err());
        assert!(check_name(&s, "two words").is_err());
        assert!(check_name(&s, &"x".repeat(65)).is_err());
        assert_eq!(check_name(&s, &"x".repeat(64)), Ok("x".repeat(64)));
        assert!(
            check_name(&s, "Server")
                .unwrap_err()
                .to_string()
                .contains("server's")
        );
        for bad in ["a#b", "a=b", "a\u{7}b", "a\u{202e}b"] {
            assert!(check_name(&s, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn names_apart_only_in_ascii_case_are_one_name_as_the_server_takes_them() {
        let mut s = vec![screen(
            "laptop",
            Of::Server,
            place(Side::Right, Align::Top, 0, None),
        )];
        let e = check_name(&s, "Laptop").map(|_| ()).unwrap_err();
        assert!(e.to_string().contains("taken"), "{e}");
        assert!(check_name(&s, "LAPTOP").is_err());
        // Its own name in another case is a rename.
        assert_eq!(
            rename(&mut s, 0, "Laptop").map_err(|e| e.to_string()),
            Ok(())
        );
        assert_eq!(s[0].name, "Laptop");
        // Laid against by its name in another case, as the server reads it.
        s.push(screen(
            "desk",
            of("laptop"),
            place(Side::Bottom, Align::Top, 0, None),
        ));
        assert!(screen_rects(&ONE, &s, &[])[1].is_some());
        // Letters outside ASCII keep their case apart, as on the server.
        s.push(screen(
            "é",
            Of::Server,
            place(Side::Left, Align::Top, 0, None),
        ));
        assert!(check_name(&s, "É").is_ok());
    }

    #[test]
    fn a_name_composed_another_way_is_the_same_name() {
        let s = vec![screen(
            "노트북",
            Of::Server,
            place(Side::Right, Align::Top, 0, None),
        )];
        let nfd = "\u{1102}\u{1169}\u{1110}\u{1173}\u{1107}\u{116e}\u{11a8}";
        let e = check_name(&s, nfd).map(|_| ()).unwrap_err();
        assert!(e.to_string().contains("taken"), "{e}");
        assert_eq!(
            check_name(&s, "cafe\u{301}").map_err(|e| e.to_string()),
            Ok("caf\u{e9}".to_string())
        );
    }

    #[test]
    fn moving_to_another_monitor_keeps_an_open_side() {
        let p = place(Side::Right, Align::Center, 120, Some(1));
        assert_eq!(
            on_monitor(&TWO, p, Some(0)),
            place(Side::Left, Align::Center, 0, Some(0))
        );
        assert_eq!(
            on_monitor(&TWO, p, None),
            place(Side::Right, Align::Center, 0, None)
        );
        let q = place(Side::Bottom, Align::Top, 5, Some(1));
        assert_eq!(on_monitor(&TWO, q, Some(0)).side, Side::Bottom);
    }

    #[test]
    fn missing_monitors() {
        assert_eq!(desk(&[]), FALLBACK_MONITOR);
        assert_eq!(target(&ONE, Some(3)), ONE[0]);
        assert_eq!(client_size(&[], None), (1920, 1080));
        assert_eq!(desk(&TWO), Rect::new(0, 0, 4480, 1440));
    }

    fn mon(x: i32, y: i32, w: u32, h: u32) -> proto::Monitor {
        proto::Monitor { x, y, w, h }
    }

    /// The client "mac" with a 2560x1440 monitor and a 1512x982 one right of
    /// it, bottoms lined up.
    fn mac() -> Vec<(String, Vec<proto::Monitor>)> {
        vec![(
            "Mac".into(),
            vec![mon(0, 0, 2560, 1440), mon(2560, 458, 1512, 982)],
        )]
    }

    fn split_at(side: Side, n: u8) -> Placement {
        Placement {
            side,
            split: Some(n),
            ..Placement::default()
        }
    }

    #[test]
    fn a_split_client_without_known_monitors_is_drawn_in_halves() {
        let s = vec![screen("mac", Of::Server, split_at(Side::Left, 1))];
        let parts = screen_parts(&ONE, &s, &[]);
        assert_eq!(
            parts[0],
            [
                Part {
                    rect: Rect::new(-960, 0, 960, 1080),
                    side: Side::Left,
                    area: None
                },
                Part {
                    rect: Rect::new(1920, 0, 960, 1080),
                    side: Side::Right,
                    area: None
                },
            ]
        );
        // Its box is the part on its side, which others hang off.
        assert_eq!(screen_rects(&ONE, &s, &[]), [Some(parts[0][0].rect)]);
        let s = vec![screen("mac", Of::Server, split_at(Side::Bottom, 1))];
        let parts = screen_parts(&ONE, &s, &[]);
        assert_eq!(parts[0][0].rect, Rect::new(0, -540, 1920, 540));
        assert_eq!(parts[0][1].rect, Rect::new(0, 1080, 1920, 540));
    }

    #[test]
    fn a_client_with_known_monitors_is_drawn_as_they_are() {
        // Whole: as wide for its height as the client.
        let s = vec![screen(
            "mac",
            Of::Server,
            place(Side::Left, Align::Proportional, 0, None),
        )];
        let parts = screen_parts(&ONE, &s, &mac());
        assert_eq!(
            parts[0],
            [Part {
                rect: Rect::new(-3054, 0, 3054, 1080),
                side: Side::Left,
                area: Some(Rect::new(0, 0, 4072, 1440)),
            }]
        );
        // 1:1: its own size.
        let s = vec![screen(
            "mac",
            Of::Server,
            place(Side::Left, Align::Top, 0, None),
        )];
        assert_eq!(
            screen_rects(&ONE, &s, &mac()),
            [Some(Rect::new(-4072, 0, 4072, 1440))]
        );
        // Split: each monitor on its side, each as wide for its height as
        // it is.
        let s = vec![screen("mac", Of::Server, split_at(Side::Left, 1))];
        let parts = screen_parts(&ONE, &s, &mac());
        assert_eq!(
            parts[0],
            [
                Part {
                    rect: Rect::new(-1920, 0, 1920, 1080),
                    side: Side::Left,
                    area: Some(Rect::new(0, 0, 2560, 1440)),
                },
                Part {
                    rect: Rect::new(1920, 0, 1662, 1080),
                    side: Side::Right,
                    area: Some(Rect::new(2560, 458, 1512, 982)),
                },
            ]
        );
        assert_eq!(cut_places(&mac()[0].1, Side::Left), [(vec![0], vec![1])]);
        // Three in a row: the one away from the cut is on its side too.
        let mut row = mac()[0].1.clone();
        row.push(proto::Monitor {
            x: 4072,
            y: 0,
            w: 1920,
            h: 1080,
        });
        assert_eq!(
            cut_places(&row, Side::Right),
            [(vec![0], vec![1, 2]), (vec![0, 1], vec![2])]
        );
        // Side by side: no place to cut down.
        assert!(cut_places(&mac()[0].1, Side::Top).is_empty());
        // No second place: whole on its side, as the server puts it.
        let s = vec![screen("mac", Of::Server, split_at(Side::Left, 2))];
        let parts = screen_parts(&ONE, &s, &mac());
        assert_eq!(parts[0].len(), 1);
        assert_eq!(parts[0][0].side, Side::Left);
        // Not next to the server: not split.
        let s = vec![
            screen("pc", Of::Server, Placement::default()),
            screen("mac", of("pc"), split_at(Side::Right, 1)),
        ];
        assert_eq!(screen_parts(&ONE, &s, &mac())[1].len(), 1);
    }

    #[test]
    fn the_only_screen_takes_the_only_clients_monitors() {
        let only = vec![screen(
            crate::layout_conf::DEFAULT_NAME,
            Of::Server,
            Placement::default(),
        )];
        assert!(shape_of(&only, 0, &mac()).is_some());
        let mut two = mac();
        two.push(("pc".into(), vec![mon(0, 0, 1920, 1080)]));
        assert!(shape_of(&only, 0, &two).is_none());
        let named = vec![screen("MAC", Of::Server, Placement::default())];
        assert_eq!(shape_of(&named, 0, &two).map(<[_]>::len), Some(2));
        let other = vec![screen("tv", Of::Server, Placement::default())];
        assert!(shape_of(&other, 0, &two).is_none());
        // Monitors without an area are as none.
        let empty = vec![("tv".to_string(), vec![mon(0, 0, 0, 0)])];
        assert!(shape_of(&other, 0, &empty).is_none());
    }

    #[test]
    fn a_dragged_split_screen_stays_split_next_to_the_server_only() {
        let s = vec![
            screen(
                "a",
                Of::Server,
                place(Side::Right, Align::Proportional, 0, None),
            ),
            screen("mac", Of::Server, split_at(Side::Left, 1)),
        ];
        // Dropped under the server: still split.
        let (o, p) = snap(
            &ONE,
            &s,
            1,
            Rect::new(0, 1200, 1920, 1080),
            Align::Proportional,
            &[],
        );
        assert_eq!((o, p.side, p.split), (Of::Server, Side::Bottom, Some(1)));
        // Dropped right of "a": next to it, not split.
        let (o, p) = snap(
            &ONE,
            &s,
            1,
            Rect::new(3840 + 200, 0, 1920, 1080),
            Align::Proportional,
            &[],
        );
        assert_eq!((o, p.split), (of("a"), None));
    }

    #[test]
    fn a_screen_added_near_a_point_takes_the_closest_free_edge() {
        // Left of the desktop, below it: as close to the point as it can.
        let mut s = Vec::new();
        add_near(&ONE, &mut s, "a".into(), (-100, 500), None, &[]);
        assert_eq!(s[0].placement.side, Side::Left);
        add_near(&ONE, &mut s, "b".into(), (900, 1200), None, &[]);
        assert_eq!(s[1].placement.side, Side::Bottom);
        // Taken on the left: the next free edge, not over "a".
        add_near(&ONE, &mut s, "c".into(), (-100, 500), None, &[]);
        assert!(
            matches!(s[2].placement.side, Side::Top | Side::Right),
            "{s:?}"
        );
        assert!(s.iter().all(|x| x.of == Of::Server));
        // Only monitor 0, of two: not its right, where monitor 1 is.
        let mut t = Vec::new();
        add_near(&TWO, &mut t, "a".into(), (2600, 500), Some(0), &[]);
        assert_eq!(t[0].placement.server_monitor, Some(0));
        assert_ne!(t[0].placement.side, Side::Right);
        // Any monitor: the right of monitor 1 is closest to a point there.
        add_near(&TWO, &mut t, "b".into(), (4600, 500), None, &[]);
        assert_eq!(
            (t[1].placement.server_monitor, t[1].placement.side),
            (Some(1), Side::Right)
        );
    }
}
