//! Screen geometry for switching between the server and the client screen.

use crate::Side;

/// Screen rectangle in pixels; `right` and `bottom` are exclusive (like Win32 `RECT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    /// The pixel inside the rectangle closest to (x, y).
    pub fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        (
            x.clamp(self.left, (self.right - 1).max(self.left)),
            y.clamp(self.top, (self.bottom - 1).max(self.top)),
        )
    }
}

/// Client screen size in client pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub w: i32,
    pub h: i32,
}

/// How far inside the edge the server cursor is put back on `Leave`.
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

/// Scales `v` in `0..from` to `0..to`, keeping it inside `0..to`.
fn scale(v: i32, from: i32, to: i32) -> i32 {
    if from <= 0 || to <= 0 {
        return 0;
    }
    let s = i64::from(v) * i64::from(to) / i64::from(from);
    s.clamp(0, i64::from(to) - 1) as i32
}

/// Client position for a server cursor at (x, y) on the `side` edge of `monitor`.
/// The coordinate along the edge is scaled by the monitor and client sizes.
pub fn enter_point(side: Side, x: i32, y: i32, monitor: Rect, client: Size) -> (i32, i32) {
    let along_y = scale(y - monitor.top, monitor.height(), client.h);
    let along_x = scale(x - monitor.left, monitor.width(), client.w);
    match side {
        Side::Right => (0, along_y),
        Side::Left => (client.w - 1, along_y),
        Side::Bottom => (along_x, 0),
        Side::Top => (along_x, client.h - 1),
    }
}

/// Server position just inside the edge pixel `pin` where the cursor left.
pub fn return_point(side: Side, pin: (i32, i32)) -> (i32, i32) {
    let (x, y) = pin;
    match side {
        Side::Right => (x - RETURN_INSET, y),
        Side::Left => (x + RETURN_INSET, y),
        Side::Bottom => (x, y - RETURN_INSET),
        Side::Top => (x, y + RETURN_INSET),
    }
}

/// Result of moving the virtual cursor on the client screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Move(i32, i32),
    Same,
    /// The cursor crossed the client border that faces the server.
    Leave,
}

/// Adds (dx, dy) to the virtual cursor `v` on a client screen that sits on `side`
/// of the server.
pub fn step(side: Side, client: Size, v: (i32, i32), dx: i32, dy: i32) -> Step {
    let nx = i64::from(v.0) + i64::from(dx);
    let ny = i64::from(v.1) + i64::from(dy);
    let max_x = i64::from(client.w) - 1;
    let max_y = i64::from(client.h) - 1;
    let crossed = match side {
        Side::Right => nx < 0,
        Side::Left => nx > max_x,
        Side::Bottom => ny < 0,
        Side::Top => ny > max_y,
    };
    if crossed {
        return Step::Leave;
    }
    let x = nx.clamp(0, max_x.max(0)) as i32;
    let y = ny.clamp(0, max_y.max(0)) as i32;
    if (x, y) == v {
        Step::Same
    } else {
        Step::Move(x, y)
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

    #[test]
    fn enter_scales_along_the_edge() {
        assert_eq!(enter_point(Side::Right, 1919, 540, MON, CLIENT), (0, 720));
        assert_eq!(enter_point(Side::Left, 0, 0, MON, CLIENT), (2559, 0));
        assert_eq!(enter_point(Side::Left, 0, 1079, MON, CLIENT), (2559, 1438));
        assert_eq!(enter_point(Side::Bottom, 960, 1079, MON, CLIENT), (1280, 0));
        assert_eq!(enter_point(Side::Top, 1919, 0, MON, CLIENT), (2558, 1439));
        let offset = Rect {
            left: 1920,
            top: 100,
            right: 3840,
            bottom: 1180,
        };
        assert_eq!(enter_point(Side::Right, 3839, 100, offset, CLIENT), (0, 0));
    }

    #[test]
    fn return_point_is_inside_the_edge() {
        assert_eq!(return_point(Side::Right, (1919, 300)), (1917, 300));
        assert_eq!(return_point(Side::Left, (0, 300)), (2, 300));
        assert_eq!(return_point(Side::Top, (5, 0)), (5, 2));
        assert_eq!(return_point(Side::Bottom, (5, 1079)), (5, 1077));
    }

    #[test]
    fn step_clamps_and_leaves_on_the_server_side_only() {
        // Client on the right: its left border faces the server.
        assert_eq!(step(Side::Right, CLIENT, (0, 10), -1, 0), Step::Leave);
        assert_eq!(step(Side::Right, CLIENT, (5, 10), -5, 0), Step::Move(0, 10));
        assert_eq!(step(Side::Right, CLIENT, (2559, 10), 50, 0), Step::Same);
        assert_eq!(step(Side::Right, CLIENT, (100, 0), 0, -9), Step::Same);
        assert_eq!(
            step(Side::Right, CLIENT, (100, 1430), 3, 100),
            Step::Move(103, 1439)
        );
        // Client on the left: its right border faces the server.
        assert_eq!(step(Side::Left, CLIENT, (2559, 10), 1, 0), Step::Leave);
        assert_eq!(step(Side::Left, CLIENT, (0, 10), -10, 0), Step::Same);
        // Client below: its top border faces the server.
        assert_eq!(step(Side::Bottom, CLIENT, (10, 0), 0, -1), Step::Leave);
        assert_eq!(step(Side::Bottom, CLIENT, (10, 1439), 0, 5), Step::Same);
        // Client above: its bottom border faces the server.
        assert_eq!(step(Side::Top, CLIENT, (10, 1439), 0, 1), Step::Leave);
        assert_eq!(step(Side::Top, CLIENT, (10, 0), 0, -1), Step::Same);
    }

    #[test]
    fn step_does_not_overflow() {
        assert_eq!(
            step(Side::Left, CLIENT, (i32::MAX, 0), i32::MAX, 0),
            Step::Leave
        );
        assert_eq!(
            step(Side::Right, CLIENT, (2559, 0), i32::MAX, 0),
            Step::Same
        );
    }
}
