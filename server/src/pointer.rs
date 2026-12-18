//! Where the local cursor is held while remote: put there once, on entering,
//! then kept there because the low-level hook swallows every mouse move. The
//! moves themselves are read from Raw Input, in device counts; the cursor
//! positions the hook reports would mostly not change for the small moves of
//! a high polling rate mouse. The anchor is the middle of a monitor.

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
    fn the_anchor_is_held_and_released() {
        let mut a = Anchor::default();
        assert_eq!(a.held(), None);
        a.hold((960, 540));
        assert_eq!(a.held(), Some((960, 540)));
        a.release();
        assert_eq!(a.held(), None);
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
