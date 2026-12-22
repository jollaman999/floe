//! What the Windows injector sends, independent of the Windows API: absolute
//! positions as `SendInput` normalized coordinates, evdev keycodes as scan
//! codes, and [`Op`]s as `INPUT` records. Kept free of `windows-sys` so it is
//! tested on every platform; `win.rs` checks the flag values against the API.

use std::collections::BTreeSet;

use crate::inject::{BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, Cmd, Op, Rect, State};

pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
pub const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
pub const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
pub const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
pub const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
pub const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
pub const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
pub const MOUSEEVENTF_XDOWN: u32 = 0x0080;
pub const MOUSEEVENTF_XUP: u32 = 0x0100;
pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
pub const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
pub const MOUSEEVENTF_MOVE_NOCOALESCE: u32 = 0x2000;
pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
pub const XBUTTON1: u32 = 0x0001;
pub const XBUTTON2: u32 = 0x0002;

pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
pub const KEYEVENTF_KEYUP: u32 = 0x0002;
pub const KEYEVENTF_SCANCODE: u32 = 0x0008;

pub const VK_PAUSE: u16 = 0x13;
pub const VK_HANGUL: u16 = 0x15;
pub const VK_HANJA: u16 = 0x19;
pub const VK_SNAPSHOT: u16 = 0x2C;
pub const VK_NUMLOCK: u16 = 0x90;

/// The normalized absolute coordinate (0..=65535 across the virtual desktop)
/// that Windows turns into pixel `p`. Windows maps `n` to
/// `origin + floor(n * size / 65536)`, so the smallest `n` that lands on `p`
/// is `ceil((p - origin) * 65536 / size)`. Points off the desktop go to its edge.
pub fn normalize(p: i64, origin: i32, size: u32) -> i32 {
    if size == 0 {
        return 0;
    }
    let size = i64::from(size);
    let off = (p - i64::from(origin)).clamp(0, size - 1);
    let n = (off * 65536 + size - 1) / size;
    n.min(65535) as i32
}

/// How one key goes to `SendInput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinKey {
    /// A set 1 scan code, with the E0 prefix when `extended`.
    Scan { code: u16, extended: bool },
    /// A virtual key, for keys whose scan code is ambiguous or layout specific.
    Vk(u16),
}

/// The Windows key for a Linux evdev keycode: the reverse of the server's
/// keymap, so a key pressed on the server is the same physical key here.
pub fn win_key(code: u32) -> Option<WinKey> {
    let scan = |c: u16| {
        Some(WinKey::Scan {
            code: c,
            extended: false,
        })
    };
    let ext = |c: u16| {
        Some(WinKey::Scan {
            code: c,
            extended: true,
        })
    };
    match code {
        69 => Some(WinKey::Vk(VK_NUMLOCK)),
        // Non-extended set 1 codes up to 0x53 equal the evdev codes.
        1..=83 => scan(code as u16),
        86 => scan(0x56), // KEY_102ND
        87 => scan(0x57), // KEY_F11
        88 => scan(0x58), // KEY_F12
        96 => ext(0x1C),  // KEY_KPENTER
        97 => ext(0x1D),  // KEY_RIGHTCTRL
        98 => ext(0x35),  // KEY_KPSLASH
        99 => Some(WinKey::Vk(VK_SNAPSHOT)),
        100 => ext(0x38), // KEY_RIGHTALT
        102 => ext(0x47), // KEY_HOME
        103 => ext(0x48), // KEY_UP
        104 => ext(0x49), // KEY_PAGEUP
        105 => ext(0x4B), // KEY_LEFT
        106 => ext(0x4D), // KEY_RIGHT
        107 => ext(0x4F), // KEY_END
        108 => ext(0x50), // KEY_DOWN
        109 => ext(0x51), // KEY_PAGEDOWN
        110 => ext(0x52), // KEY_INSERT
        111 => ext(0x53), // KEY_DELETE
        113 => ext(0x20), // KEY_MUTE
        114 => ext(0x2E), // KEY_VOLUMEDOWN
        115 => ext(0x30), // KEY_VOLUMEUP
        119 => Some(WinKey::Vk(VK_PAUSE)),
        122 => Some(WinKey::Vk(VK_HANGUL)),
        123 => Some(WinKey::Vk(VK_HANJA)),
        125 => ext(0x5B), // KEY_LEFTMETA
        126 => ext(0x5C), // KEY_RIGHTMETA
        127 => ext(0x5D), // KEY_COMPOSE
        163 => ext(0x19), // KEY_NEXTSONG
        164 => ext(0x22), // KEY_PLAYPAUSE
        165 => ext(0x10), // KEY_PREVIOUSSONG
        166 => ext(0x24), // KEY_STOPCD
        _ => None,
    }
}

/// One `INPUT` record for `SendInput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Mouse {
        dx: i32,
        dy: i32,
        data: u32,
        flags: u32,
    },
    Key {
        vk: u16,
        scan: u16,
        flags: u32,
    },
}

/// Appends the records for `op` to `out`; false (nothing appended) for a key
/// or button with no Windows mapping. `desk` is the virtual desktop.
pub fn inputs_of(op: &Op, desk: &Rect, out: &mut Vec<Input>) -> bool {
    let mouse = |data: u32, flags: u32| Input::Mouse {
        dx: 0,
        dy: 0,
        data,
        flags,
    };
    match *op {
        Op::MoveTo { x, y } => out.push(Input::Mouse {
            dx: normalize(x.round() as i64, desk.x, desk.w),
            dy: normalize(y.round() as i64, desk.y, desk.h),
            data: 0,
            flags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        }),
        Op::Button { code, down } => {
            let (data, pressed, released) = match code {
                BTN_LEFT => (0, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                BTN_RIGHT => (0, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                BTN_MIDDLE => (0, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                BTN_SIDE => (XBUTTON1, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP),
                BTN_EXTRA => (XBUTTON2, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP),
                _ => return false,
            };
            out.push(mouse(data, if down { pressed } else { released }));
        }
        // `Op::Scroll` is positive down / right; Windows wheel data is
        // positive up (away from the user) and positive right.
        Op::Scroll { dx, dy } => {
            if dy != 0 {
                out.push(mouse(dy.saturating_neg() as u32, MOUSEEVENTF_WHEEL));
            }
            if dx != 0 {
                out.push(mouse(dx as u32, MOUSEEVENTF_HWHEEL));
            }
        }
        Op::Key { code, down } => {
            let up = if down { 0 } else { KEYEVENTF_KEYUP };
            out.push(match win_key(code) {
                Some(WinKey::Scan { code, extended }) => Input::Key {
                    vk: 0,
                    scan: code,
                    flags: KEYEVENTF_SCANCODE
                        | up
                        | if extended { KEYEVENTF_EXTENDEDKEY } else { 0 },
                },
                Some(WinKey::Vk(vk)) => Input::Key {
                    vk,
                    scan: 0,
                    flags: up,
                },
                None => return false,
            });
        }
    }
    true
}

/// `input` as a move of a stroke drawn with a button held: Windows then
/// does not merge it with the moves before it into one mouse message to the
/// window under the cursor, so a paint program gets every position. Other
/// records are returned as they are.
pub fn uncoalesced(input: Input) -> Input {
    match input {
        Input::Mouse {
            dx,
            dy,
            data,
            flags,
        } if flags & MOUSEEVENTF_MOVE != 0 => Input::Mouse {
            dx,
            dy,
            data,
            flags: flags | MOUSEEVENTF_MOVE_NOCOALESCE,
        },
        other => other,
    }
}

/// [`State`] plus key repeat: Windows does not repeat an injected key that is
/// held (the keyboard does that), so the server's autorepeat presses of a key
/// already down are passed on instead of dropped.
pub struct Repeating {
    pub state: State,
    held: BTreeSet<u32>,
    /// Repeat presses passed on.
    pub repeats: u64,
}

impl Repeating {
    pub fn new(state: State) -> Repeating {
        Repeating {
            state,
            held: BTreeSet::new(),
            repeats: 0,
        }
    }

    pub fn handle(&mut self, cmd: Cmd, out: &mut Vec<Op>) {
        if let Cmd::Key { code, down: true } = cmd
            && self.state.entered()
            && self.held.contains(&code)
        {
            self.repeats += 1;
            out.push(Op::Key { code, down: true });
            return;
        }
        let from = out.len();
        self.state.handle(cmd, out);
        for op in &out[from..] {
            if let Op::Key { code, down } = *op {
                if down {
                    self.held.insert(code);
                } else {
                    self.held.remove(&code);
                }
            }
        }
    }

    /// [`Repeating::handle`] off this side's turn (the input helper
    /// while the input is the user's client's): nothing is pressed, so
    /// nothing pressed now is held either, and only the releases of what was
    /// held go out. The server's release of a click that brought a window of
    /// the user's to the front comes after the turn ended, and the end of
    /// the connection lets go of the rest: only this side can let go of what
    /// it pressed.
    pub fn handle_paused(&mut self, cmd: Cmd, out: &mut Vec<Op>) {
        if matches!(
            cmd,
            Cmd::Key { down: true, .. } | Cmd::Button { down: true, .. }
        ) {
            return;
        }
        let from = out.len();
        self.handle(cmd, out);
        let mut i = from;
        while i < out.len() {
            if matches!(
                out[i],
                Op::Key { down: false, .. } | Op::Button { down: false, .. }
            ) {
                i += 1;
            } else {
                out.remove(i);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inject::Screen;
    use proto::{BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, WHEEL_DELTA};

    /// The pixel Windows puts the cursor on for normalized `n`.
    fn pixel(n: i32, origin: i32, size: u32) -> i64 {
        i64::from(origin) + i64::from(n) * i64::from(size) / 65536
    }

    #[test]
    fn every_pixel_round_trips_through_normalize() {
        for (origin, size) in [
            (0, 1920),
            (0, 1080),
            (0, 2560),
            (0, 1600),
            (-1920, 3840),
            (-1280, 4480),
            (0, 7680),
            (-300, 1441),
            (0, 1),
            (0, 3),
        ] {
            let mut last = -1;
            for p in i64::from(origin)..i64::from(origin) + i64::from(size) {
                let n = normalize(p, origin, size);
                assert!((0..=65535).contains(&n), "{origin} {size} {p}: {n}");
                assert!(n > last, "{origin} {size} {p}: {n} after {last}");
                last = n;
                assert_eq!(pixel(n, origin, size), p, "{origin} {size} {p}: {n}");
                // Still the same pixel if Windows rounded instead of truncating
                // or divided by 65535.
                let exact = f64::from(n) * size as f64;
                assert_eq!(
                    (exact / 65536.0).round() as i64 + i64::from(origin),
                    p,
                    "round {origin} {size} {p}"
                );
                assert_eq!(
                    (exact / 65535.0).floor() as i64 + i64::from(origin),
                    p,
                    "65535 {origin} {size} {p}"
                );
            }
        }
    }

    #[test]
    fn normalize_ends_and_off_desk_points() {
        assert_eq!(normalize(0, 0, 1920), 0);
        assert_eq!(normalize(1, 0, 1920), 35); // ceil(65536 / 1920) = 35
        assert_eq!(normalize(1919, 0, 1920), 65502);
        assert_eq!(normalize(5000, 0, 1920), 65502);
        assert_eq!(normalize(-5, 0, 1920), 0);
        assert_eq!(normalize(-1920, -1920, 3840), 0);
        assert_eq!(normalize(0, -1920, 3840), 32768);
        assert_eq!(normalize(5, 0, 0), 0);
    }

    /// (evdev, scan, extended) as a US keyboard has them; the server keymap
    /// maps each scan code back to the same evdev code.
    const US: &[(u32, u16, bool)] = &[
        (1, 0x01, false),  // Esc
        (2, 0x02, false),  // 1
        (11, 0x0B, false), // 0
        (14, 0x0E, false), // Backspace
        (15, 0x0F, false), // Tab
        (16, 0x10, false), // Q
        (28, 0x1C, false), // Enter
        (29, 0x1D, false), // Left Ctrl
        (30, 0x1E, false), // A
        (42, 0x2A, false), // Left Shift
        (44, 0x2C, false), // Z
        (54, 0x36, false), // Right Shift, never with E0 (E0 36 is a fake shift)
        (55, 0x37, false), // keypad *
        (56, 0x38, false), // Left Alt
        (57, 0x39, false), // Space
        (58, 0x3A, false), // Caps Lock
        (59, 0x3B, false), // F1
        (68, 0x44, false), // F10
        (70, 0x46, false), // Scroll Lock
        (71, 0x47, false), // keypad 7
        (83, 0x53, false), // keypad .
        (86, 0x56, false), // 102nd key
        (87, 0x57, false), // F11
        (88, 0x58, false), // F12
        (96, 0x1C, true),  // keypad Enter
        (97, 0x1D, true),  // Right Ctrl
        (98, 0x35, true),  // keypad /
        (100, 0x38, true), // Right Alt
        (102, 0x47, true), // Home
        (103, 0x48, true), // Up
        (104, 0x49, true), // Page Up
        (105, 0x4B, true), // Left
        (106, 0x4D, true), // Right
        (107, 0x4F, true), // End
        (108, 0x50, true), // Down
        (109, 0x51, true), // Page Down
        (110, 0x52, true), // Insert
        (111, 0x53, true), // Delete
        (113, 0x20, true), // Mute
        (114, 0x2E, true), // Volume down
        (115, 0x30, true), // Volume up
        (125, 0x5B, true), // Left Win
        (126, 0x5C, true), // Right Win
        (127, 0x5D, true), // Menu
        (163, 0x19, true), // Next track
        (164, 0x22, true), // Play/Pause
        (165, 0x10, true), // Previous track
        (166, 0x24, true), // Stop
    ];

    #[test]
    fn keys_map_to_the_scan_codes_the_server_reads() {
        for &(evdev, code, extended) in US {
            assert_eq!(
                win_key(evdev),
                Some(WinKey::Scan { code, extended }),
                "evdev {evdev}"
            );
        }
    }

    #[test]
    fn ambiguous_and_korean_keys_go_as_virtual_keys() {
        assert_eq!(win_key(122), Some(WinKey::Vk(VK_HANGUL)));
        assert_eq!(win_key(123), Some(WinKey::Vk(VK_HANJA)));
        assert_eq!(win_key(119), Some(WinKey::Vk(VK_PAUSE)));
        assert_eq!(win_key(69), Some(WinKey::Vk(VK_NUMLOCK)));
        assert_eq!(win_key(99), Some(WinKey::Vk(VK_SNAPSHOT)));
        assert_eq!(win_key(0), None);
        assert_eq!(win_key(84), None);
        assert_eq!(win_key(0x110), None);
    }

    fn desk() -> Rect {
        Rect {
            x: -1920,
            y: 0,
            w: 3840,
            h: 1080,
        }
    }

    fn inputs(op: Op) -> Vec<Input> {
        let mut out = Vec::new();
        assert!(inputs_of(&op, &desk(), &mut out), "{op:?}");
        out
    }

    #[test]
    fn a_stroke_move_is_not_merged_and_nothing_else_changes() {
        let [moved] = inputs(Op::MoveTo { x: 0.0, y: 1079.0 })[..] else {
            panic!("one record");
        };
        assert_eq!(
            uncoalesced(moved),
            Input::Mouse {
                dx: 32768,
                dy: 65476,
                data: 0,
                flags: MOUSEEVENTF_MOVE
                    | MOUSEEVENTF_ABSOLUTE
                    | MOUSEEVENTF_VIRTUALDESK
                    | MOUSEEVENTF_MOVE_NOCOALESCE
            }
        );
        for op in [
            Op::Button {
                code: BTN_LEFT,
                down: true,
            },
            Op::Scroll { dx: 0, dy: 120 },
            Op::Key {
                code: 30,
                down: true,
            },
        ] {
            for input in inputs(op) {
                assert_eq!(uncoalesced(input), input, "{op:?}");
            }
        }
    }

    #[test]
    fn ops_become_input_records() {
        assert_eq!(
            inputs(Op::MoveTo { x: 0.0, y: 1079.0 }),
            [Input::Mouse {
                dx: 32768,
                dy: 65476,
                data: 0,
                flags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK
            }]
        );
        let button = |code, down| match inputs(Op::Button { code, down })[..] {
            [Input::Mouse { data, flags, .. }] => (data, flags),
            ref other => panic!("{other:?}"),
        };
        assert_eq!(button(BTN_LEFT, true), (0, MOUSEEVENTF_LEFTDOWN));
        assert_eq!(button(BTN_LEFT, false), (0, MOUSEEVENTF_LEFTUP));
        assert_eq!(button(BTN_RIGHT, true), (0, MOUSEEVENTF_RIGHTDOWN));
        assert_eq!(button(BTN_MIDDLE, false), (0, MOUSEEVENTF_MIDDLEUP));
        assert_eq!(button(BTN_SIDE, true), (XBUTTON1, MOUSEEVENTF_XDOWN));
        assert_eq!(button(BTN_EXTRA, false), (XBUTTON2, MOUSEEVENTF_XUP));
        assert!(!inputs_of(
            &Op::Button {
                code: 0x115,
                down: true
            },
            &desk(),
            &mut Vec::new()
        ));

        assert_eq!(
            inputs(Op::Key {
                code: 30,
                down: true
            }),
            [Input::Key {
                vk: 0,
                scan: 0x1E,
                flags: KEYEVENTF_SCANCODE
            }]
        );
        assert_eq!(
            inputs(Op::Key {
                code: 103,
                down: false
            }),
            [Input::Key {
                vk: 0,
                scan: 0x48,
                flags: KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP | KEYEVENTF_EXTENDEDKEY
            }]
        );
        assert_eq!(
            inputs(Op::Key {
                code: 122,
                down: false
            }),
            [Input::Key {
                vk: VK_HANGUL,
                scan: 0,
                flags: KEYEVENTF_KEYUP
            }]
        );
        assert!(!inputs_of(
            &Op::Key {
                code: 84,
                down: true
            },
            &desk(),
            &mut Vec::new()
        ));
    }

    #[test]
    fn wheel_up_from_the_server_is_positive_windows_wheel_data() {
        let screen = Screen::new(vec![desk()]).unwrap();
        let mut st = State::new(screen);
        let mut ops = Vec::new();
        st.handle(Cmd::Enter { x: 0, y: 0 }, &mut ops);
        // Server: dy positive = up, dx positive = right.
        st.handle(
            Cmd::Wheel {
                dx: -WHEEL_DELTA,
                dy: 2 * WHEEL_DELTA,
            },
            &mut ops,
        );
        let mut out = Vec::new();
        assert!(inputs_of(ops.last().unwrap(), &desk(), &mut out));
        assert_eq!(
            out,
            [
                Input::Mouse {
                    dx: 0,
                    dy: 0,
                    data: 240,
                    flags: MOUSEEVENTF_WHEEL
                },
                Input::Mouse {
                    dx: 0,
                    dy: 0,
                    data: (-120i32) as u32,
                    flags: MOUSEEVENTF_HWHEEL
                },
            ]
        );
    }

    #[test]
    fn server_buttons_reach_windows_x_buttons() {
        let mut st = State::new(Screen::new(vec![desk()]).unwrap());
        let mut ops = Vec::new();
        st.handle(Cmd::Enter { x: 0, y: 0 }, &mut ops);
        for button in [BUTTON_LEFT, BUTTON_BACK, BUTTON_FORWARD] {
            st.handle(Cmd::Button { button, down: true }, &mut ops);
        }
        let mut out = Vec::new();
        for op in &ops[1..] {
            assert!(inputs_of(op, &desk(), &mut out));
        }
        let got: Vec<(u32, u32)> = out
            .iter()
            .map(|i| match *i {
                Input::Mouse { data, flags, .. } => (data, flags),
                Input::Key { .. } => panic!("{i:?}"),
            })
            .collect();
        assert_eq!(
            got,
            [
                (0, MOUSEEVENTF_LEFTDOWN),
                (XBUTTON1, MOUSEEVENTF_XDOWN),
                (XBUTTON2, MOUSEEVENTF_XDOWN)
            ]
        );
    }

    #[test]
    fn held_keys_repeat_and_are_released_on_leave() {
        let mut r = Repeating::new(State::new(Screen::new(vec![desk()]).unwrap()));
        let key = |code, down| Cmd::Key { code, down };
        let mut ops = Vec::new();
        for c in [
            key(30, true), // before Enter: dropped
            Cmd::Enter { x: 0, y: 0 },
            key(30, true),
            key(30, true),
            key(30, true),
            key(30, false),
            key(30, false),
            key(42, true),
            key(42, true),
            Cmd::Leave,
            key(42, true),
        ] {
            r.handle(c, &mut ops);
        }
        let keys: Vec<(u32, bool)> = ops
            .iter()
            .filter_map(|o| match *o {
                Op::Key { code, down } => Some((code, down)),
                _ => None,
            })
            .collect();
        assert_eq!(
            keys,
            [
                (30, true),
                (30, true),
                (30, true),
                (30, false),
                (42, true),
                (42, true),
                (42, false),
            ]
        );
        assert_eq!(r.repeats, 3);
        assert_eq!(r.state.ignored.unmatched, 1);
        assert_eq!(r.state.ignored.outside, 2);
    }

    #[test]
    fn off_its_turn_nothing_is_pressed_and_what_was_held_is_let_go() {
        let mut r = Repeating::new(State::new(Screen::new(vec![desk()]).unwrap()));
        let key = |code, down| Cmd::Key { code, down };
        let left = |down| Cmd::Button {
            button: BUTTON_LEFT,
            down,
        };
        let mut ops = Vec::new();
        for c in [Cmd::Enter { x: 0, y: 0 }, key(42, true), left(true)] {
            r.handle(c, &mut ops);
        }
        ops.clear();
        // The turn ended with the left button and Shift held.
        for c in [
            Cmd::Motion(crate::inject::Pos::new(5, 5)),
            key(30, true),
            key(42, true),
            Cmd::Wheel { dx: 0, dy: 120 },
            left(false),
            key(30, false),
            Cmd::Button {
                button: proto::BUTTON_RIGHT,
                down: true,
            },
            Cmd::Disconnected,
        ] {
            r.handle_paused(c, &mut ops);
        }
        assert_eq!(
            ops,
            [
                Op::Button {
                    code: BTN_LEFT,
                    down: false
                },
                Op::Key {
                    code: 42,
                    down: false
                },
            ]
        );
        // What was pressed off its turn is not held when the turn comes back.
        ops.clear();
        for c in [Cmd::Enter { x: 0, y: 0 }, key(30, false), Cmd::Leave] {
            r.handle(c, &mut ops);
        }
        assert!(
            !ops.iter()
                .any(|o| matches!(o, Op::Key { .. } | Op::Button { .. })),
            "{ops:?}"
        );
    }
}
