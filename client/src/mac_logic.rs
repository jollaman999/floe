//! The parts of the macOS injector that need no macOS calls, so their tests
//! run on every platform: modifier flags, Control and Command swapped,
//! mouse buttons, double clicks and wheel lines.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use proto::WHEEL_DELTA;

use crate::inject::{BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE};

// CGEventFlags: one bit for each modifier, and one for each key of a pair
// (the NX_DEVICE* masks of IOLLEvent.h).
pub const FLAG_SHIFT: u64 = 0x0002_0000;
pub const FLAG_CONTROL: u64 = 0x0004_0000;
pub const FLAG_OPTION: u64 = 0x0008_0000;
pub const FLAG_COMMAND: u64 = 0x0010_0000;
pub const FLAG_LEFT_CONTROL: u64 = 0x0000_0001;
pub const FLAG_LEFT_SHIFT: u64 = 0x0000_0002;
pub const FLAG_RIGHT_SHIFT: u64 = 0x0000_0004;
pub const FLAG_LEFT_COMMAND: u64 = 0x0000_0008;
pub const FLAG_RIGHT_COMMAND: u64 = 0x0000_0010;
pub const FLAG_LEFT_OPTION: u64 = 0x0000_0020;
pub const FLAG_RIGHT_OPTION: u64 = 0x0000_0040;
pub const FLAG_RIGHT_CONTROL: u64 = 0x0000_2000;

/// The flags a held evdev modifier key adds: the modifier and its side.
fn modifier_flags(code: u32) -> Option<u64> {
    Some(match code {
        42 => FLAG_SHIFT | FLAG_LEFT_SHIFT,
        54 => FLAG_SHIFT | FLAG_RIGHT_SHIFT,
        29 => FLAG_CONTROL | FLAG_LEFT_CONTROL,
        97 => FLAG_CONTROL | FLAG_RIGHT_CONTROL,
        56 => FLAG_OPTION | FLAG_LEFT_OPTION,
        100 => FLAG_OPTION | FLAG_RIGHT_OPTION,
        125 => FLAG_COMMAND | FLAG_LEFT_COMMAND,
        126 => FLAG_COMMAND | FLAG_RIGHT_COMMAND,
        _ => return None,
    })
}

/// The modifier keys held down on this side, for the flags of the events
/// posted: a posted event carries the flags it is given, not the state of
/// the keys posted before it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Modifiers {
    held: BTreeSet<u32>,
}

impl Modifiers {
    /// Records a key event (evdev code); keys that are no modifier are ignored.
    pub fn update(&mut self, code: u32, down: bool) {
        if modifier_flags(code).is_none() {
            return;
        }
        if down {
            self.held.insert(code);
        } else {
            self.held.remove(&code);
        }
    }

    pub fn flags(&self) -> u64 {
        self.held
            .iter()
            .filter_map(|c| modifier_flags(*c))
            .fold(0, |a, f| a | f)
    }
}

const KEY_LEFTCTRL: u32 = 29;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_LEFTMETA: u32 = 125;
const KEY_RIGHTMETA: u32 = 126;

/// Whether Control and Command are swapped (`swap_control_command`), read
/// at each key so a change of the settings takes the next key.
static SWAP_CONTROL_COMMAND: AtomicBool = AtomicBool::new(false);

pub fn set_swap_control_command(on: bool) {
    SWAP_CONTROL_COMMAND.store(on, Ordering::Relaxed);
}

pub fn swap_control_command() -> bool {
    SWAP_CONTROL_COMMAND.load(Ordering::Relaxed)
}

/// The evdev key posted for `code`: with `swap`, Control and Command trade
/// places, left for left and right for right, so the Ctrl key of a Windows
/// or Linux keyboard does what Command does on a Mac (Ctrl+V pastes).
pub fn swapped_key(code: u32, swap: bool) -> u32 {
    if !swap {
        return code;
    }
    match code {
        KEY_LEFTCTRL => KEY_LEFTMETA,
        KEY_LEFTMETA => KEY_LEFTCTRL,
        KEY_RIGHTCTRL => KEY_RIGHTMETA,
        KEY_RIGHTMETA => KEY_RIGHTCTRL,
        other => other,
    }
}

/// The key each held key went down as, so it goes up as that key even when
/// the swap was turned on or off while it was held.
#[derive(Debug, Default)]
pub struct KeySwap {
    posted: BTreeMap<u32, u32>,
}

impl KeySwap {
    /// The evdev key to post for a press or release of `code`.
    pub fn key(&mut self, code: u32, down: bool, swap: bool) -> u32 {
        if down {
            *self
                .posted
                .entry(code)
                .or_insert_with(|| swapped_key(code, swap))
        } else {
            self.posted
                .remove(&code)
                .unwrap_or_else(|| swapped_key(code, swap))
        }
    }
}

/// How an evdev button is posted on macOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacButton {
    /// CGMouseButton, also the kCGMouseEventButtonNumber field.
    pub number: u32,
    /// CGEventType of a press, a release and a move while it is held.
    pub down: u32,
    pub up: u32,
    pub dragged: u32,
}

pub fn mac_button(code: u32) -> Option<MacButton> {
    let other = |number| MacButton {
        number,
        down: 25,
        up: 26,
        dragged: 27,
    };
    Some(match code {
        BTN_LEFT => MacButton {
            number: 0,
            down: 1,
            up: 2,
            dragged: 6,
        },
        BTN_RIGHT => MacButton {
            number: 1,
            down: 3,
            up: 4,
            dragged: 7,
        },
        BTN_MIDDLE => other(2),
        BTN_SIDE => other(3),
        BTN_EXTRA => other(4),
        _ => return None,
    })
}

/// Presses this close in time and place are a double (triple, ...) click.
pub const MULTI_CLICK_TIME: Duration = Duration::from_millis(500);
pub const MULTI_CLICK_DISTANCE: f64 = 4.0;

/// Counts clicks for kCGMouseEventClickState, which applications read to
/// tell a double click; posted events do not get it from the system.
#[derive(Debug, Default)]
pub struct Clicks {
    last: Option<(u32, (f64, f64), Instant)>,
    count: i64,
}

impl Clicks {
    /// A press of `button` at `at`; returns its click count.
    pub fn press(&mut self, button: u32, at: (f64, f64), now: Instant) -> i64 {
        let again = matches!(self.last, Some((b, p, t))
            if b == button
                && now.saturating_duration_since(t) <= MULTI_CLICK_TIME
                && (p.0 - at.0).abs() <= MULTI_CLICK_DISTANCE
                && (p.1 - at.1).abs() <= MULTI_CLICK_DISTANCE);
        self.count = if again { self.count + 1 } else { 1 };
        self.last = Some((button, at, now));
        self.count
    }

    /// The click count of the release that follows a press.
    pub fn current(&self) -> i64 {
        self.count.max(1)
    }
}

/// Turns wheel amounts (120 per notch, positive = down / right, as
/// `inject::Op::Scroll` has them) into whole lines for a scroll event:
/// axis 1 positive up, axis 2 positive left. What is left of a line is kept
/// for the next amount.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WheelLines {
    rest: (i32, i32),
}

impl WheelLines {
    /// `(axis 1, axis 2)` lines for the amount `(dx, dy)`.
    pub fn lines(&mut self, dx: i32, dy: i32) -> (i32, i32) {
        let v = self.rest.1.saturating_sub(dy);
        let h = self.rest.0.saturating_sub(dx);
        self.rest = (h % WHEEL_DELTA, v % WHEEL_DELTA);
        (v / WHEEL_DELTA, h / WHEEL_DELTA)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn left_and_right_modifiers_set_their_own_flags() {
        let mut m = Modifiers::default();
        m.update(42, true);
        assert_eq!(m.flags(), FLAG_SHIFT | FLAG_LEFT_SHIFT);
        m.update(54, true);
        assert_eq!(m.flags(), FLAG_SHIFT | FLAG_LEFT_SHIFT | FLAG_RIGHT_SHIFT);
        m.update(42, false);
        assert_eq!(m.flags(), FLAG_SHIFT | FLAG_RIGHT_SHIFT);
        m.update(54, false);
        assert_eq!(m.flags(), 0);
        for (code, want) in [
            (29, FLAG_CONTROL | FLAG_LEFT_CONTROL),
            (97, FLAG_CONTROL | FLAG_RIGHT_CONTROL),
            (56, FLAG_OPTION | FLAG_LEFT_OPTION),
            (100, FLAG_OPTION | FLAG_RIGHT_OPTION),
            (125, FLAG_COMMAND | FLAG_LEFT_COMMAND),
            (126, FLAG_COMMAND | FLAG_RIGHT_COMMAND),
        ] {
            let mut m = Modifiers::default();
            m.update(code, true);
            m.update(30, true); // A is no modifier
            assert_eq!(m.flags(), want, "evdev {code}");
        }
    }

    #[test]
    fn control_and_command_trade_places_only_when_swapped() {
        for (code, want) in [(29, 125), (125, 29), (97, 126), (126, 97)] {
            assert_eq!(swapped_key(code, true), want, "evdev {code}");
            assert_eq!(swapped_key(code, false), code, "evdev {code}");
        }
        // Shift, Option, A, V and Enter stay as they are.
        for code in [42, 54, 56, 100, 30, 47, 28] {
            assert_eq!(swapped_key(code, true), code, "evdev {code}");
            assert_eq!(swapped_key(code, false), code, "evdev {code}");
        }
    }

    #[test]
    fn ctrl_v_swapped_is_posted_with_the_command_flag() {
        const V: u32 = 47;
        for (swap, ctrl, flags) in [
            (true, 125, FLAG_COMMAND | FLAG_LEFT_COMMAND),
            (false, 29, FLAG_CONTROL | FLAG_LEFT_CONTROL),
        ] {
            let mut keys = KeySwap::default();
            let mut m = Modifiers::default();
            let mut post = |code, down| {
                let k = keys.key(code, down, swap);
                m.update(k, down);
                (k, m.flags())
            };
            assert_eq!(post(29, true), (ctrl, flags), "swap {swap}");
            assert_eq!(post(V, true), (V, flags), "swap {swap}");
            assert_eq!(post(V, false), (V, flags), "swap {swap}");
            assert_eq!(post(29, false), (ctrl, 0), "swap {swap}");
        }
        // Right Ctrl too.
        let mut keys = KeySwap::default();
        let mut m = Modifiers::default();
        m.update(keys.key(97, true, true), true);
        assert_eq!(m.flags(), FLAG_COMMAND | FLAG_RIGHT_COMMAND);
    }

    #[test]
    fn a_held_key_goes_up_as_the_key_it_went_down_as() {
        let mut keys = KeySwap::default();
        let mut m = Modifiers::default();
        m.update(keys.key(29, true, false), true);
        assert_eq!(m.flags(), FLAG_CONTROL | FLAG_LEFT_CONTROL);
        // Turned on while Ctrl is held: Control still goes up.
        let up = keys.key(29, false, true);
        assert_eq!(up, 29);
        m.update(up, false);
        assert_eq!(m.flags(), 0);
        // The next press takes the swap.
        assert_eq!(keys.key(29, true, true), 125);
        assert_eq!(keys.key(29, false, false), 125);
        // A release with no press before it is swapped as asked.
        assert_eq!(keys.key(126, false, true), 97);
    }

    #[test]
    fn buttons_map_to_mac_buttons_and_event_types() {
        assert_eq!(
            mac_button(BTN_LEFT).map(|b| (b.number, b.down, b.up, b.dragged)),
            Some((0, 1, 2, 6))
        );
        assert_eq!(
            mac_button(BTN_RIGHT).map(|b| (b.number, b.down, b.up, b.dragged)),
            Some((1, 3, 4, 7))
        );
        for (code, n) in [(BTN_MIDDLE, 2), (BTN_SIDE, 3), (BTN_EXTRA, 4)] {
            assert_eq!(
                mac_button(code),
                Some(MacButton {
                    number: n,
                    down: 25,
                    up: 26,
                    dragged: 27
                })
            );
        }
        assert_eq!(mac_button(0x115), None);
    }

    #[test]
    fn quick_presses_in_one_place_count_up() {
        let t = Instant::now();
        let mut c = Clicks::default();
        assert_eq!(c.current(), 1);
        assert_eq!(c.press(0, (10.0, 10.0), t), 1);
        assert_eq!(c.press(0, (11.0, 9.0), t + Duration::from_millis(200)), 2);
        assert_eq!(c.current(), 2);
        assert_eq!(c.press(0, (11.0, 9.0), t + Duration::from_millis(400)), 3);
        // Too late, too far, or another button: a new click.
        assert_eq!(c.press(0, (11.0, 9.0), t + Duration::from_millis(1000)), 1);
        assert_eq!(c.press(0, (30.0, 9.0), t + Duration::from_millis(1100)), 1);
        assert_eq!(c.press(1, (30.0, 9.0), t + Duration::from_millis(1200)), 1);
    }

    #[test]
    fn wheel_amounts_become_lines_and_keep_the_rest() {
        let mut w = WheelLines::default();
        // One notch down: one line on axis 1, negative (down).
        assert_eq!(w.lines(0, WHEEL_DELTA), (-1, 0));
        // Two notches up, one right.
        assert_eq!(w.lines(WHEEL_DELTA, -2 * WHEEL_DELTA), (2, -1));
        // Half notches add up to a line.
        assert_eq!(w.lines(0, -60), (0, 0));
        assert_eq!(w.lines(0, -60), (1, 0));
        assert_eq!(w.lines(-30, 0), (0, 0));
        assert_eq!(w.lines(-90, 0), (0, 1));
        assert_eq!(w, WheelLines::default());
    }
}
