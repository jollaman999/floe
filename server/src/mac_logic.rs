//! The parts of the macOS capture that need no macOS calls, so their tests
//! run on every platform: key codes for the engine, modifier state from event
//! flags, buttons, wheel, screen geometry and the calls for the server sink.

use proto::mac_keys;
use proto::{
    BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, SUBPIXELS, WHEEL_DELTA,
};

use crate::edge::Rect;
use crate::engine::{Out, key_bit};
use crate::keymap;
use crate::sink::ServerSink;

/// macOS virtual key code of Caps Lock.
pub const KEY_CAPS_LOCK: u16 = 0x39;
/// macOS virtual key code of Escape.
pub const KEY_ESCAPE: u16 = 0x35;

/// The engine takes keys as the Windows low-level hook reports them: a
/// virtual key that tells keys apart, and a scan code it turns into an evdev
/// code. This gives a macOS key the same shape: the scan code (and extended
/// flag) that `keymap::to_evdev` maps to the key's evdev code, and a virtual
/// key that no Windows key uses, unique for each macOS key. The keys the
/// engine knows only by their Windows virtual key (Scroll Lock, which leaves
/// the client, Pause, Num Lock, Print Screen and the Korean keys) get that
/// virtual key. Keys with no evdev code, or none the engine can reach (F16 to
/// F20, keypad =, the JIS keys), get a scan code of 0: the engine swallows
/// them while remote and sends nothing.
pub fn engine_key(keycode: u16) -> (u32, u32, bool) {
    let none = (0x2_0000 | u32::from(keycode), 0, false);
    let Some(code) = mac_keys::mac_to_evdev(keycode) else {
        return none;
    };
    let own = 0x1_0000 | code;
    match code {
        70 => (keymap::VK_SCROLL, 0x46, false),
        keymap::KEY_HANGEUL => (keymap::VK_HANGUL, 0, false),
        keymap::KEY_HANJA => (keymap::VK_HANJA, 0, false),
        119 => (0x13, 0, false), // VK_PAUSE
        69 => (0x90, 0, false),  // VK_NUMLOCK
        99 => (0x2C, 0, false),  // VK_SNAPSHOT
        1..=0x53 => (own, code, false),
        86 => (own, 0x56, false),
        87 => (own, 0x57, false),
        88 => (own, 0x58, false),
        _ => match extended_scan(code) {
            Some(scan) => (own, scan, true),
            None => none,
        },
    }
}

/// The extended set 1 scan code of an evdev code, for the keys
/// `keymap::to_evdev` knows by one.
fn extended_scan(code: u32) -> Option<u32> {
    Some(match code {
        96 => 0x1C,  // keypad Enter
        97 => 0x1D,  // right Control
        98 => 0x35,  // keypad /
        100 => 0x38, // right Alt
        102 => 0x47, // Home
        103 => 0x48, // Up
        104 => 0x49, // Page Up
        105 => 0x4B, // Left
        106 => 0x4D, // Right
        107 => 0x4F, // End
        108 => 0x50, // Down
        109 => 0x51, // Page Down
        110 => 0x52, // Insert
        111 => 0x53, // Delete
        113 => 0x20, // mute
        114 => 0x2E, // volume down
        115 => 0x30, // volume up
        125 => 0x5B, // left Meta
        126 => 0x5C, // right Meta
        127 => 0x5D, // menu
        _ => return None,
    })
}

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

/// `(key code, its own bit, the other key's bit, the modifier bit)`.
const MODIFIERS: [(u16, u64, u64, u64); 8] = [
    (0x38, FLAG_LEFT_SHIFT, FLAG_RIGHT_SHIFT, FLAG_SHIFT),
    (0x3C, FLAG_RIGHT_SHIFT, FLAG_LEFT_SHIFT, FLAG_SHIFT),
    (0x3B, FLAG_LEFT_CONTROL, FLAG_RIGHT_CONTROL, FLAG_CONTROL),
    (0x3E, FLAG_RIGHT_CONTROL, FLAG_LEFT_CONTROL, FLAG_CONTROL),
    (0x3A, FLAG_LEFT_OPTION, FLAG_RIGHT_OPTION, FLAG_OPTION),
    (0x3D, FLAG_RIGHT_OPTION, FLAG_LEFT_OPTION, FLAG_OPTION),
    (0x37, FLAG_LEFT_COMMAND, FLAG_RIGHT_COMMAND, FLAG_COMMAND),
    (0x36, FLAG_RIGHT_COMMAND, FLAG_LEFT_COMMAND, FLAG_COMMAND),
];

/// A modifier key reports itself in a flags-changed event: whether the key
/// `keycode` is down now that the flags are `flags`. `None` for keys that are
/// not one of the eight modifiers (Caps Lock and Fn included). The key's own
/// bit decides; an event without either key's bit of the pair (made by a
/// program rather than a keyboard) falls back to the modifier bit.
pub fn modifier_down(keycode: u16, flags: u64) -> Option<bool> {
    let &(_, own, other, any) = MODIFIERS.iter().find(|m| m.0 == keycode)?;
    if flags & (own | other) != 0 {
        return Some(flags & own != 0);
    }
    Some(flags & any != 0)
}

/// The modifier keys down that `flags` tell of, and all there are, one bit
/// for each evdev code (`engine::key_bit`).
pub fn modifiers_down(flags: u64) -> (u128, u128) {
    MODIFIERS.iter().fold((0, 0), |(down, all), m| {
        let bit = mac_keys::mac_to_evdev(m.0).map_or(0, key_bit);
        let is_down = modifier_down(m.0, flags) == Some(true);
        (if is_down { down | bit } else { down }, all | bit)
    })
}

/// `BUTTON_*` for a macOS mouse button number (kCGMouseEventButtonNumber).
pub fn button_of(number: i64) -> Option<u8> {
    Some(match number {
        0 => BUTTON_LEFT,
        1 => BUTTON_RIGHT,
        2 => BUTTON_MIDDLE,
        3 => BUTTON_BACK,
        4 => BUTTON_FORWARD,
        _ => return None,
    })
}

/// The macOS mouse button number of `BUTTON_*`: the other way from
/// [`button_of`].
pub fn button_number(button: u8) -> Option<i64> {
    (0..=4).find(|&n| button_of(n) == Some(button))
}

/// A call for the server sink, handed on once the cursor is where the event
/// that made it left it: the sink's drag begins under the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SinkCall {
    /// `Out::SinkStart`.
    Start {
        id: u64,
        names: Vec<String>,
        buttons: u32,
    },
    /// `Out::SinkUp`.
    Up(u8),
    /// The cursor went over to a client: a drop the sink still holds would
    /// land on the server wherever the cursor is when its files come.
    Leave,
    /// Escape went down on the server.
    Escape,
}

impl SinkCall {
    /// The call `out` makes, if any.
    pub(crate) fn of(out: &Out) -> Option<SinkCall> {
        match out {
            Out::SinkStart { id, names, buttons } => Some(SinkCall::Start {
                id: *id,
                names: names.clone(),
                buttons: *buttons,
            }),
            Out::SinkUp(button) => Some(SinkCall::Up(*button)),
            Out::Entered { .. } => Some(SinkCall::Leave),
            Out::Send(_) | Out::Motion(..) | Out::Target(_) | Out::Left { .. } => None,
        }
    }

    /// The call of key `keycode` going down or up while the cursor is on a
    /// client (`remote`) or not: macOS ends its drag at Escape, and the
    /// sink's drag has to end with it.
    pub(crate) fn of_key(keycode: u16, down: bool, remote: bool) -> Option<SinkCall> {
        (keycode == KEY_ESCAPE && down && !remote).then_some(SinkCall::Escape)
    }

    pub(crate) fn hand_on(self, sink: &dyn ServerSink) {
        match self {
            SinkCall::Start { id, names, buttons } => sink.start(id, names, buttons),
            SinkCall::Up(button) => sink.up(button),
            SinkCall::Leave => sink.leave(),
            SinkCall::Escape => sink.escape(),
        }
    }
}

/// Wheel for `Msg::Wheel` from a scroll event's line deltas
/// (kCGScrollWheelEventFixedPtDeltaAxis1 and 2): positive axis 1 is up and
/// positive axis 2 is left, while the message has positive dx to the right.
/// What rounding to whole units leaves is kept for the next event.
#[derive(Debug, Default, Clone, Copy)]
pub struct WheelUnits {
    x: f64,
    y: f64,
}

impl WheelUnits {
    pub fn take(&mut self, axis1: f64, axis2: f64) -> (i32, i32) {
        let units = |rest: &mut f64, lines: f64| {
            let sum = *rest + lines * f64::from(WHEEL_DELTA);
            // Ties to even, so a notch is 120 with any rest.
            let whole = sum.round_ties_even();
            *rest = sum - whole;
            whole as i32
        };
        (units(&mut self.x, -axis2), units(&mut self.y, axis1))
    }
}

/// Turns the fractional mouse deltas of the events (kCGMouseEventDeltaX and
/// Y read as doubles) into 1/[`SUBPIXELS`] of a pixel, keeping the remainder.
#[derive(Debug, Default, Clone, Copy)]
pub struct Accum {
    x: f64,
    y: f64,
}

impl Accum {
    pub fn take(&mut self, dx: f64, dy: f64) -> (i32, i32) {
        self.x += dx * f64::from(SUBPIXELS);
        self.y += dy * f64::from(SUBPIXELS);
        let (ix, iy) = (self.x.trunc(), self.y.trunc());
        self.x -= ix;
        self.y -= iy;
        (ix as i32, iy as i32)
    }
}

/// Takes the jump of the cursor put elsewhere out of the mouse deltas. macOS
/// counts a delta from where the last event had the cursor, so that of the
/// first event after it was put elsewhere holds the way there as well (measured
/// on macOS 15): a cursor that went over at the right edge and was put in the
/// middle of the monitor would go left by half its width, back over the border
/// it came in at.
#[derive(Debug, Default, Clone, Copy)]
pub struct Jump {
    /// Where the last mouse move had the cursor.
    last: (f64, f64),
    /// Where the cursor was put, until a mouse move starts from there.
    put: Option<(f64, f64)>,
}

impl Jump {
    /// The cursor is put at `at`.
    pub fn put(&mut self, at: (i32, i32)) {
        self.put = Some((f64::from(at.0), f64::from(at.1)));
    }

    /// Notes a mouse move with the cursor at `at`, and gives the mouse's own
    /// part of its delta (`dx`, `dy`).
    pub fn own(&mut self, at: (f64, f64), (dx, dy): (f64, f64)) -> (f64, f64) {
        let from = std::mem::replace(&mut self.last, at);
        let far = |p: (f64, f64)| (p.0 - at.0).hypot(p.1 - at.1);
        match self.put {
            // An event made before the cursor was put has it near `from`.
            Some(p) if far(p) <= far(from) => {
                self.put = None;
                (dx - (p.0 - from.0), dy - (p.1 - from.1))
            }
            _ => (dx, dy),
        }
    }
}

/// The bounding box of `monitors`.
pub fn desktop(monitors: &[Rect]) -> Option<Rect> {
    let first = *monitors.first()?;
    Some(monitors.iter().fold(first, |a, m| Rect {
        left: a.left.min(m.left),
        top: a.top.min(m.top),
        right: a.right.max(m.right),
        bottom: a.bottom.max(m.bottom),
    }))
}

/// The monitor holding (x, y), or the nearest one.
pub fn monitor_at(monitors: &[Rect], (x, y): (i32, i32)) -> Option<Rect> {
    monitors.iter().copied().min_by_key(|m| {
        let (cx, cy) = m.clamp(x, y);
        let (dx, dy) = (i64::from(cx - x), i64::from(cy - y));
        dx * dx + dy * dy
    })
}

/// Size of the monitor the cursor left the server by at `at`, in the units
/// the capture measures moves in, for
/// [`crate::engine::Engine::set_source_size`].
pub fn source_size(monitors: &[Rect], at: (i32, i32)) -> Option<(u32, u32)> {
    let m = monitor_at(monitors, at)?;
    Some((m.width().max(0) as u32, m.height().max(0) as u32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Engine, LeaveReason};
    use proto::Msg;
    use std::path::PathBuf;
    use std::sync::Mutex;

    #[test]
    fn event_flags_tell_which_modifier_keys_are_down() {
        let of = |flags| modifiers_down(flags).0;
        assert_eq!(of(0), 0);
        assert_eq!(of(FLAG_CONTROL | FLAG_RIGHT_CONTROL), key_bit(97));
        assert_eq!(
            of(FLAG_OPTION | FLAG_LEFT_OPTION | FLAG_COMMAND | FLAG_LEFT_COMMAND),
            key_bit(56) | key_bit(125)
        );
        let all = [29, 97, 56, 100, 42, 54, 125, 126].map(key_bit);
        assert_eq!(modifiers_down(0).1, all.iter().fold(0, |a, b| a | b));
    }

    #[test]
    fn every_reachable_key_comes_out_of_the_engine_as_its_evdev_code() {
        let unreachable = [0x40, 0x4F, 0x50, 0x51, 0x5A, 0x5D, 0x5E, 0x5F, 0x6A];
        let mut vks = Vec::new();
        for (mac, evdev) in mac_keys::pairs() {
            let (vk, scan, ext) = engine_key(mac);
            vks.push(vk);
            let want = (!unreachable.contains(&mac)).then_some(evdev);
            assert_eq!(keymap::to_evdev(vk, scan, ext), want, "mac {mac:#x}");
            assert!(!keymap::is_fake_shift(scan, ext), "mac {mac:#x}");
        }
        let n = vks.len();
        vks.sort_unstable();
        vks.dedup();
        assert_eq!(vks.len(), n, "the engine tells keys apart by virtual key");
        // Fn has no evdev code.
        assert_eq!(keymap::to_evdev(engine_key(0x3F).0, 0, false), None);
    }

    fn entered() -> (Engine, Vec<Out>) {
        let (e, mut out) = crate::engine::tests::entered();
        out.clear();
        (e, out)
    }

    fn press(e: &mut Engine, mac: u16, down: bool, out: &mut Vec<Out>) -> bool {
        let (vk, scan, ext) = engine_key(mac);
        e.on_key(vk, scan, ext, down, out)
    }

    #[test]
    fn left_and_right_modifiers_reach_the_client_apart() {
        let (mut e, mut out) = entered();
        // Shift, Control, Option (Alt) and Command (Win), left then right.
        let keys = [0x38, 0x3C, 0x3B, 0x3E, 0x3A, 0x3D, 0x37, 0x36];
        for k in keys {
            assert!(press(&mut e, k, true, &mut out));
        }
        for k in keys {
            assert!(press(&mut e, k, false, &mut out));
        }
        let codes: Vec<(u32, bool)> = out
            .iter()
            .map(|o| match o {
                Out::Send(Msg::Key { code, down }) => (*code, *down),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        let evdev = [42, 54, 29, 97, 56, 100, 125, 126];
        let want: Vec<(u32, bool)> = evdev
            .iter()
            .map(|c| (*c, true))
            .chain(evdev.iter().map(|c| (*c, false)))
            .collect();
        assert_eq!(codes, want);
    }

    #[test]
    fn scroll_lock_from_a_mac_keyboard_leaves() {
        let (mut e, mut out) = entered();
        assert!(press(&mut e, 0x6B, true, &mut out));
        assert!(matches!(out.as_slice(), [Out::Left { .. }]));
        assert!(!e.is_remote());
    }

    #[test]
    fn keys_without_a_code_are_swallowed_silently() {
        let (mut e, mut out) = entered();
        assert!(press(&mut e, 0x3F, true, &mut out)); // Fn
        assert!(press(&mut e, 0x3F, false, &mut out));
        assert!(press(&mut e, 0x4F, true, &mut out)); // F18
        assert!(out.is_empty());
    }

    #[test]
    fn modifier_state_from_the_flags() {
        // Left Shift down, then right Shift down while left is held.
        assert_eq!(
            modifier_down(0x38, FLAG_SHIFT | FLAG_LEFT_SHIFT),
            Some(true)
        );
        let both = FLAG_SHIFT | FLAG_LEFT_SHIFT | FLAG_RIGHT_SHIFT;
        assert_eq!(modifier_down(0x3C, both), Some(true));
        // Left Shift up while right is still held: the modifier bit stays.
        assert_eq!(
            modifier_down(0x38, FLAG_SHIFT | FLAG_RIGHT_SHIFT),
            Some(false)
        );
        assert_eq!(modifier_down(0x3C, 0), Some(false));
        assert_eq!(
            modifier_down(0x3E, FLAG_CONTROL | FLAG_RIGHT_CONTROL),
            Some(true)
        );
        assert_eq!(
            modifier_down(0x3D, FLAG_OPTION | FLAG_RIGHT_OPTION),
            Some(true)
        );
        assert_eq!(
            modifier_down(0x37, FLAG_COMMAND | FLAG_LEFT_COMMAND),
            Some(true)
        );
        assert_eq!(
            modifier_down(0x36, FLAG_COMMAND | FLAG_LEFT_COMMAND),
            Some(false)
        );
        // Without the bits of a pair, the modifier bit decides.
        assert_eq!(modifier_down(0x3A, FLAG_OPTION), Some(true));
        assert_eq!(modifier_down(0x3A, 0), Some(false));
        assert_eq!(modifier_down(KEY_CAPS_LOCK, FLAG_SHIFT), None);
        assert_eq!(modifier_down(0x00, FLAG_SHIFT), None);
    }

    #[test]
    fn buttons_and_wheel() {
        assert_eq!(button_of(0), Some(BUTTON_LEFT));
        assert_eq!(button_of(1), Some(BUTTON_RIGHT));
        assert_eq!(button_of(2), Some(BUTTON_MIDDLE));
        assert_eq!(button_of(3), Some(BUTTON_BACK));
        assert_eq!(button_of(4), Some(BUTTON_FORWARD));
        assert_eq!(button_of(5), None);
        let mut w = WheelUnits::default();
        assert_eq!(w.take(1.0, 0.0), (0, WHEEL_DELTA));
        assert_eq!(w.take(-2.0, 0.0), (0, -2 * WHEEL_DELTA));
        assert_eq!(w.take(0.0, 1.0), (-WHEEL_DELTA, 0));
        assert_eq!(w.take(0.25, -0.5), (60, 30));
    }

    #[test]
    fn small_scrolls_add_up_and_leave_notches_whole() {
        // 0.36 units each.
        let mut w = WheelUnits::default();
        let mut sum = (0, 0);
        for _ in 0..1000 {
            let (dx, dy) = w.take(0.003, -0.003);
            sum = (sum.0 + dx, sum.1 + dy);
        }
        assert_eq!(sum, (360, 360));
        // A notch is a notch whatever is left before it, half a unit too.
        for rest in [0.5, -0.5, 0.49, 0.1, -0.3] {
            let mut w = WheelUnits::default();
            assert_eq!(w.take(rest / 120.0, 0.0), (0, 0));
            for n in [1, -1, 3, -2] {
                assert_eq!(w.take(f64::from(n), 0.0), (0, n * WHEEL_DELTA), "{rest}");
            }
        }
    }

    #[test]
    fn the_way_the_cursor_was_put_is_not_the_mouses() {
        let close = |(x, y): (f64, f64), (a, b): (f64, f64)| {
            assert!((x - a).abs() < 1.5 && (y - b).abs() < 1.5, "{x} {y}");
        };
        let mut j = Jump::default();
        // As measured: over at (447.5, 352), put at (960, 540).
        assert_eq!(j.own((447.5, 352.0), (6.0, 0.0)), (6.0, 0.0));
        j.put((960, 540));
        // An event made before that has the cursor where it was.
        assert_eq!(j.own((453.6, 352.0), (7.0, 0.0)), (7.0, 0.0));
        close(j.own((960.0, 540.0), (506.0, 188.0)), (0.0, 0.0));
        assert_eq!(j.own((960.0, 540.0), (6.0, 0.0)), (6.0, 0.0));
        // The same by the hotkey, over, back and over again before the mouse
        // moves: the event has the cursor a step from where it was put.
        j.own((1920.0, 606.0), (7.0, 6.0));
        j.put((960, 540));
        j.put((960, 540));
        close(j.own((953.8, 540.0), (-965.0, -65.0)), (-6.2, 0.0));
        assert_eq!(j.own((947.6, 540.0), (-7.0, 0.0)), (-7.0, 0.0));
        // Put where it is: all of it is the mouse's own.
        j.own((960.0, 540.0), (0.0, 0.0));
        j.put((960, 540));
        assert_eq!(j.own((951.0, 544.0), (-9.0, 4.0)), (-9.0, 4.0));
    }

    #[test]
    fn fractional_deltas_add_up_to_256ths_of_a_pixel() {
        // A 256th of a pixel.
        let p = 1.0 / 256.0;
        let mut a = Accum::default();
        assert_eq!(a.take(0.75 * p, -0.75 * p), (0, 0));
        assert_eq!(a.take(0.75 * p, -0.75 * p), (1, -1));
        assert_eq!(a.take(0.75, -0.5), (192, -128));
        // The remainder of 0.5 is still there.
        assert_eq!(a.take(0.25 * p, 0.0), (0, 0));
        assert_eq!(a.take(0.25 * p, 0.0), (1, 0));
        // A change of direction takes the remainder back first.
        let mut a = Accum::default();
        assert_eq!(a.take(1.5 * p, 0.0), (1, 0));
        assert_eq!(a.take(-p, 0.0), (0, 0));
        assert_eq!(a.take(-0.75 * p, 0.0), (-1, 0));
        // Whole deltas go through as they are.
        let mut a = Accum::default();
        assert_eq!(a.take(3.0, -7.0), (768, -1792));
    }

    const MAIN: Rect = Rect {
        left: 0,
        top: 0,
        right: 1440,
        bottom: 900,
    };
    const LEFT: Rect = Rect {
        left: -1920,
        top: -180,
        right: 0,
        bottom: 900,
    };

    #[test]
    fn edges_of_the_whole_desktop() {
        let mons = [MAIN, LEFT];
        assert_eq!(
            desktop(&mons),
            Some(Rect {
                left: -1920,
                top: -180,
                right: 1440,
                bottom: 900
            })
        );
        assert_eq!(monitor_at(&mons, (-5, 1000)), Some(LEFT));
        assert_eq!(monitor_at(&mons, (2000, 0)), Some(MAIN));
    }

    const SMALL: Rect = Rect {
        left: -1280,
        top: 0,
        right: 0,
        bottom: 720,
    };
    const BIG: Rect = Rect {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1440,
    };

    #[test]
    fn the_source_size_is_that_of_the_monitor_left_by() {
        let mons = [SMALL, BIG];
        assert_eq!(source_size(&mons, (-1, 700)), Some((1280, 720)));
        assert_eq!(source_size(&mons, (2559, 700)), Some((2560, 1440)));
        // Off every monitor: the nearest one.
        assert_eq!(source_size(&mons, (-5000, 100)), Some((1280, 720)));
        assert_eq!(source_size(&[], (0, 0)), None);
    }

    #[test]
    fn moves_from_a_monitor_half_the_client_size_go_twice_as_far() {
        // The client is 2560x1440.
        let (mut e, _) = entered();
        let at = |e: &Engine| e.virtual_cursor().unwrap();
        let (w, h) = source_size(&[SMALL, BIG], (-1, 360)).unwrap();
        e.set_source_size(w, h);
        let start = at(&e);
        e.on_raw_motion(100, 100, &mut Vec::new());
        assert_eq!(at(&e), (start.0 + 200, start.1 + 200));
        // The 2560x1440 monitor is the client's size: one to one.
        let (w, h) = source_size(&[SMALL, BIG], (2559, 360)).unwrap();
        e.set_source_size(w, h);
        let start = at(&e);
        e.on_raw_motion(100, 100, &mut Vec::new());
        assert_eq!(at(&e), (start.0 + 100, start.1 + 100));
        // Half a pixel each time adds up.
        e.set_source_size(w * 2, h * 2);
        let start = at(&e);
        for _ in 0..3 {
            e.on_raw_motion(1, 1, &mut Vec::new());
        }
        assert_eq!(at(&e), (start.0 + 1, start.1 + 1));
    }

    #[test]
    fn a_button_number_goes_back_to_its_button() {
        for b in [
            BUTTON_LEFT,
            BUTTON_RIGHT,
            BUTTON_MIDDLE,
            BUTTON_BACK,
            BUTTON_FORWARD,
        ] {
            let n = button_number(b).unwrap();
            assert_eq!(button_of(n), Some(b), "button {b}");
        }
        assert_eq!(button_number(BUTTON_LEFT), Some(0));
        assert_eq!(button_number(BUTTON_RIGHT), Some(1));
        assert_eq!(button_number(0), None);
        assert_eq!(button_number(BUTTON_FORWARD + 1), None);
    }

    #[test]
    fn the_sink_hears_of_its_drag_and_of_the_cursor_leaving() {
        let start = Out::SinkStart {
            id: 7,
            names: vec!["a.txt".into()],
            buttons: 1 << BUTTON_LEFT,
        };
        assert_eq!(
            SinkCall::of(&start),
            Some(SinkCall::Start {
                id: 7,
                names: vec!["a.txt".into()],
                buttons: 1 << BUTTON_LEFT,
            })
        );
        assert_eq!(
            SinkCall::of(&Out::SinkUp(BUTTON_RIGHT)),
            Some(SinkCall::Up(BUTTON_RIGHT))
        );
        let entered = Out::Entered {
            client: (0, 5),
            server: (1919, 5),
        };
        assert_eq!(SinkCall::of(&entered), Some(SinkCall::Leave));
        for other in [
            Out::Send(Msg::Leave),
            Out::Motion(1, 2, (0, 0)),
            Out::Target(3),
            Out::Left {
                reason: LeaveReason::Edge,
                warp: (0, 0),
            },
        ] {
            assert_eq!(SinkCall::of(&other), None, "{other:?}");
        }
    }

    #[test]
    fn only_escape_going_down_on_the_server_calls_the_sink_drag_off() {
        assert_eq!(
            SinkCall::of_key(KEY_ESCAPE, true, false),
            Some(SinkCall::Escape)
        );
        assert_eq!(SinkCall::of_key(KEY_ESCAPE, false, false), None);
        assert_eq!(SinkCall::of_key(KEY_ESCAPE, true, true), None);
        assert_eq!(SinkCall::of_key(KEY_CAPS_LOCK, true, false), None);
    }

    /// Records the calls of the server sink.
    #[derive(Default)]
    struct Heard(Mutex<Vec<String>>);

    impl Heard {
        fn put(&self, call: String) {
            self.0.lock().unwrap().push(call);
        }
    }

    impl crate::SinkFiles for Heard {
        fn files(&self, _id: u64, _paths: Vec<PathBuf>) {}
        fn coming(&self, _f: clip::files::Finished) {}
        fn cancel(&self, _id: u64) {}
    }

    impl ServerSink for Heard {
        fn start(&self, id: u64, names: Vec<String>, buttons: u32) {
            self.put(format!("start {id} {names:?} {buttons:#x}"));
        }
        fn up(&self, button: u8) {
            self.put(format!("up {button}"));
        }
        fn leave(&self) {
            self.put("leave".into());
        }
        fn escape(&self) {
            self.put("escape".into());
        }
    }

    #[test]
    fn each_call_reaches_the_sink_as_its_own() {
        let heard = Heard::default();
        for call in [
            SinkCall::Start {
                id: 9,
                names: vec!["d".into()],
                buttons: 1 << BUTTON_LEFT,
            },
            SinkCall::Up(BUTTON_LEFT),
            SinkCall::Escape,
            SinkCall::Leave,
        ] {
            call.hand_on(&heard);
        }
        assert_eq!(
            *heard.0.lock().unwrap(),
            [
                format!("start 9 [\"d\"] {:#x}", 1 << BUTTON_LEFT),
                format!("up {BUTTON_LEFT}"),
                "escape".to_string(),
                "leave".to_string(),
            ]
        );
    }
}
