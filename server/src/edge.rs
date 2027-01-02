//! Screen geometry for switching between the server and the client screen.

use std::fmt;
use std::str::FromStr;

use crate::Side;
pub use dnd::Rect;

/// Client screen size in client pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub w: i32,
    pub h: i32,
}

/// How far inside the edge the server cursor is put back on `Leave`, at least:
/// a move that goes on past the border takes it further ([`go_on`]).
pub const RETURN_INSET: i32 = 2;

/// True if the pixel (x, y) lies on the `side` border of `area`.
pub fn at_edge(side: Side, x: i32, y: i32, area: Rect) -> bool {
    match side {
        Side::Left => x <= area.left,
        Side::Right => x >= area.right - 1,
        Side::Top => y <= area.top,
        Side::Bottom => y >= area.bottom - 1,
    }
}

/// Where the local cursor at `pt` is, and the border it is on if it may enter
/// the client there. `desk` is the virtual screen. With `target` (the monitor
/// the client is attached to) only that monitor's `side` border counts and both
/// mappings use that monitor; without it the `side` border of the whole desktop
/// counts, and `monitor_at` gives the monitor under `pt` on demand.
pub fn probe(
    side: Side,
    pt: (i32, i32),
    desk: Rect,
    target: Option<Rect>,
    monitor_at: impl FnOnce() -> Option<Rect>,
) -> (i32, i32, Option<Border>) {
    let (vx, vy) = desk.clamp(pt.0, pt.1);
    if let Some(mon) = target {
        if mon.contains(vx, vy) && at_edge(side, vx, vy, mon) {
            let border = Border {
                monitor: mon,
                desk: mon,
            };
            return (vx, vy, Some(border));
        }
        return (pt.0, pt.1, None);
    }
    if !at_edge(side, vx, vy, desk) {
        return (pt.0, pt.1, None);
    }
    let Some(mon) = monitor_at() else {
        return (vx, vy, None);
    };
    let (x, y) = mon.clamp(pt.0, pt.1);
    let hit = at_edge(side, x, y, desk);
    (x, y, hit.then_some(Border { monitor: mon, desk }))
}

/// How the client screen is laid against the server edge it is attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    /// The whole server monitor edge maps onto the whole client edge, scaled.
    Proportional,
    /// One server pixel is one client pixel; the client's top (or left, for a
    /// client above or below) end lines up with the server's, moved by the offset.
    Top,
    /// 1:1, the middles line up, moved by the offset.
    Center,
    /// 1:1, the bottom (or right) ends line up, moved by the offset.
    Bottom,
}

impl FromStr for Align {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "proportional" => Ok(Align::Proportional),
            "top" | "left" => Ok(Align::Top),
            "center" => Ok(Align::Center),
            "bottom" | "right" => Ok(Align::Bottom),
            _ => Err(format!(
                "unknown align {s:?}, expected proportional/top/center/bottom"
            )),
        }
    }
}

impl fmt::Display for Align {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Align::Proportional => "proportional",
            Align::Top => "top",
            Align::Center => "center",
            Align::Bottom => "bottom",
        })
    }
}

/// Where the client screen sits next to the server screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub side: Side,
    pub align: Align,
    /// Pixels the client screen is moved along the edge, positive = down / right.
    /// Only used by the 1:1 alignments.
    pub offset: i32,
}

/// The client side border of the desktop the server cursor is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Border {
    /// Monitor the cursor is on.
    pub monitor: Rect,
    /// Bounding box of all monitors (the virtual screen).
    pub desk: Rect,
}

/// The coordinate of `p` that runs along an edge on `side`.
fn along(side: Side, p: (i32, i32)) -> i64 {
    match side {
        Side::Left | Side::Right => i64::from(p.1),
        Side::Top | Side::Bottom => i64::from(p.0),
    }
}

/// Start and length of `r` along an edge on `side`.
fn span(side: Side, r: Rect) -> (i64, i64) {
    match side {
        Side::Left | Side::Right => (i64::from(r.top), i64::from(r.height())),
        Side::Top | Side::Bottom => (i64::from(r.left), i64::from(r.width())),
    }
}

fn client_len(side: Side, client: Size) -> i64 {
    match side {
        Side::Left | Side::Right => i64::from(client.h),
        Side::Top | Side::Bottom => i64::from(client.w),
    }
}

impl Layout {
    /// Server coordinate along the edge where client coordinate 0 lies (1:1 only).
    fn origin(&self, desk: Rect, client: Size) -> i64 {
        let (start, len) = span(self.side, desk);
        let c = client_len(self.side, client);
        let offset = i64::from(self.offset);
        match self.align {
            Align::Top | Align::Proportional => start + offset,
            Align::Center => start + (len - c).div_euclid(2) + offset,
            Align::Bottom => start + len - c + offset,
        }
    }
}

/// Client position for the server cursor at `pin` on the client side `border`,
/// or `None` where no part of the client screen lies against that pixel (1:1
/// alignments with screens of different sizes).
pub fn enter_point(
    layout: Layout,
    pin: (i32, i32),
    border: Border,
    client: Size,
) -> Option<(i32, i32)> {
    let side = layout.side;
    let c_len = client_len(side, client);
    if c_len <= 0 {
        return None;
    }
    let a = along(side, pin);
    let c = match layout.align {
        Align::Proportional => {
            let (start, len) = span(side, border.monitor);
            if len <= 0 {
                return None;
            }
            ((a - start) * c_len / len).clamp(0, c_len - 1)
        }
        _ => {
            let c = a - layout.origin(border.desk, client);
            if !(0..c_len).contains(&c) {
                return None;
            }
            c
        }
    };
    let c = c as i32;
    Some(match side {
        Side::Right => (0, c),
        Side::Left => (client.w - 1, c),
        Side::Bottom => (c, 0),
        Side::Top => (c, client.h - 1),
    })
}

/// Server coordinate along the edge that lies against the client position `v`,
/// within the part of the edge `enter_point` maps (the monitor for
/// proportional, the whole `border.desk` for 1:1).
pub fn return_along(layout: Layout, border: Border, client: Size, v: (i32, i32)) -> i32 {
    let side = layout.side;
    let c = along(side, v);
    let (lo, hi) = match layout.align {
        Align::Proportional => {
            let (start, len) = span(side, border.monitor);
            (start, start + len - 1)
        }
        _ => {
            let (start, len) = span(side, border.desk);
            (start, start + len - 1)
        }
    };
    let a = match layout.align {
        Align::Proportional => {
            let c_len = client_len(side, client).max(1);
            let len = hi - lo + 1;
            // Rounding up undoes the rounding down of `enter_point`.
            lo + (c * len + c_len - 1).div_euclid(c_len)
        }
        _ => layout.origin(border.desk, client) + c,
    };
    a.clamp(lo, hi.max(lo)) as i32
}

/// Server position for leaving the client at `v`: next to the server pixel that
/// lies against `v` along the edge, just inside the edge where the cursor was
/// pinned (`pin`, on `border`) while remote.
pub fn return_point(
    layout: Layout,
    pin: (i32, i32),
    border: Border,
    client: Size,
    v: (i32, i32),
) -> (i32, i32) {
    let a = return_along(layout, border, client, v);
    let (x, y) = pin;
    match layout.side {
        Side::Right => (x - RETURN_INSET, a),
        Side::Left => (x + RETURN_INSET, a),
        Side::Bottom => (a, y - RETURN_INSET),
        Side::Top => (a, y + RETURN_INSET),
    }
}

/// Where a move over the `side` border of a client, `past` it by that many
/// pixels of the server, takes the cursor that [`return_point`] has `at` there:
/// as far as the move goes, on the same monitor (`monitor` or another one of
/// `monitors`) and no nearer to its border on that side than that point is to
/// the one it came over.
pub fn go_on(
    at: (i32, i32),
    side: Side,
    past: f32,
    monitor: Rect,
    monitors: &[Rect],
) -> (i32, i32) {
    let on = |m: &&Rect| (m.left..m.right).contains(&at.0) && (m.top..m.bottom).contains(&at.1);
    let Some(m) = [&monitor].into_iter().chain(monitors).find(on) else {
        return at;
    };
    let room = match side {
        Side::Left => at.0 - m.left,
        Side::Right => m.right - 1 - at.0,
        Side::Top => at.1 - m.top,
        Side::Bottom => m.bottom - 1 - at.1,
    };
    // Past the border by one pixel is the server's first.
    let by = past.round() as i32 - (RETURN_INSET + 1);
    let by = by.min(room - RETURN_INSET).max(0);
    match side {
        Side::Left => (at.0 - by, at.1),
        Side::Right => (at.0 + by, at.1),
        Side::Top => (at.0, at.1 - by),
        Side::Bottom => (at.0, at.1 + by),
    }
}

/// Result of moving the virtual cursor on a client screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Move(i32, i32),
    Same,
    /// The cursor tried to go past the `Side` border of the screen; the point is
    /// where it would stay, on that border, if nothing lies beyond it.
    Cross(Side, (i32, i32)),
}

/// Adds (dx, dy) to the virtual cursor `v` on a client screen of size `client`.
/// Going past the left or right border wins over going past the top or bottom.
pub fn step(client: Size, v: (i32, i32), dx: i32, dy: i32) -> Step {
    let nx = i64::from(v.0) + i64::from(dx);
    let ny = i64::from(v.1) + i64::from(dy);
    let max_x = i64::from(client.w) - 1;
    let max_y = i64::from(client.h) - 1;
    let x = nx.clamp(0, max_x.max(0)) as i32;
    let y = ny.clamp(0, max_y.max(0)) as i32;
    let crossed = if nx < 0 {
        Some(Side::Left)
    } else if nx > max_x {
        Some(Side::Right)
    } else if ny < 0 {
        Some(Side::Top)
    } else if ny > max_y {
        Some(Side::Bottom)
    } else {
        None
    };
    match crossed {
        Some(side) => Step::Cross(side, (x, y)),
        None if (x, y) == v => Step::Same,
        None => Step::Move(x, y),
    }
}

/// The client pixel on the `side` border of a screen of size `s` at `along`
/// (y on left and right, x on top and bottom).
pub fn border_pixel(side: Side, s: Size, along: i32) -> (i32, i32) {
    match side {
        Side::Left => (0, along),
        Side::Right => (s.w - 1, along),
        Side::Top => (along, 0),
        Side::Bottom => (along, s.h - 1),
    }
}

/// The whole screen of a client as a border to map along.
pub fn whole(s: Size) -> Border {
    let r = Rect {
        left: 0,
        top: 0,
        right: s.w,
        bottom: s.h,
    };
    Border {
        monitor: r,
        desk: r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MON: Rect = Rect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    const CLIENT: Size = Size { w: 2560, h: 1440 };

    #[test]
    fn a_move_goes_on_over_each_border_within_the_monitor() {
        let m = |left, right| Rect {
            left,
            top: 0,
            right,
            bottom: 1080,
        };
        let (one, two) = (m(0, 1920), m(1920, 3840));
        let on = |at, side, past| go_on(at, side, past, one, &[two]);
        assert_eq!(on((1917, 500), Side::Left, 20.0), (1900, 500));
        assert_eq!(on((2, 500), Side::Right, 20.0), (19, 500));
        assert_eq!(on((700, 1077), Side::Top, 20.0), (700, 1060));
        assert_eq!(on((700, 2), Side::Bottom, 20.0), (700, 19));
        // Never back towards the border, and short of the other one.
        assert_eq!(on((1917, 500), Side::Left, 0.4), (1917, 500));
        assert_eq!(on((1917, 500), Side::Left, 5000.0), (2, 500));
        assert_eq!(on((2, 500), Side::Right, 5000.0), (1917, 500));
        assert_eq!(on((1, 500), Side::Left, 20.0), (1, 500));
        // On another monitor than the one it left by, or on none.
        assert_eq!(on((3837, 500), Side::Left, 5000.0), (1922, 500));
        assert_eq!(on((5000, 500), Side::Left, 20.0), (5000, 500));
    }

    #[test]
    fn edges_of_each_side() {
        assert!(at_edge(Side::Right, 1919, 500, MON));
        assert!(!at_edge(Side::Right, 1918, 500, MON));
        assert!(at_edge(Side::Left, 0, 500, MON));
        assert!(!at_edge(Side::Left, 1, 500, MON));
        assert!(at_edge(Side::Top, 10, 0, MON));
        assert!(!at_edge(Side::Top, 10, 1, MON));
        assert!(at_edge(Side::Bottom, 10, 1079, MON));
        assert!(!at_edge(Side::Bottom, 10, 1078, MON));
    }

    #[test]
    fn edge_of_a_monitor_left_of_the_primary() {
        let m = Rect {
            left: -1280,
            top: -200,
            right: 0,
            bottom: 824,
        };
        assert!(at_edge(Side::Left, -1280, 0, m));
        assert!(!at_edge(Side::Left, -1279, 0, m));
        assert_eq!(m.clamp(-5000, 5000), (-1280, 823));
    }

    const ONE: Border = Border {
        monitor: MON,
        desk: MON,
    };
    const SMALL: Size = Size { w: 1280, h: 720 };

    fn lay(side: Side, align: Align, offset: i32) -> Layout {
        Layout {
            side,
            align,
            offset,
        }
    }

    /// Server pixels along the edge (`x` on top/bottom, `y` on left/right) where
    /// entering works, as (first, last), checking every pixel of `range`.
    fn entry_range(
        layout: Layout,
        border: Border,
        client: Size,
        edge_at: i32,
        range: std::ops::Range<i32>,
    ) -> Option<(i32, i32)> {
        let mut hits = range.filter(|&a| {
            let pin = match layout.side {
                Side::Left | Side::Right => (edge_at, a),
                Side::Top | Side::Bottom => (a, edge_at),
            };
            enter_point(layout, pin, border, client).is_some()
        });
        let first = hits.next()?;
        Some((first, hits.last().unwrap_or(first)))
    }

    #[test]
    fn align_and_side_parse_and_print() {
        for (s, a) in [
            ("proportional", Align::Proportional),
            ("top", Align::Top),
            ("Center", Align::Center),
            ("bottom", Align::Bottom),
            ("left", Align::Top),
            ("right", Align::Bottom),
        ] {
            assert_eq!(s.parse::<Align>(), Ok(a), "{s}");
        }
        assert!("middle".parse::<Align>().is_err());
        assert_eq!(Align::Center.to_string(), "center");
        assert_eq!(Align::Proportional.to_string(), "proportional");
    }

    #[test]
    fn proportional_enter_scales_along_the_monitor() {
        let p = |side| lay(side, Align::Proportional, 0);
        let e = |side, pin| enter_point(p(side), pin, ONE, CLIENT);
        assert_eq!(e(Side::Right, (1919, 540)), Some((0, 720)));
        assert_eq!(e(Side::Left, (0, 0)), Some((2559, 0)));
        assert_eq!(e(Side::Left, (0, 1079)), Some((2559, 1438)));
        assert_eq!(e(Side::Bottom, (960, 1079)), Some((1280, 0)));
        assert_eq!(e(Side::Top, (1919, 0)), Some((2558, 1439)));
        let offset = Rect {
            left: 1920,
            top: 100,
            right: 3840,
            bottom: 1180,
        };
        let b = Border {
            monitor: offset,
            desk: offset,
        };
        assert_eq!(
            enter_point(p(Side::Right), (3839, 100), b, CLIENT),
            Some((0, 0))
        );
        // Proportional covers the whole edge, whatever the sizes.
        assert_eq!(
            entry_range(p(Side::Right), ONE, SMALL, 1919, 0..1080),
            Some((0, 1079))
        );
    }

    #[test]
    fn one_to_one_enter_with_a_smaller_client_on_the_right() {
        let r =
            |align, offset| entry_range(lay(Side::Right, align, offset), ONE, SMALL, 1919, 0..1080);
        assert_eq!(r(Align::Top, 0), Some((0, 719)));
        assert_eq!(r(Align::Top, 200), Some((200, 919)));
        assert_eq!(r(Align::Top, -100), Some((0, 619)));
        assert_eq!(r(Align::Center, 0), Some((180, 899)));
        assert_eq!(r(Align::Center, -30), Some((150, 869)));
        assert_eq!(r(Align::Bottom, 0), Some((360, 1079)));
        assert_eq!(r(Align::Bottom, 100), Some((460, 1079)));
        assert_eq!(r(Align::Top, 1080), None);
        assert_eq!(r(Align::Bottom, -1080), None);
        let t = lay(Side::Right, Align::Top, 200);
        assert_eq!(enter_point(t, (1919, 200), ONE, SMALL), Some((0, 0)));
        assert_eq!(enter_point(t, (1919, 919), ONE, SMALL), Some((0, 719)));
        assert_eq!(enter_point(t, (1919, 199), ONE, SMALL), None);
        let n = lay(Side::Right, Align::Top, -100);
        assert_eq!(enter_point(n, (1919, 0), ONE, SMALL), Some((0, 100)));
        let c = lay(Side::Right, Align::Center, 0);
        assert_eq!(enter_point(c, (1919, 540), ONE, SMALL), Some((0, 360)));
    }

    #[test]
    fn one_to_one_enter_with_a_larger_client() {
        // 1440 client rows against 1080 server rows: every server row has a client row.
        let at =
            |align, offset, y| enter_point(lay(Side::Left, align, offset), (0, y), ONE, CLIENT);
        assert_eq!(at(Align::Top, 0, 0), Some((2559, 0)));
        assert_eq!(at(Align::Top, 0, 1079), Some((2559, 1079)));
        assert_eq!(at(Align::Center, 0, 0), Some((2559, 180)));
        assert_eq!(at(Align::Center, 0, 1079), Some((2559, 1259)));
        assert_eq!(at(Align::Bottom, 0, 0), Some((2559, 360)));
        assert_eq!(at(Align::Bottom, 0, 1079), Some((2559, 1439)));
        // Moved down by 500, the top 500 server rows have nothing next to them.
        assert_eq!(at(Align::Top, 500, 499), None);
        assert_eq!(at(Align::Top, 500, 500), Some((2559, 0)));
        // Moved up by 400, the bottom 400 server rows have nothing next to them.
        assert_eq!(at(Align::Bottom, -400, 0), Some((2559, 760)));
        assert_eq!(at(Align::Bottom, -400, 679), Some((2559, 1439)));
        assert_eq!(at(Align::Bottom, -400, 680), None);
    }

    #[test]
    fn one_to_one_enter_on_each_side() {
        let a = |side| lay(side, Align::Top, 100);
        assert_eq!(
            enter_point(a(Side::Right), (1919, 150), ONE, SMALL),
            Some((0, 50))
        );
        assert_eq!(
            enter_point(a(Side::Left), (0, 150), ONE, SMALL),
            Some((1279, 50))
        );
        assert_eq!(
            enter_point(a(Side::Bottom), (150, 1079), ONE, SMALL),
            Some((50, 0))
        );
        assert_eq!(
            enter_point(a(Side::Top), (150, 0), ONE, SMALL),
            Some((50, 719))
        );
        assert_eq!(
            entry_range(a(Side::Bottom), ONE, SMALL, 1079, 0..1920),
            Some((100, 1379))
        );
        assert_eq!(
            entry_range(lay(Side::Top, Align::Center, 0), ONE, SMALL, 0, 0..1920),
            Some((320, 1599))
        );
        assert_eq!(
            entry_range(lay(Side::Top, Align::Bottom, -20), ONE, SMALL, 0, 0..1920),
            Some((620, 1899))
        );
    }

    #[test]
    fn one_to_one_uses_the_virtual_screen_and_proportional_the_monitor() {
        // Two monitors side by side, the client below both.
        let left = Rect {
            left: -1280,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let desk = Rect {
            left: -1280,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let on_left = Border {
            monitor: left,
            desk,
        };
        let on_main = Border { monitor: MON, desk };
        let c = lay(Side::Bottom, Align::Center, 0);
        // Desk 3200 wide, client 2560: the client starts at -1280 + 320.
        assert_eq!(enter_point(c, (-1280, 1079), on_left, CLIENT), None);
        assert_eq!(enter_point(c, (-960, 1079), on_left, CLIENT), Some((0, 0)));
        assert_eq!(
            enter_point(c, (1599, 1079), on_main, CLIENT),
            Some((2559, 0))
        );
        assert_eq!(enter_point(c, (1600, 1079), on_main, CLIENT), None);
        let p = lay(Side::Bottom, Align::Proportional, 0);
        assert_eq!(enter_point(p, (-1280, 1079), on_left, CLIENT), Some((0, 0)));
        assert_eq!(enter_point(p, (0, 1079), on_main, CLIENT), Some((0, 0)));
        assert_eq!(
            enter_point(p, (-640, 1079), on_left, CLIENT),
            Some((1280, 0))
        );
        // Returning lands on the matching pixel of the desk or of the monitor.
        assert_eq!(
            return_point(c, (-960, 1079), on_left, CLIENT, (2000, 0)),
            (1040, 1077)
        );
        assert_eq!(
            return_point(p, (-640, 1079), on_left, CLIENT, (2000, 0)),
            (-280, 1077)
        );
    }

    #[test]
    fn probe_uses_the_desktop_border_or_only_the_chosen_monitor() {
        // Monitor 0 on the left (taller), monitor 1 is MON.
        let m0 = Rect {
            left: -1280,
            top: -200,
            right: 0,
            bottom: 1240,
        };
        let desk = Rect {
            left: -1280,
            top: -200,
            right: 1920,
            bottom: 1240,
        };
        let never = || -> Option<Rect> { panic!("monitor looked up") };
        // Whole desktop, client on the left: the left border of monitor 0.
        assert_eq!(
            probe(Side::Left, (-1280, 50), desk, None, || Some(m0)),
            (-1280, 50, Some(Border { monitor: m0, desk }))
        );
        assert_eq!(
            probe(Side::Left, (-1279, 50), desk, None, never),
            (-1279, 50, None)
        );
        // Whole desktop, client below: MON's bottom is not the desktop's.
        assert_eq!(
            probe(Side::Bottom, (100, 1079), desk, None, || Some(MON)),
            (100, 1079, None)
        );
        // Attached to MON's bottom: entering there, also past the edge.
        let on_mon = Border {
            monitor: MON,
            desk: MON,
        };
        assert_eq!(
            probe(Side::Bottom, (100, 1079), desk, Some(MON), never),
            (100, 1079, Some(on_mon))
        );
        assert_eq!(
            probe(Side::Right, (1950, 300), desk, Some(MON), never),
            (1919, 300, Some(on_mon))
        );
        // Not on that monitor, or not on its border.
        assert_eq!(
            probe(Side::Bottom, (-100, 1239), desk, Some(MON), never),
            (-100, 1239, None)
        );
        assert_eq!(
            probe(Side::Bottom, (100, 1078), desk, Some(MON), never),
            (100, 1078, None)
        );
        // Attached to monitor 0's right border, which touches MON.
        let on_m0 = Border {
            monitor: m0,
            desk: m0,
        };
        assert_eq!(
            probe(Side::Right, (-1, 1200), desk, Some(m0), never),
            (-1, 1200, Some(on_m0))
        );
        assert_eq!(
            probe(Side::Right, (0, 100), desk, Some(m0), never),
            (0, 100, None)
        );
        // The mapping runs along that monitor only.
        let t = lay(Side::Right, Align::Top, 0);
        assert_eq!(enter_point(t, (-1, -200), on_m0, SMALL), Some((0, 0)));
        assert_eq!(enter_point(t, (-1, 520), on_m0, SMALL), None);
        assert_eq!(return_point(t, (-1, 0), on_m0, SMALL, (0, 719)), (-3, 519));
    }

    #[test]
    fn return_goes_to_the_matching_server_pixel_inside_the_edge() {
        let p = lay(Side::Right, Align::Proportional, 0);
        assert_eq!(
            return_point(p, (1919, 540), ONE, CLIENT, (0, 720)),
            (1917, 540)
        );
        assert_eq!(return_point(p, (1919, 540), ONE, CLIENT, (0, 0)), (1917, 0));
        assert_eq!(
            return_point(p, (1919, 540), ONE, CLIENT, (0, 1439)),
            (1917, 1079)
        );
        let t = lay(Side::Right, Align::Top, 200);
        assert_eq!(
            return_point(t, (1919, 300), ONE, SMALL, (0, 10)),
            (1917, 210)
        );
        let l = lay(Side::Left, Align::Bottom, 0);
        assert_eq!(return_point(l, (0, 900), ONE, SMALL, (1279, 0)), (2, 360));
        let b = lay(Side::Bottom, Align::Center, 0);
        assert_eq!(
            return_point(b, (700, 1079), ONE, SMALL, (0, 0)),
            (320, 1077)
        );
        let u = lay(Side::Top, Align::Top, -100);
        assert_eq!(return_point(u, (5, 0), ONE, SMALL, (300, 719)), (200, 2));
    }

    #[test]
    fn return_is_clamped_to_the_server_edge() {
        // A larger client: its rows beyond the server edge come back to the end rows.
        let c = lay(Side::Right, Align::Center, 0);
        assert_eq!(return_point(c, (1919, 0), ONE, CLIENT, (0, 0)), (1917, 0));
        assert_eq!(
            return_point(c, (1919, 0), ONE, CLIENT, (0, 1439)),
            (1917, 1079)
        );
        let t = lay(Side::Bottom, Align::Top, 1000);
        assert_eq!(
            return_point(t, (1500, 1079), ONE, SMALL, (1279, 0)),
            (1919, 1077)
        );
        let n = lay(Side::Bottom, Align::Top, i32::MIN);
        assert_eq!(return_point(n, (0, 1079), ONE, SMALL, (0, 0)), (0, 1077));
    }

    #[test]
    fn enter_then_return_comes_back_to_the_same_pixel() {
        let sizes = [CLIENT, SMALL, Size { w: 1920, h: 1080 }];
        let aligns = [Align::Top, Align::Center, Align::Bottom];
        for side in [Side::Left, Side::Right, Side::Top, Side::Bottom] {
            let edge_at = match side {
                Side::Left | Side::Top => 0,
                Side::Right => 1919,
                Side::Bottom => 1079,
            };
            let along_len = match side {
                Side::Left | Side::Right => 1080,
                Side::Top | Side::Bottom => 1920,
            };
            for client in sizes {
                for (align, offset) in aligns
                    .iter()
                    .flat_map(|a| [(*a, 0), (*a, 137), (*a, -251)])
                    .chain([(Align::Proportional, 0)])
                {
                    let layout = lay(side, align, offset);
                    let c_len = client_len(side, client) as i32;
                    for a in 0..along_len {
                        let pin = match side {
                            Side::Left | Side::Right => (edge_at, a),
                            Side::Top | Side::Bottom => (a, edge_at),
                        };
                        let Some(v) = enter_point(layout, pin, ONE, client) else {
                            continue;
                        };
                        let back = return_point(layout, pin, ONE, client, v);
                        let got = along(side, back) as i32;
                        // Scaling down merges server pixels, so a few may come back
                        // to the first pixel of the group.
                        let slack = if align == Align::Proportional && c_len < along_len {
                            (along_len + c_len - 1) / c_len
                        } else {
                            0
                        };
                        assert!(
                            got <= a && a - got <= slack,
                            "{layout:?} {client:?} pin {pin:?} -> {v:?} -> {back:?}"
                        );
                        let inside = match side {
                            Side::Left => (RETURN_INSET, a),
                            Side::Right => (1919 - RETURN_INSET, a),
                            Side::Top => (a, RETURN_INSET),
                            Side::Bottom => (a, 1079 - RETURN_INSET),
                        };
                        if slack == 0 {
                            assert_eq!(back, inside, "{layout:?} {client:?} {v:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn step_clamps_and_reports_the_border_crossed() {
        assert_eq!(
            step(CLIENT, (0, 10), -1, 0),
            Step::Cross(Side::Left, (0, 10))
        );
        assert_eq!(step(CLIENT, (5, 10), -5, 0), Step::Move(0, 10));
        assert_eq!(
            step(CLIENT, (2559, 10), 50, 3),
            Step::Cross(Side::Right, (2559, 13))
        );
        assert_eq!(
            step(CLIENT, (100, 0), 0, -9),
            Step::Cross(Side::Top, (100, 0))
        );
        assert_eq!(step(CLIENT, (100, 1430), 3, 9), Step::Move(103, 1439));
        assert_eq!(
            step(CLIENT, (100, 1430), 3, 100),
            Step::Cross(Side::Bottom, (103, 1439))
        );
        assert_eq!(step(CLIENT, (10, 10), 0, 0), Step::Same);
        // Past a corner: left or right wins.
        assert_eq!(
            step(CLIENT, (0, 0), -1, -1),
            Step::Cross(Side::Left, (0, 0))
        );
    }

    #[test]
    fn step_does_not_overflow() {
        assert_eq!(
            step(CLIENT, (i32::MAX, 0), i32::MAX, 0),
            Step::Cross(Side::Right, (2559, 0))
        );
        assert_eq!(
            step(CLIENT, (0, 0), i32::MIN, 0),
            Step::Cross(Side::Left, (0, 0))
        );
    }

    #[test]
    fn border_pixels_and_the_whole_screen() {
        assert_eq!(border_pixel(Side::Left, SMALL, 5), (0, 5));
        assert_eq!(border_pixel(Side::Right, SMALL, 5), (1279, 5));
        assert_eq!(border_pixel(Side::Top, SMALL, 5), (5, 0));
        assert_eq!(border_pixel(Side::Bottom, SMALL, 5), (5, 719));
        assert_eq!(whole(SMALL).monitor.width(), 1280);
        assert_eq!(whole(SMALL).desk.height(), 720);
    }
}
