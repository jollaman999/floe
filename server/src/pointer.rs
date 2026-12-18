//! Motion while remote, as Windows computes it: the local cursor is put at an
//! anchor once, on entering, and each mouse move the low-level hook sees is
//! swallowed, so the cursor stays there and the move's point is anchor + the
//! move after the pointer speed and "Enhance pointer precision" settings. The
//! hook sees every move of a high polling rate mouse, where Raw Input on the
//! same thread fell far behind. The anchor is the middle of a monitor so that
//! moves are not cut off at the border of the desktop.
//!
//! Absolute pointing devices (pen tablets, remote desktop, virtual machines)
//! report positions, not moves; they are not supported while remote.

use crate::edge::Rect;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    at: Option<(i32, i32)>,
}

impl Anchor {
    /// Holds the cursor at `at` from now on; the caller puts it there.
    pub fn hold(&mut self, at: (i32, i32)) {
        self.at = Some(at);
    }

    pub fn release(&mut self) {
        self.at = None;
    }

    pub fn held(&self) -> Option<(i32, i32)> {
        self.at
    }

    /// The move a hooked mouse move at `pt` stands for, `None` when the cursor
    /// is not held or `pt` is the anchor itself (no move, or the cursor being
    /// put there).
    pub fn delta(&self, pt: (i32, i32)) -> Option<(i32, i32)> {
        let at = self.at?;
        if pt == at {
            return None;
        }
        Some((pt.0 - at.0, pt.1 - at.1))
    }
}

/// Where to hold the cursor on `monitor`: its middle.
pub fn center(monitor: Rect) -> (i32, i32) {
    (
        monitor.left + monitor.width() / 2,
        monitor.top + monitor.height() / 2,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_are_measured_from_the_anchor() {
        let mut a = Anchor::default();
        assert_eq!(a.delta((5, 5)), None, "not held");
        a.hold((960, 540));
        assert_eq!(a.held(), Some((960, 540)));
        assert_eq!(a.delta((963, 538)), Some((3, -2)));
        assert_eq!(a.delta((-40, 1000)), Some((-1000, 460)));
        assert_eq!(a.delta((960, 540)), None, "our own warp to the anchor");
        a.release();
        assert_eq!(a.delta((963, 538)), None);
    }

    #[test]
    fn the_anchor_is_the_middle_of_the_monitor() {
        let main = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert_eq!(center(main), (960, 540));
        let left = Rect {
            left: -2560,
            top: -200,
            right: 0,
            bottom: 1240,
        };
        assert_eq!(center(left), (-1280, 520));
    }
}
