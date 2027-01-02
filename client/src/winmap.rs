//! What the Windows injector sends, independent of the Windows API: absolute
//! positions as `SendInput` normalized coordinates, evdev keycodes as scan
//! codes, and [`Op`]s as `INPUT` records. Kept free of `windows-sys` so it is
//! tested on every platform; `win.rs` checks the flag values against the API.

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::inject::{
    BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, Cmd, Keep, Op, Picked, Rect, State,
    evdev_button, off_segment, pick,
};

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

/// The virtual keys the number pad's keys give with Num Lock on, by scan
/// code: without it they are those of the keys apart.
const NUMPAD: [(u16, u16); 11] = [
    (0x47, 0x67),
    (0x48, 0x68),
    (0x49, 0x69),
    (0x4B, 0x64),
    (0x4C, 0x65),
    (0x4D, 0x66),
    (0x4F, 0x61),
    (0x50, 0x62),
    (0x51, 0x63),
    (0x52, 0x60),
    (0x53, 0x6E),
];

/// The buttons as evdev codes, with their virtual keys.
pub const BUTTONS: [(u32, u16); 5] = [
    (BTN_LEFT, 0x01),
    (BTN_RIGHT, 0x02),
    (BTN_MIDDLE, 0x04),
    (BTN_SIDE, 0x05),
    (BTN_EXTRA, 0x06),
];

/// Whether `code` (evdev) is a mouse button.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_button(code: u32) -> bool {
    BUTTONS.iter().any(|(c, _)| *c == code)
}

/// The evdev codes of the control, shift, alt and Windows keys.
const MODIFIERS: [u32; 8] = [29, 42, 54, 56, 97, 100, 125, 126];

/// How long after taking the input over a side looks at the keys and buttons
/// the other had (see [`leftovers`]): that side's own releases, on a
/// connection of their own, go in meanwhile.
const LEFTOVERS_AFTER: Duration = Duration::from_millis(250);

/// The keys and buttons the client's other connection had, evdev codes, each
/// with whether it was still held ([`Cmd::HoldsKey`]), and when to look at
/// them.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Default)]
pub struct Taken {
    presses: Vec<(u32, bool)>,
    at: Option<Instant>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Taken {
    /// The other side had `code`, still held or not, and it is `down` here now
    /// or not. What that side let go of and is up went in: looked at later, it
    /// could be down by a press that side has put in since.
    pub fn take(&mut self, code: u32, held: bool, down: bool, now: Instant) {
        self.presses.retain(|&(c, _)| c != code);
        if !held && !down {
            if self.presses.is_empty() {
                self.at = None;
            }
            return;
        }
        self.presses.push((code, held));
        self.again(now);
    }

    /// When to look at them, if there are any.
    pub fn look_at(&self) -> Option<Instant> {
        self.at
    }

    /// They cannot be put right at `now`: looked at later.
    pub fn again(&mut self, now: Instant) {
        self.at = Some(now + LEFTOVERS_AFTER);
    }

    /// That side cannot have let go of them itself: looked at right away.
    pub fn now(&mut self, now: Instant) {
        self.at = self.at.and(Some(now));
    }

    /// The input goes back to the other side: what that let go of last is
    /// looked at right away, what is held is that one's to look at.
    pub fn leaves(&mut self, now: Instant) {
        self.presses.retain(|&(_, held)| !held);
        self.at = (!self.presses.is_empty()).then_some(now);
    }

    /// This side presses `code`: whether the other side had let go of it,
    /// so that a release that did not go in has to go in first. Not looked
    /// at later any more.
    pub fn pressed(&mut self, code: u32) -> bool {
        let Some(i) = self.presses.iter().position(|&p| p == (code, false)) else {
            return false;
        };
        self.presses.remove(i);
        if self.presses.is_empty() {
            self.at = None;
        }
        true
    }

    /// All of them, which are looked at now.
    pub fn all(&mut self) -> Vec<(u32, bool)> {
        self.at = None;
        std::mem::take(&mut self.presses)
    }
}

/// The key or button `c` says the client's other connection had, evdev code,
/// with whether it was still held.
fn had(c: &Cmd) -> Option<(u32, bool)> {
    match *c {
        Cmd::HoldsKey { code, down } => Some((code, down)),
        Cmd::HoldsButton { button, down } => evdev_button(button).map(|code| (code, down)),
        _ => None,
    }
}

/// When to note what a batch says the client's other connection had (see
/// [`Taken`]).
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Default)]
pub struct Had {
    /// The input goes back to that one ([`Cmd::Kept`]): what came before the
    /// last of these is noted before [`Taken::leaves`], with which it is over.
    /// Noted after that, a key held there would go up here once looked at.
    pub first: Option<Vec<(u32, bool)>>,
    /// How many [`Cmd::Kept`] are still to come: the rest is noted after the
    /// last of them, each in its turn.
    kepts: usize,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Had {
    pub fn of(batch: &[Cmd]) -> Had {
        let Some(kept) = batch.iter().rposition(|c| *c == Cmd::Kept) else {
            return Had::default();
        };
        Had {
            first: Some(batch[..kept].iter().filter_map(had).collect()),
            kepts: batch.iter().filter(|c| **c == Cmd::Kept).count(),
        }
    }

    /// What `c`, the next of the batch, has noted in its turn. Moves may have
    /// been taken out of the batch since.
    pub fn next(&mut self, c: &Cmd) -> Option<(u32, bool)> {
        if *c == Cmd::Kept {
            self.kepts = self.kepts.saturating_sub(1);
        }
        had(c).filter(|_| self.kepts == 0)
    }
}

/// The virtual keys of the evdev key `code`, with its scan code and whether
/// extended. `vk_of` is as [`leftovers`] takes it.
fn keys_of(code: u32, vk_of: impl Fn(u16) -> u16) -> Vec<(u16, u16, bool)> {
    match win_key(code) {
        Some(WinKey::Vk(vk)) => vec![(vk, 0, false)],
        Some(WinKey::Scan { code, extended }) => {
            let full = if extended { 0xE000 | code } else { code };
            let pad = NUMPAD.iter().find(|(s, _)| !extended && *s == code);
            [Some(vk_of(full)), pad.map(|(_, vk)| *vk)]
                .into_iter()
                .flatten()
                .filter(|vk| *vk != 0)
                .map(|vk| (vk, code, extended))
                .collect()
        }
        None => Vec::new(),
    }
}

/// Whether the system has `code` (evdev) down; `vk_of` and `down` as for
/// [`leftovers`].
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_down(code: u32, vk_of: impl Fn(u16) -> u16, down: impl Fn(u16) -> bool) -> bool {
    match BUTTONS.iter().find(|(c, _)| *c == code) {
        Some((_, vk)) => down(*vk),
        None => keys_of(code, &vk_of).iter().any(|&(vk, ..)| down(vk)),
    }
}

/// What puts right the keys and buttons the client's other connection had
/// (`taken`, evdev codes, each with whether it was still held), once its own
/// releases, if any, went in: one let go of there last that is down (`down`,
/// by virtual key) and not held by this side (`held`) goes up, as its
/// release did not go in; a modifier held that is up goes down again, as
/// that side let go of it on its way out. No other key is looked at: the
/// system does not tell one pressed at the PC itself from the rest. `vk_of`
/// gives the virtual key of a scan code, with 0xE000 for an extended one, 0
/// for none.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn leftovers(
    taken: &[(u32, bool)],
    held: &BTreeSet<u32>,
    vk_of: impl Fn(u16) -> u16,
    down: impl Fn(u16) -> bool,
) -> Vec<Input> {
    let no_desk = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    let mut out = Vec::new();
    let keys_of = |code| keys_of(code, &vk_of);
    let mine: BTreeSet<u16> = held
        .iter()
        .flat_map(|&code| keys_of(code))
        .map(|(vk, ..)| vk)
        .collect();
    for &(code, was_held) in taken {
        if let Some((_, vk)) = BUTTONS.iter().find(|(c, _)| *c == code) {
            // One the other side holds is its to let go of.
            if !was_held && !held.contains(&code) && down(*vk) {
                inputs_of(&Op::Button { code, down: false }, &no_desk, &mut out);
            }
            continue;
        }
        let keys = keys_of(code);
        if held.contains(&code) {
            if was_held && MODIFIERS.contains(&code) && !keys.iter().any(|&(vk, ..)| down(vk)) {
                inputs_of(&Op::Key { code, down: true }, &no_desk, &mut out);
            }
            continue;
        }
        for (vk, scan, extended) in keys
            .into_iter()
            .filter(|&(vk, ..)| down(vk) && !mine.contains(&vk))
        {
            out.push(Input::Key {
                vk,
                scan,
                flags: KEYEVENTF_KEYUP | if extended { KEYEVENTF_EXTENDEDKEY } else { 0 },
            });
        }
    }
    out
}

/// `input` as a move that Windows keeps apart: the moves after it do not take
/// its place while it waits for the window under the cursor, as they take that
/// of a plain one. It takes the place of a plain one waiting before it itself,
/// and a move to the pixel the cursor is at already is none, flag or not (all
/// three seen on Windows 11). Other records are returned as they are.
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

/// `input`, a press or a release of a button, at (`x`, `y`) whatever moved the
/// cursor before it: one record moves it there and presses. Two do not keep
/// another program's move out, not in one `SendInput` either.
pub fn placed(input: Input, (x, y): (i32, i32), desk: &Rect) -> Input {
    let mut at = Vec::new();
    let (x, y) = (x as f32, y as f32);
    inputs_of(&Op::MoveTo { x, y }, desk, &mut at);
    match (input, &at[..]) {
        (
            Input::Mouse {
                dx: 0,
                dy: 0,
                data,
                flags,
            },
            &[
                Input::Mouse {
                    dx, dy, flags: to, ..
                },
            ],
        ) => Input::Mouse {
            dx,
            dy,
            data,
            flags: flags | to,
        },
        _ => input,
    }
}

/// How far, in pixels, a stroke may pass from the line through the moves kept
/// apart ([`uncoalesced`]) before one more is: more than the steps of a
/// slanting line on whole pixels do.
const TURN: f64 = 1.5;
/// How many moves a second may be kept apart over a while. The program under
/// the cursor takes each of those on its own, however far behind it is: one
/// that needs 10 ms for each (a window dragged or a drawing repainted on a slow
/// computer) still keeps up with this many, and one that gets more falls
/// further behind the cursor for as long as the button is held.
const APART_A_SECOND: f64 = 80.0;
/// With this many more kept apart lately than [`APART_A_SECOND`] makes up for,
/// [`TURN`] is twice as far for each [`APART_DOUBLES`]: the sharpest turns of a
/// stroke with too many are the ones kept.
const APART_FREE: f64 = 1.0;
const APART_DOUBLES: f64 = 2.0;
/// The most that a pause between moves makes up for.
const APART_AT_ONCE: f64 = 16.0;
/// The most places looked back over; one is kept apart then.
const APART_BACK: usize = 128;

/// Which moves of a stroke go in, and which of them are kept apart
/// ([`uncoalesced`]): those where it turns. A window that takes its time gets
/// the newest place and the turns before it, so the line it draws keeps its
/// shape and it does not fall behind; one that is fast gets the others too.
#[derive(Debug, Clone, Default)]
pub struct Turns {
    /// The last move kept apart, or where the stroke began.
    apart: Option<(i32, i32)>,
    /// The places since, each other than the one before it.
    since: Vec<(i32, i32)>,
    /// How many were kept apart lately, less those [`APART_A_SECOND`] makes
    /// up for.
    lately: f64,
    counted: Option<Instant>,
    /// Kept from call to call: what [`pick`] picks, and the turns.
    picked: Vec<usize>,
    turns: Vec<usize>,
}

impl Turns {
    /// The next move begins a stroke: a button went down or up, which no move
    /// is merged across.
    fn restart(&mut self) {
        self.apart = None;
        self.since.clear();
    }

    /// Of `points`, places of a stroke that came at once at `now` (oldest
    /// first, the cursor at `from` before them), which go in, as indices with
    /// whether they are kept apart, into `out`: those [`pick`] keeps with
    /// `keep`, and the turns.
    pub fn choose<P: Copy + Into<(i32, i32)>>(
        &mut self,
        from: Option<(i32, i32)>,
        points: &[P],
        keep: Keep,
        now: Instant,
        out: &mut Vec<(usize, bool)>,
    ) -> Picked {
        self.find(from, points, now);
        let how = pick(from, points, keep, &mut self.picked);
        out.clear();
        let newest = points.len().saturating_sub(1);
        let before = self.turns.iter().filter(|&&i| i != newest).count();
        if before >= keep.most.max(1) {
            // More turns than may go in: those picked are the sharpest.
            out.extend(self.picked.iter().map(|&i| (i, true)));
            return how;
        }
        // The turns first, then as many of the others as may go in too, the
        // newest always.
        out.extend(self.turns.iter().map(|&i| (i, true)));
        for &i in self.picked.iter().rev() {
            if let Err(at) = out.binary_search_by_key(&i, |&(i, _)| i)
                && (i == newest || out.len() < keep.most)
            {
                out.insert(at, (i, false));
            }
        }
        how
    }

    /// Which of `ops`, about to go in at `now` with `held` buttons down and
    /// the cursor at `from`, are moves to keep apart, as indices into `out`:
    /// the end of a stroke comes with the release that ends it, and the window
    /// gets its turns too.
    pub fn among(
        &mut self,
        ops: &[Op],
        mut held: u32,
        mut from: Option<(i32, i32)>,
        now: Instant,
        out: &mut Vec<usize>,
    ) {
        out.clear();
        let mut run: Vec<(i32, i32)> = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            match *op {
                Op::MoveTo { x, y } => {
                    let p = (x as i32, y as i32);
                    if held > 0 {
                        run.push(p);
                    } else {
                        from = Some(p);
                    }
                    if held > 0 && !matches!(ops.get(i + 1), Some(Op::MoveTo { .. })) {
                        self.find(from, &run, now);
                        let first = i + 1 - run.len();
                        out.extend(self.turns.iter().map(|&t| first + t));
                        from = Some(p);
                        run.clear();
                    }
                }
                Op::Button { down, .. } => {
                    held = if down {
                        held + 1
                    } else {
                        held.saturating_sub(1)
                    };
                    self.restart();
                }
                _ => {}
            }
        }
    }

    /// The turns among `points`, into `self.turns`.
    fn find<P: Copy + Into<(i32, i32)>>(
        &mut self,
        from: Option<(i32, i32)>,
        points: &[P],
        now: Instant,
    ) {
        // Below 0 for this call alone: moves held up on the way come at once,
        // with the turns of all that time.
        self.lately -= self
            .counted
            .replace(now)
            .map_or(APART_AT_ONCE, |before| {
                now.saturating_duration_since(before).as_secs_f64() * APART_A_SECOND
            })
            .min(APART_AT_ONCE);
        self.turns.clear();
        // The place before, when it came with this call and can still be kept
        // apart. One that went in cannot: a second move to it is none.
        let mut before = None;
        for (i, &p) in points.iter().enumerate() {
            let p = p.into();
            let Some(apart) = self.apart.or(from) else {
                self.apart = Some(p);
                continue;
            };
            self.apart = Some(apart);
            if self.since.last().copied().unwrap_or(apart) == p {
                continue;
            }
            let over = (self.lately - APART_FREE).max(0.0);
            let far = TURN * (over / APART_DOUBLES).exp2();
            let turned = self.since.len() >= APART_BACK
                || self.since.iter().any(|&q| off_segment(q, apart, p) > far);
            if turned {
                // The line to the place before passed them all near enough.
                self.lately += 1.0;
                self.since.clear();
                let (index, at) = before.unwrap_or((i, p));
                self.turns.push(index);
                self.apart = Some(at);
                if index != i {
                    self.since.push(p);
                }
            } else {
                self.since.push(p);
            }
            before = Some((i, p));
        }
        self.lately = self.lately.max(0.0);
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
            && !self.state.doubts(code)
        {
            self.repeats += 1;
            out.push(Op::Key { code, down: true });
            return;
        }
        match cmd {
            Cmd::Kept => self.held.clear(),
            Cmd::HoldsKey { code, down: true } if self.state.entered() => {
                self.held.insert(code);
            }
            _ => {}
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

/// The time to give what goes in at `now`, if its own is not to be told from
/// that of the input before it, `last`: `GetTickCount` goes on by 15 ms at
/// once.
pub fn another_time(now: u32, last: u32) -> Option<u32> {
    (now == last).then(|| now.wrapping_sub(1))
}

/// The memory the service keeps from one input helper to the next: when the
/// helper last put something in while it held anything (`GetTickCount`), then
/// one bit for each evdev key and button it holds down. After those, how many
/// keys and buttons went in (`crate::late::Gate`), and what is in front and
/// under the cursor ([`InFront`]).
pub type HeldPage = [AtomicU32; HELD_WORDS + 7];
pub const HELD_WORDS: usize = 1 + HELD_CODES as usize / 32;
/// The low half of the word the count is of, and the count.
pub(crate) const PAGE_WORD: usize = HELD_WORDS;
pub(crate) const PAGE_COUNT: usize = HELD_WORDS + 1;
/// The window in front and the one under the cursor, each with since when
/// ([`front_time_of`]).
const PAGE_SEEN: [(usize, usize); 2] = [
    (HELD_WORDS + 2, HELD_WORDS + 3),
    (HELD_WORDS + 4, HELD_WORDS + 5),
];
/// Not 0 while the input is at the helper.
pub(crate) const PAGE_INPUT: usize = HELD_WORDS + 6;
/// Above every evdev code (`KEY_MAX` is 0x2FF).
const HELD_CODES: u32 = 0x300;

/// Whether `page` says that anything is held down.
pub fn holds_any(page: &HeldPage) -> bool {
    held_bits(page).any(|w| w.load(Ordering::Acquire) != 0)
}

/// Whether `page` says that the input is at the helper: what is typed now is
/// for the next one, should it end.
pub fn has_input(page: &HeldPage) -> bool {
    page[PAGE_INPUT].load(Ordering::Acquire) != 0
}

/// Lets go of what the helper that is gone left down, with no next one there to
/// do it: `put` lets go of what it is given and says whether that went in, and
/// `wait` waits between the two parts of [`in_turn`]. Nothing after other input
/// since (see [`HeldNote::let_go`]). `now` is the time and `last_input` that of
/// the last input, as there.
pub fn let_go_of_held(
    page: &HeldPage,
    last_input: Option<u32>,
    now: impl Fn() -> u32,
    mut put: impl FnMut(&[(u32, bool)]) -> bool,
    wait: impl FnOnce(),
) {
    let down =
        |code: &u32| page[1 + *code as usize / 32].load(Ordering::Acquire) & 1 << (code % 32) != 0;
    let held: Vec<_> = (0..HELD_CODES).filter(down).map(|c| (c, false)).collect();
    if held.is_empty() || !not_after(last_input, page[0].load(Ordering::Acquire)) {
        return;
    }
    let mut lets_go = |part: Vec<(u32, bool)>| {
        // What goes in now is this side's too, for the next helper.
        page[0].store(now(), Ordering::Release);
        let went_in = part.is_empty() || put(&part);
        page[0].store(now(), Ordering::Release);
        if went_in {
            for (code, _) in part {
                page[1 + code as usize / 32].fetch_and(!(1 << (code % 32)), Ordering::AcqRel);
            }
        }
        went_in
    };
    let (buttons, keys) = in_turn(held);
    let waits = !buttons.is_empty() && !keys.is_empty();
    if lets_go(buttons) {
        if waits {
            wait();
        }
        lets_go(keys);
    }
}

/// How long a program has to take a drop before the keys go up that say what
/// becomes of it: Explorer moves a file dragged with Ctrl down if that goes up
/// right after the button.
pub const DROP_TAKES: Duration = Duration::from_millis(200);

/// What is down of what a helper that is gone held, in the order it is to go up:
/// the buttons and, [`DROP_TAKES`] after them, the keys.
#[allow(clippy::type_complexity)]
pub fn in_turn(held: Vec<(u32, bool)>) -> (Vec<(u32, bool)>, Vec<(u32, bool)>) {
    held.into_iter().partition(|&(code, _)| is_button(code))
}

fn held_bits(page: &HeldPage) -> impl Iterator<Item = &AtomicU32> {
    page[1..HELD_WORDS].iter()
}

/// How long the input helper did not look what is in front when it was held
/// up, rather than late (it looks every 200 ms): the server takes one for
/// hanging after as long.
const HELD_UP: u32 = 500;
/// How long after that what it finds to put in may have been made before.
const CATCHES_UP: u32 = 500;
/// How long after the last key another one is typed on with it, for
/// [`Away`], and how long that is waited for at most.
const TYPES_ON: u32 = 1000;
const ALL_OF_IT: u32 = 5000;

/// The time [`InFront`] goes by, of an interrupt time of Windows (100 ns): that
/// `GetTickCount` has, to the ms.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn front_time_of(interrupt: u64) -> u32 {
    (interrupt / 10_000) as u32
}

/// A window the input helper saw.
#[derive(Debug, Default, Clone, Copy)]
struct Seen {
    /// 0 when it is not known, and since when it is known to be there.
    window: u32,
    since: u32,
    /// It is the user's own.
    own: bool,
}

/// The window in front, which takes the keys.
pub const FRONT: usize = 0;
/// The window under the cursor, which takes the buttons and the wheel.
pub const UNDER: usize = 1;

/// What is in front of the input helper and under its cursor, in the time of
/// [`front_time_of`], for a key, a button or a wheel turn made a while
/// ago: that goes in only where the same window was there as it was made.
/// Kept from helper to helper.
#[derive(Default)]
pub struct InFront {
    page: Option<&'static HeldPage>,
    seen: [Seen; 2],
    /// When it was looked last.
    at: Option<u32>,
    /// `GetTickCount` right before that ([`InFront::ticked`]).
    tick: u32,
    /// What was there before this helper was held up, and when it got on.
    before: Option<([Seen; 2], u32)>,
    /// Another came to the front and maybe went while it was held up
    /// ([`Came`]): the keys made since then may be for that one.
    other: bool,
    /// A key was left out for that, and whether that is still to be told.
    left_out: Option<bool>,
    /// A button made a while ago was left out: what is typed on after it is
    /// for the window that was to bring to the front.
    away: Option<Away>,
    /// The Alt or Win that is down.
    switches: Option<u32>,
}

/// See [`InFront::away`].
struct Away {
    /// The one in front all the same.
    front: u32,
    /// When a key was pressed last, at first the button.
    last: u32,
    /// When the first one was left out.
    since: Option<u32>,
}

/// What came to the front as Windows told of it, in `GetTickCount`'s time:
/// each window, and whether it is the user's own; 0 for another desktop. For
/// one that came and went while nobody looked.
#[derive(Default)]
pub struct Came(VecDeque<(u32, u32, bool)>);

/// The most of those kept.
const CAME_KEPT: usize = 32;

impl Came {
    pub const fn new() -> Came {
        Came(VecDeque::new())
    }

    pub fn came(&mut self, at: u32, window: u32, own: bool) {
        if self.0.len() == CAME_KEPT {
            self.0.pop_front();
        }
        self.0.push_back((at, window, own));
    }

    /// Whether another than `window` came since `at`; of the user's own, one
    /// that is not. Also when that is not known any more.
    pub fn other_since(&self, at: u32, (window, own): (u32, bool)) -> bool {
        let since = |t: u32| t.wrapping_sub(at) < u32::MAX / 2;
        let other =
            |&(t, w, o): &(u32, u32, bool)| since(t) && (w == 0 || w != window && !(own && o));
        self.0.len() == CAME_KEPT && self.0.front().is_some_and(|f| since(f.0))
            || self.0.iter().any(other)
    }
}

impl InFront {
    pub fn new(page: Option<&'static HeldPage>) -> InFront {
        let of = |i: usize| page.map_or(0, |p| p[i].load(Ordering::Acquire));
        let seen = PAGE_SEEN.map(|(window, since)| Seen {
            window: of(window),
            since: of(since),
            own: false,
        });
        InFront {
            page,
            seen,
            ..InFront::default()
        }
    }

    /// What is in front and what is under the cursor at `now` ([`FRONT`],
    /// [`UNDER`]): the window, and whether it is the user's own. With none
    /// (0) it is not known whose it is.
    pub fn look(&mut self, seen: [(u32, bool); 2], now: u32) {
        if self.held_up(now).is_some() {
            self.before = Some((self.seen, now));
            (self.other, self.left_out) = (false, None);
        }
        self.at = Some(now);
        let front = seen[FRONT].0;
        self.away.take_if(|a| front != 0 && front != a.front);
        for (which, (window, own)) in seen.into_iter().enumerate() {
            let s = &mut self.seen[which];
            s.own = own && window != 0;
            if window != s.window {
                s.window = window;
                s.since = now;
                if let Some(p) = self.page {
                    let (at, since) = PAGE_SEEN[which];
                    // Ended amid these, it is not known.
                    p[at].store(0, Ordering::Release);
                    p[since].store(now, Ordering::Release);
                    p[at].store(window, Ordering::Release);
                }
            }
        }
    }

    /// What was looked at last is there still at `now`, as far as is known:
    /// counts as a look. False when this helper was held up until then: that
    /// takes one.
    pub fn looked(&mut self, now: u32) -> bool {
        if self.at.is_none() || self.held_up(now).is_some() {
            return false;
        }
        self.at = Some(now);
        true
    }

    /// `GetTickCount` was `tick` right before what counted as a look last. Windows
    /// tells by that clock what came since, and it goes on by 15 ms or more at
    /// once: the time of the look would seem to be after that.
    pub fn ticked(&mut self, tick: u32) {
        self.tick = tick;
    }

    /// When this helper was held up until `now`: when it looked last, by
    /// `GetTickCount`, and what was in front then, for [`Came::other_since`].
    pub fn held_up(&self, now: u32) -> Option<(u32, (u32, bool))> {
        self.at.filter(|at| now.wrapping_sub(*at) >= HELD_UP)?;
        Some((self.tick, self.last(FRONT)))
    }

    /// Another window was in front while it was held up, as found out right
    /// after [`InFront::look`].
    pub fn other_came(&mut self) {
        self.other = self.before.is_some();
    }

    /// Whether a key was left out, as it may have been for a window that is
    /// gone ([`InFront::other_came`]): once each time the helper was held up.
    pub fn left_out(&mut self) -> bool {
        self.left_out
            .as_mut()
            .is_some_and(|new| std::mem::take(new))
    }

    /// The window `which` as it was looked last.
    pub fn last(&self, which: usize) -> (u32, bool) {
        (self.seen[which].window, self.seen[which].own)
    }

    /// Whether the user's Floe could put in there what the window `which`
    /// takes.
    pub fn own(&self, which: usize) -> bool {
        self.seen[which].own
    }

    /// Whether the window `which` was there already at `made`.
    pub fn was_there(&self, which: usize, made: u32) -> bool {
        let s = self.seen[which];
        s.window != 0 && not_after(Some(s.since), made)
    }

    /// Whether what comes at `now` for the window `which` may go in: it was
    /// made a moment ago, or whenever it was made, no window of an
    /// administrator's nor another desktop came there or went since. A click
    /// that went in says what the keys after it are for.
    pub fn takes(&mut self, which: usize, now: u32) -> bool {
        self.before
            .take_if(|(_, at)| now.wrapping_sub(*at) >= CATCHES_UP);
        self.before.is_none_or(|(was, _)| {
            let (was, is) = (was[which], self.seen[which]);
            if which == FRONT && self.other {
                self.left_out.get_or_insert(true);
                return false;
            }
            was.own && is.own || was.window != 0 && was.window == is.window
        })
    }

    /// A button made a while ago is left out at `now`. What is typed after one
    /// on the window in front is for that window all the same.
    fn leaves_button(&mut self, now: u32) {
        let front = self.last(FRONT).0;
        self.away = (front != self.last(UNDER).0).then_some(Away {
            front,
            last: now,
            since: None,
        });
    }

    /// Whether the key `code` pressed at `now` is typed on after such a
    /// button. Not one that is for no window, as with Win or Alt and Tab, nor
    /// Shift and the like, which may be held for the next button.
    fn is_away(&mut self, code: u32, now: u32) -> bool {
        let past = |since: u32, most| now.wrapping_sub(since) >= most;
        self.away
            .take_if(|a| past(a.last, TYPES_ON) || a.since.is_some_and(|s| past(s, ALL_OF_IT)));
        let Some(a) = &mut self.away else {
            return false;
        };
        a.last = now;
        let switches = matches!((self.switches, code), (Some(125 | 126), _) | (Some(_), 15));
        let away = !switches && !MODIFIERS.contains(&code);
        if away {
            a.since.get_or_insert(now);
        }
        away
    }

    /// Whether what comes now may have been made before this helper was held
    /// up.
    pub fn catches_up(&self) -> bool {
        self.before.is_some()
    }
}

/// Which window takes `c`, if it is one that is looked at before it goes in:
/// a key or a button pressed, or a wheel turn.
fn taken_by(c: &Cmd) -> Option<usize> {
    match c {
        Cmd::Key { down: true, .. } => Some(FRONT),
        Cmd::Button { down: true, .. } | Cmd::Wheel { .. } => Some(UNDER),
        _ => None,
    }
}

/// Where `batch` is cut for [`only_for_front`]: before the first button or
/// wheel turn that is looked at with anything before it, so that the cursor
/// is where that was made by the time the window under it is looked at. Not
/// before a wheel turn right after another: nothing moved the cursor between
/// them, and the two are to go in as one (`crate::late::join_turns`).
/// `ago` as there; `catching`: [`InFront::catches_up`].
pub fn judged_at(batch: &[Cmd], ago: u32, catching: bool) -> Option<usize> {
    let mut ago = ago;
    for (i, c) in batch.iter().enumerate() {
        if let Cmd::Ago(ms) = *c {
            ago = ms;
        }
        let turns = matches!(c, Cmd::Wheel { .. })
            && i.checked_sub(1)
                .is_some_and(|i| matches!(batch[i], Cmd::Wheel { .. }));
        if i != 0 && !turns && taken_by(c) == Some(UNDER) && (ago != 0 || catching) {
            return Some(i);
        }
    }
    None
}

/// Leaves out the presses and the wheel turns of `batch` that are not for the
/// window that takes them now, and never a release: one let go of that is not
/// down does nothing. `ago` and `off` go on from batch to batch: see
/// [`Cmd::Ago`], and whether one of those made a while ago was left out. None
/// of them after that one goes in, as a key may be another without the one
/// held down before it, in however many `Msg::Late` they came. What is typed
/// on after a button left out so goes in nowhere ([`InFront::is_away`]).
pub fn only_for_front(
    batch: &mut Vec<Cmd>,
    front: &mut InFront,
    ago: u32,
    off: &mut bool,
    now: u32,
) {
    let mut ago = ago;
    batch.retain(|c| {
        if let Cmd::Ago(ms) = *c {
            ago = ms;
        }
        match *c {
            Cmd::Key { code, down } if matches!(code, 56 | 100 | 125 | 126) => {
                front.switches = down.then_some(code);
            }
            Cmd::Enter { .. } => front.switches = None,
            _ => {}
        }
        let Some(which) = taken_by(c) else {
            return true;
        };
        if ago == 0 {
            *off = false;
            if matches!(*c, Cmd::Key { code, .. } if front.is_away(code, now)) {
                return false;
            }
            let takes = front.takes(which, now);
            if takes && matches!(c, Cmd::Button { .. }) {
                (front.other, front.away) = (false, None);
            }
            return takes;
        }
        *off |= !front.was_there(which, now.wrapping_sub(ago));
        if *off && matches!(c, Cmd::Button { .. }) {
            front.leaves_button(now);
        }
        !*off
    });
}

/// Locks what threads share here; one that panicked left it whole.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the input helper before this one left down, until somebody else has
/// it or it is let go of. Other input since then ([`Left::input`]) says what
/// others press: that is theirs.
#[derive(Default)]
pub struct Left {
    page: Option<&'static HeldPage>,
    codes: Vec<u32>,
    /// There was input that nobody looked at: any of it may be held at this
    /// computer.
    missed: bool,
}

impl Left {
    fn new(page: Option<&'static HeldPage>) -> Left {
        let noted = |code: &u32| {
            page.is_some_and(|p| {
                p[1 + *code as usize / 32].load(Ordering::Acquire) & 1 << (code % 32) != 0
            })
        };
        Left {
            page,
            codes: (0..HELD_CODES).filter(noted).collect(),
            missed: false,
        }
    }

    pub fn any(&self) -> bool {
        !self.codes.is_empty()
    }

    /// Every input from now on is looked at, with the last before that at
    /// `last` (as `GetLastInputInfo` has it); whether none was missed.
    pub fn watched(&mut self, last: Option<u32>) -> bool {
        self.missed |= !self.seen(last);
        !self.missed
    }

    /// Whether every input until `last` was looked at, or put in by that
    /// helper.
    fn seen(&self, last: Option<u32>) -> bool {
        self.page
            .is_some_and(|p| not_after(last, p[0].load(Ordering::Acquire)))
    }

    /// An input that could not be looked at.
    pub fn missed(&mut self) {
        self.missed = true;
    }

    /// An input that came at `at`, and what it presses: that is not this
    /// side's to let go of any more, nor the next helper's. `vk_of` is the
    /// virtual key of a scan code, with the E0 prefix for an extended key.
    pub fn input(&mut self, at: u32, pressed: &Pressed, vk_of: impl Fn(u16) -> u16) {
        let Some(page) = self.page else {
            return;
        };
        self.codes.retain(|&code| {
            let theirs = pressed.has(code, &vk_of);
            if theirs {
                page[1 + code as usize / 32].fetch_and(!(1 << (code % 32)), Ordering::AcqRel);
            }
            !theirs
        });
        // The next helper goes by this time, too: not past an input missed.
        if !self.missed && !not_after(Some(at), page[0].load(Ordering::Acquire)) {
            page[0].store(at, Ordering::Release);
        }
    }

    fn clear(&mut self) {
        self.codes.clear();
    }
}

/// What one raw input presses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressed {
    Nothing,
    /// The buttons that went down (`RI_MOUSE_*_DOWN`).
    Buttons(u16),
    /// A virtual key, and its scan code with the E0 prefix.
    Key {
        vk: u16,
        scan: u16,
    },
}

/// `RI_MOUSE_*_DOWN` of the buttons.
const RAW_BUTTONS: &[(u32, u16)] = &[
    (BTN_LEFT, 0x0001),
    (BTN_RIGHT, 0x0004),
    (BTN_MIDDLE, 0x0010),
    (BTN_SIDE, 0x0040),
    (BTN_EXTRA, 0x0100),
];

impl Pressed {
    /// Of a mouse's `usButtonFlags`.
    pub fn buttons(flags: u16) -> Pressed {
        match RAW_BUTTONS.iter().fold(0, |all, (_, f)| all | f) & flags {
            0 => Pressed::Nothing,
            down => Pressed::Buttons(down),
        }
    }

    /// Of a keyboard's `VKey`, `MakeCode` and `Flags`.
    pub fn key(vk: u16, scan: u16, flags: u16) -> Pressed {
        const RI_KEY_BREAK: u16 = 1;
        const RI_KEY_E0: u16 = 2;
        if flags & RI_KEY_BREAK != 0 {
            return Pressed::Nothing;
        }
        let scan = if flags & RI_KEY_E0 != 0 {
            0xE000 | scan
        } else {
            scan
        };
        Pressed::Key { vk, scan }
    }

    /// Whether it presses the evdev key or button `code`: the same button or
    /// key, or another key that Windows takes for the same one.
    fn has(self, code: u32, vk_of: impl Fn(u16) -> u16) -> bool {
        match self {
            Pressed::Nothing => false,
            Pressed::Buttons(down) => RAW_BUTTONS
                .iter()
                .any(|&(c, flag)| c == code && down & flag != 0),
            Pressed::Key { vk, scan } => {
                keys_of(code, vk_of).into_iter().any(|(k, s, extended)| {
                    let s = if extended { 0xE000 | s } else { s };
                    k == vk || (s != 0 && s == scan)
                })
            }
        }
    }
}

/// What this input helper let go of for the one before it, each until its next
/// press or release: that one had it down when it was ended, and the release
/// the server may still send for it is done. So is that of what was held as
/// the connection of this one was lost.
#[derive(Debug, Default)]
pub struct LetGo(BTreeSet<u32>);

impl LetGo {
    pub fn new(codes: impl Iterator<Item = u32>) -> LetGo {
        LetGo(codes.collect())
    }

    pub fn has(&self, code: u32) -> bool {
        self.0.contains(&code)
    }

    /// Has `state` handle `c` (off this side's turn when `paused`, see
    /// [`Repeating::handle_paused`]), without the release of one of them in what it
    /// comes to: that is done, but `state` may hold it, as the server says
    /// what the one before pressed.
    pub fn handles(
        &mut self,
        state: &mut Repeating,
        c: Cmd,
        paused: bool,
        down: impl Fn(u32) -> bool,
        out: &mut Vec<Op>,
    ) {
        if let Cmd::Leave | Cmd::Disconnected = c
            && state.state.lost().is_some()
        {
            self.0.extend(state.state.pressed());
        }
        let again = self.again(&c, down);
        let from = out.len();
        match paused {
            true => state.handle_paused(c, out),
            false => state.handle(c, out),
        }
        if again {
            out.truncate(from);
        }
    }

    /// Whether `c` lets go of one of them again, which is left out: not when
    /// it is `down` all the same.
    fn again(&mut self, c: &Cmd, down: impl Fn(u32) -> bool) -> bool {
        let (code, presses) = match *c {
            Cmd::Key { code, down } => (Some(code), down),
            Cmd::Button { button, down } => (evdev_button(button), down),
            _ => return false,
        };
        code.is_some_and(|code| self.0.remove(&code) && !presses && !down(code))
    }
}

/// What this input helper holds down, for the next one: ended before it lets
/// go (killed, or it crashed), nobody else knows. And what the one before
/// left so, until the server says whether the user's Floe holds that now.
#[derive(Default)]
pub struct HeldNote {
    page: Option<&'static HeldPage>,
    left: Arc<Mutex<Left>>,
    /// There was something left, and it is not known yet to be gone.
    some_left: bool,
    /// The server said that the user's Floe holds nothing.
    nobody: bool,
    /// A server of 0.5 ([`Cmd::Word`]): it says so, or that the user's Floe
    /// does, before the cursor enters.
    tells: bool,
    /// An older one had the cursor enter: what the user's Floe holds follows
    /// that, up to the next key or button or until the cursor leaves.
    lists: bool,
    /// Nothing but this helper put anything in since it holds something.
    alone: bool,
}

/// Whether the last input was not after `at` (`GetTickCount`, which wraps).
fn not_after(last: Option<u32>, at: u32) -> bool {
    last.is_some_and(|last| last.wrapping_sub(at) as i32 <= 0)
}

impl HeldNote {
    pub fn new(page: Option<&'static HeldPage>) -> HeldNote {
        let left = Left::new(page);
        HeldNote {
            page,
            some_left: left.any(),
            left: Arc::new(Mutex::new(left)),
            nobody: false,
            tells: false,
            lists: false,
            alone: false,
        }
    }

    /// Something is about to go in, with `held` down then: noted before that,
    /// so what a press leaves down is always there. `last_input` is as
    /// `GetLastInputInfo` has it.
    pub fn puts(
        &mut self,
        held: impl Iterator<Item = u32>,
        now: u32,
        last_input: impl Fn() -> Option<u32>,
    ) {
        let Some(page) = self.page else {
            return;
        };
        // Once this computer's own devices were used while something is down
        // here, the time stays behind that until nothing is.
        self.alone = held_bits(page).all(|w| w.load(Ordering::Relaxed) == 0)
            || (self.alone && not_after(last_input(), page[0].load(Ordering::Relaxed)));
        for code in held.filter(|c| *c < HELD_CODES) {
            page[1 + code as usize / 32].fetch_or(1 << (code % 32), Ordering::AcqRel);
        }
        self.stamp(now);
    }

    /// It went in by `now`.
    pub fn went_in(&self, held: impl Iterator<Item = u32>, now: u32) {
        self.stamp(now);
        self.holds(held);
    }

    /// `held` is all that is down here, with nothing put in: another side
    /// may have the rest.
    pub fn holds(&self, held: impl Iterator<Item = u32>) {
        let Some(page) = self.page else {
            return;
        };
        let left = self.some_left.then(|| lock(&self.left));
        let still = left.iter().flat_map(|l| l.codes.iter().copied());
        let mut bits = [0; HELD_WORDS];
        for code in held.chain(still) {
            if code < HELD_CODES {
                bits[1 + code as usize / 32] |= 1 << (code % 32);
            }
        }
        for (word, bits) in held_bits(page).zip(bits.into_iter().skip(1)) {
            if word.load(Ordering::Relaxed) != bits {
                word.store(bits, Ordering::Release);
            }
        }
    }

    /// Not while there is something left: it tells when that was last put in.
    fn stamp(&self, now: u32) {
        if let Some(page) = self.page
            && self.alone
            && !self.some_left
        {
            page[0].store(now, Ordering::Release);
        }
    }

    /// What `c` says of what the helper before left down.
    pub fn hears(&mut self, c: &Cmd) {
        match *c {
            Cmd::Word { .. } => self.tells = true,
            _ if !self.some_left => {}
            Cmd::Leave => self.nobody = true,
            Cmd::Enter { .. } if !self.tells && !self.nobody => self.lists = true,
            Cmd::Kept | Cmd::Enter { .. } => {
                lock(&self.left).clear();
                self.holds([].into_iter());
                self.some_left = false;
            }
            Cmd::HoldsKey { code, down: true } if self.lists => self.others_have(code),
            Cmd::HoldsButton { button, down: true } if self.lists => {
                if let Some(code) = evdev_button(button) {
                    self.others_have(code);
                }
            }
            Cmd::Key { .. } | Cmd::Button { .. } if self.lists => self.nobody = true,
            _ => {}
        }
    }

    /// The user's Floe holds `code` of what was left.
    fn others_have(&mut self, code: u32) {
        lock(&self.left).codes.retain(|&c| c != code);
        self.holds([].into_iter());
    }

    /// Whether there is something the helper before left down that nobody
    /// has.
    pub fn due(&self) -> bool {
        self.nobody && self.some_left
    }

    /// What the helper before left down, while there may be any, for what
    /// looks at the other input.
    pub fn left(&self) -> Option<Arc<Mutex<Left>>> {
        self.some_left.then(|| self.left.clone())
    }

    /// That, to be let go of now, but for what others pressed since; nothing
    /// when there was input since that helper last put something in that
    /// nobody looked at (the last at `last_input`, as `GetLastInputInfo` has
    /// it): what is down may be held at this computer's own devices.
    pub fn let_go(&mut self, last_input: Option<u32>) -> Vec<(u32, bool)> {
        self.nobody = false;
        self.some_left = false;
        let mut left = lock(&self.left);
        let known = !left.missed && left.seen(last_input);
        std::mem::take(&mut left.codes)
            .into_iter()
            .filter(|_| known)
            .map(|code| (code, false))
            .collect()
    }
}

/// How long the cover waits for a button at the most: longer than the input
/// helper keeps one down for a drag that may be seen at a border yet.
pub const COVER_WAITS_AT_MOST: Duration = Duration::from_millis(250);

/// Whether the window that hides the cursor the input helper moved away waits
/// `waited` after it was asked for, a button `held` here: it goes on top of
/// the strip at the border, which has yet to see the drag of files the button
/// holds.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn cover_waits(held: bool, waited: Duration) -> bool {
    held && waited < COVER_WAITS_AT_MOST
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inject::Screen;
    use proto::{BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, WHEEL_DELTA};

    /// Over the strip at the border it would take a drag thrown over there
    /// from it, while the helper keeps the button-up back for that.
    #[test]
    fn the_cover_waits_for_a_button_kept_down_but_not_for_ever() {
        let ms = Duration::from_millis;
        assert!(cover_waits(true, ms(0)));
        assert!(cover_waits(true, ms(150)), "kept down as long as it may be");
        assert!(!cover_waits(false, ms(0)), "up: at once");
        assert!(!cover_waits(true, ms(250)), "one of this computer's own");
    }

    #[test]
    fn what_was_made_a_while_ago_goes_in_only_for_the_window_it_was_made_for() {
        let key = |code, down| Cmd::Key { code, down };
        let late = [
            key(29, true),
            Cmd::Ago(300),
            key(30, true),
            Cmd::Ago(100),
            key(31, true),
            key(30, false),
            Cmd::Ago(0),
            key(32, true),
        ];
        let goes = |window, since: u32| {
            let page: &'static HeldPage = page();
            InFront::new(Some(page)).look([(window, false), (0, false)], since);
            // The next helper, at 1000.
            let mut front = InFront::new(Some(page));
            front.look([(7, false), (0, false)], 990);
            let mut batch = late.to_vec();
            let mut off = false;
            only_for_front(&mut batch, &mut front, 0, &mut off, 1000);
            assert!(!off, "over with the last of them");
            let down = |c: &Cmd| match *c {
                Cmd::Key { code, down: true } => Some(code),
                _ => None,
            };
            assert!(
                batch.contains(&key(30, false)),
                "it goes up whatever is in front"
            );
            batch.iter().filter_map(down).collect::<Vec<_>>()
        };
        assert_eq!(goes(7, 600), [29, 30, 31, 32], "the same window all along");
        assert_eq!(goes(7, 800), [29, 32], "none after one that is left out");
        // Nor of those that come in the next message.
        let mut front = InFront::default();
        front.look([(7, false), (0, false)], 800);
        let mut off = false;
        for (some, now) in [(&late[1..3], 1000), (&late[3..7], 1001)] {
            let mut batch = some.to_vec();
            only_for_front(&mut batch, &mut front, 0, &mut off, now);
            assert!(
                off && !batch
                    .iter()
                    .any(|c| matches!(c, Cmd::Key { down: true, .. }))
            );
        }
        assert_eq!(goes(8, 600), [29, 32], "another one");
        assert_eq!(goes(0, 600), [29, 32], "not known");
    }

    #[test]
    fn what_piled_up_as_a_helper_was_held_up_is_not_for_an_administrators_window_that_came() {
        // The window before with whether it is the user's own, the one after.
        for (before, after, goes) in [
            ((1, true), (1, true), true),
            ((1, true), (2, true), true),
            ((1, true), (2, false), false),
            ((1, false), (1, false), true),
            ((1, false), (2, false), false),
            ((1, false), (2, true), false),
            ((0, false), (0, false), false),
            ((0, true), (1, true), false),
            ((1, true), (0, true), false),
        ] {
            let case = (before, after);
            // The other window is another all the while: it does not count.
            for which in [FRONT, UNDER] {
                let seen = |now: (u32, bool), other: u32| match which {
                    FRONT => [now, (other, false)],
                    _ => [(other, false), now],
                };
                let mut front = InFront::default();
                front.look(seen(before, 8), 100);
                front.look(seen(after, 9), 300);
                assert!(front.takes(which, 300), "{case:?}: not held up");
                assert!(!front.catches_up());
                let mut front = InFront::default();
                front.look(seen(before, 8), 100);
                front.look(seen(after, 9), 100 + HELD_UP);
                front.look(seen(after, 9), 200 + HELD_UP);
                assert!(front.catches_up());
                assert_eq!(front.takes(which, 200 + HELD_UP), goes, "{case:?}");
                assert!(front.takes(which, 100 + HELD_UP + CATCHES_UP), "{case:?}");
                assert!(!front.catches_up(), "{case:?}: later");
            }
        }
    }

    /// What is typed for another window that comes and goes while the helper
    /// is held up, a prompt for a password say, is not for the one before.
    #[test]
    fn what_piled_up_while_another_window_came_and_went_is_for_neither() {
        let key = |down| Cmd::Key { code: 30, down };
        let click = Cmd::Button {
            button: proto::BUTTON_LEFT,
            down: true,
        };
        // The clock Windows tells by is behind as it is looked.
        const TICK: u32 = 1000 - 40;
        let goes = |came: &[(u32, u32, bool)], own: bool, batch: &[Cmd]| {
            let mut all = Came::new();
            came.iter().for_each(|&(at, w, own)| all.came(at, w, own));
            let mut front = InFront::default();
            front.look([(1, own), (1, own)], 1000);
            front.ticked(TICK);
            let now = 1000 + HELD_UP;
            let held = front.held_up(now);
            front.look([(1, own), (1, own)], now);
            if held.is_some_and(|(at, was)| all.other_since(at, was)) {
                front.other_came();
            }
            let whole = batch;
            let mut batch = batch.to_vec();
            only_for_front(&mut batch, &mut front, 0, &mut false, now);
            assert_eq!(front.left_out(), batch != whole);
            assert!(!front.left_out(), "told once");
            batch
        };
        let typed = [key(true), key(false)];
        let other = [(1100, 2, false), (1400, 1, false)];
        assert_eq!(goes(&[], false, &typed), typed);
        assert_eq!(goes(&other, false, &typed), [key(false)]);
        assert_eq!(
            goes(&[(900, 2, false), (950, 1, false)], false, &typed),
            typed
        );
        assert_eq!(goes(&[(1100, 1, false)], false, &typed), typed, "the same");
        assert_eq!(
            goes(&[(1100, 0, false)], false, &typed),
            [key(false)],
            "a desktop"
        );
        assert_eq!(goes(&other, true, &typed), [key(false)]);
        assert_eq!(
            goes(&[(1100, 2, true)], true, &typed),
            typed,
            "the user's own"
        );
        assert_eq!(goes(&[(1100, 0, true)], true, &typed), [key(false)]);
        let early = [(TICK, 2, false), (1400, 1, false)];
        assert_eq!(goes(&early, false, &typed), [key(false)], "after the look");
        let before = [(TICK - 1, 2, false)];
        assert_eq!(goes(&before, false, &typed), typed, "before it");
        // A click first: the keys are for what it brought to the front.
        let clicked = [click, key(true)];
        assert_eq!(goes(&other, false, &clicked), clicked);
        // More came than are kept.
        let many: Vec<_> = (0..40).map(|i| (1100 + i, 1, false)).collect();
        assert_eq!(goes(&many, false, &typed), [key(false)]);
        // Across the end of the count.
        let mut all = Came::new();
        all.came(5, 2, false);
        assert!(all.other_since(u32::MAX - 5, (1, false)));
        assert!(!all.other_since(6, (1, false)));
    }

    /// The time does not go back where it starts over, and is that of each ms.
    #[test]
    fn a_key_pressed_right_after_a_window_came_goes_in_there_with_the_next_helper() {
        let down = Cmd::Key {
            code: 30,
            down: true,
        };
        let wraps = u64::from(u32::MAX) + 1;
        for came in [5_000, wraps - 50, wraps - 1, wraps, 3 * wraps + 7] {
            for (after, goes) in [(0, true), (1, true), (8, true), (-1, false), (-8, false)] {
                let page: &'static HeldPage = page();
                let at = |ms: u64| front_time_of(ms * 10_000 + 9_999);
                let seen = |window| [(window, false), (1, false)];
                InFront::new(Some(page)).look(seen(3), at(came - 200));
                InFront::new(Some(page)).look(seen(4), at(came));
                let mut front = InFront::new(Some(page));
                let now = came.checked_add_signed(after).unwrap() + 110;
                front.look(seen(4), at(now));
                let mut batch = vec![Cmd::Ago(110), down, Cmd::Ago(0)];
                only_for_front(&mut batch, &mut front, 0, &mut false, at(now));
                assert_eq!(batch.contains(&down), goes, "{after} ms after {came}");
            }
        }
    }

    #[test]
    fn a_button_and_the_wheel_go_by_the_window_under_the_cursor() {
        let left = |down| Cmd::Button {
            button: proto::BUTTON_LEFT,
            down,
        };
        let (wheel, key) = (
            Cmd::Wheel { dx: 0, dy: 1 },
            Cmd::Key {
                code: 30,
                down: true,
            },
        );
        let to = Cmd::Motion(crate::inject::Pos::new(5, 5));
        // Made a while ago, for the next helper: window 3 is in front all
        // along, and the cursor was on 7 last.
        let late = [Cmd::Ago(200), key, to, left(true), left(false), Cmd::Ago(0)];
        let goes = |under: u32| {
            let page: &'static HeldPage = page();
            InFront::new(Some(page)).look([(3, false), (7, false)], 500);
            let mut front = InFront::new(Some(page));
            let mut batch = late.to_vec();
            // Cut where the cursor is to be by the time it is looked under.
            assert_eq!(judged_at(&batch, 0, false), Some(3));
            let mut rest = batch.split_off(3);
            let mut off = false;
            front.look([(3, false), (7, false)], 1000);
            only_for_front(&mut batch, &mut front, 0, &mut off, 1000);
            assert_eq!(batch, late[..3], "the key goes by what is in front");
            assert_eq!(judged_at(&rest, 200, false), None);
            front.look([(3, false), (under, false)], 1001);
            only_for_front(&mut rest, &mut front, 200, &mut off, 1001);
            rest.contains(&left(true))
        };
        assert!(goes(7));
        assert!(!goes(8), "another window is under where it was made");
        assert!(!goes(0), "not known");
        // As they come, nothing is cut nor looked at.
        assert_eq!(judged_at(&[to, left(true), wheel], 0, false), None);
        // Piled up while the helper was held up: each after what is before it.
        assert_eq!(judged_at(&[to, wheel, wheel], 0, true), Some(1));
        assert_eq!(judged_at(&[wheel, to, wheel], 0, true), Some(2));
        assert_eq!(judged_at(&[key, key, to], 0, true), None);
        // Turns right after each other stay together, to go in as one.
        assert_eq!(judged_at(&[wheel, wheel, key], 0, true), None);
        assert_eq!(judged_at(&[wheel, wheel, key, wheel], 0, true), Some(3));
        assert_eq!(judged_at(&[wheel, left(true)], 0, true), Some(1));
        let mut front = InFront::default();
        front.look([(3, true), (7, false)], 100);
        front.look([(3, true), (8, false)], 100 + HELD_UP);
        let mut batch = vec![key, wheel, left(true), left(false)];
        only_for_front(&mut batch, &mut front, 0, &mut false, 100 + HELD_UP);
        assert_eq!(batch, [key, left(false)], "the cursor is on another window");
    }

    /// A click that is left out, as the window under it may have come since, was
    /// to bring that one to the front: what is typed on and on after it is not
    /// for the window that is there still.
    #[test]
    fn what_is_typed_after_a_click_that_was_left_out_is_not_for_the_window_before_it() {
        const SHIFT: u32 = 42;
        const ALT: u32 = 56;
        const WIN: u32 = 125;
        let press = |down| Cmd::Button {
            button: proto::BUTTON_LEFT,
            down,
        };
        let click = [press(true), press(false)];
        let typed = |code| [true, false].map(|down| Cmd::Key { code, down });
        // The window in front all along, the one under the click, and what
        // comes then, each so many ms after the click: another window in front,
        // or this, with what of it goes in.
        enum Then {
            Front(u32),
            Comes(Vec<Cmd>, Vec<u32>),
        }
        use Then::{Comes, Front};
        let goes = |code| Comes(typed(code).to_vec(), vec![code]);
        let none = |code| Comes(typed(code).to_vec(), vec![]);
        let down = |code, goes: bool| {
            let goes = goes.then_some(code).into_iter().collect();
            Comes(vec![Cmd::Key { code, down: true }], goes)
        };
        let cases: Vec<(&str, u32, u32, Vec<(u32, Then)>)> = vec![
            ("typed on", 3, 7, vec![(10, none(32)), (900, none(33))]),
            (
                "typed again later",
                3,
                7,
                vec![(10, none(32)), (10 + TYPES_ON, goes(33)), (1100, goes(34))],
            ),
            ("typed only later", 3, 7, vec![(TYPES_ON, goes(32))]),
            (
                "typed without end",
                3,
                7,
                (0..10)
                    .map(|i| (100 + i * 500, none(32)))
                    .chain([(100 + ALL_OF_IT, goes(33))])
                    .collect(),
            ),
            (
                "clicked again",
                3,
                7,
                vec![
                    (10, none(32)),
                    (20, down(SHIFT, true)),
                    (30, Comes([click, typed(33)].concat(), vec![BTN_LEFT, 33])),
                ],
            ),
            (
                "another window in front",
                3,
                7,
                vec![
                    (10, none(32)),
                    (20, Front(0)),
                    (30, Front(3)),
                    (40, none(33)),
                    (50, Front(4)),
                    (60, goes(34)),
                ],
            ),
            (
                "Alt and Tab",
                3,
                7,
                vec![
                    (10, none(15)),
                    (20, down(ALT, true)),
                    (30, goes(15)),
                    (40, none(32)),
                    (
                        50,
                        Comes(
                            vec![Cmd::Key {
                                code: ALT,
                                down: false,
                            }],
                            vec![],
                        ),
                    ),
                    (60, none(15)),
                ],
            ),
            (
                "Win and a letter",
                3,
                7,
                vec![
                    (10, down(WIN, true)),
                    (20, goes(19)),
                    (30, Comes(vec![Cmd::Enter { x: 1, y: 1 }], vec![])),
                    (40, none(19)),
                ],
            ),
            ("on the window in front", 3, 3, vec![(10, goes(32))]),
            (
                "neither known, as on no desktop",
                0,
                0,
                vec![(10, goes(32))],
            ),
            (
                "not known what is under it",
                3,
                0,
                vec![(10, none(32)), (10 + TYPES_ON, goes(33))],
            ),
        ];
        // Also let go of only once this helper is there.
        let all = [true, false].map(|whole| cases.iter().map(move |c| (whole, c)));
        for (whole, &(case, in_front, under, ref then)) in all.into_iter().flatten() {
            let case = format!("{case}, let go of before: {whole}");
            // The helper before this one looked last as the cursor was on 9.
            let page: &'static HeldPage = page();
            InFront::new(Some(page)).look([(in_front, false), (9, false)], 500);
            let mut front = InFront::new(Some(page));
            let (mut ago, mut off) = (0, false);
            let mut comes = |front: &mut InFront, all: &[Cmd], now: u32| {
                let mut batch = all.to_vec();
                only_for_front(&mut batch, front, ago, &mut off, now);
                for c in all {
                    if let Cmd::Ago(ms) = c {
                        ago = *ms;
                    }
                }
                let down = |c: &Cmd| match *c {
                    Cmd::Key { code, down: true } => Some(code),
                    Cmd::Button { down: true, .. } => Some(BTN_LEFT),
                    _ => None,
                };
                batch.iter().filter_map(down).collect::<Vec<_>>()
            };
            let (at, mut looked) = (1000, 1000);
            front.look([(in_front, false), (under, true)], at);
            let to = Cmd::Motion(crate::inject::Pos::new(5, 5));
            let (made, over) = ([Cmd::Ago(200), to], [Cmd::Ago(0)]);
            let batches = match whole {
                true => [
                    [&made[..], &click].concat(),
                    [&typed(30)[..], &over].concat(),
                ],
                false => [[&made[..], &click[..1], &over].concat(), vec![press(false)]],
            };
            for batch in batches {
                assert_eq!(comes(&mut front, &batch, at), [0; 0], "{case}: the click");
            }
            let mut is = in_front;
            for (after, then) in then {
                // As often as the helper does.
                while looked + 200 < at + after {
                    looked += 200;
                    front.look([(is, false), (under, true)], looked);
                }
                match then {
                    Front(window) => {
                        is = *window;
                        front.look([(is, false), (under, true)], at + after);
                    }
                    Comes(all, goes) => {
                        let got = comes(&mut front, all, at + after);
                        assert_eq!(got, *goes, "{case}, {after} ms after");
                    }
                }
            }
        }
    }

    #[test]
    fn what_was_let_go_of_for_the_helper_before_is_not_let_go_of_again() {
        let key = |code, down| Cmd::Key { code, down };
        let button = |down| Cmd::Button {
            button: BUTTON_LEFT,
            down,
        };
        let mut go = LetGo::new([30, 31, 32, BTN_LEFT].into_iter());
        assert!(go.has(30) && go.has(BTN_LEFT) && !go.has(33));
        let up = |_| false;
        assert!(!go.again(&key(33, false), up), "another key");
        assert!(go.again(&key(30, false), up) && go.again(&button(false), up));
        assert!(!go.again(&key(30, false), up), "only once");
        assert!(!go.again(&key(31, true), up), "pressed again");
        assert!(!go.again(&key(31, false), up), "and that one goes up");
        assert!(
            !go.again(&key(32, false), |c| c == 32),
            "what is down all the same goes up"
        );
    }

    /// The server says with a `Leave` that nobody holds anything, and then
    /// tells of the release that was on its way as the connection was lost.
    #[test]
    fn what_was_held_as_the_connection_was_lost_goes_up_once() {
        let key = |down| Cmd::Key { code: 30, down };
        let holds = Cmd::HoldsKey {
            code: 30,
            down: true,
        };
        let enter = Cmd::Enter { x: 1, y: 1 };
        for ended in [Cmd::Leave, Cmd::Disconnected] {
            let mut r = Repeating::new(State::new(Screen::new(vec![desk()]).unwrap()));
            let (mut go, mut ops) = (LetGo::default(), Vec::new());
            for c in [enter, key(true), Cmd::Lost, ended, enter, holds, key(false)] {
                go.handles(&mut r, c, false, |_| false, &mut ops);
            }
            let keys = |ops: &[Op]| -> Vec<bool> {
                let of = |op: &Op| match op {
                    Op::Key { down, .. } => Some(*down),
                    _ => None,
                };
                ops.iter().filter_map(of).collect()
            };
            assert_eq!(keys(&ops), [true, false], "{ended:?}");
            ops.clear();
            for c in [key(true), key(false)] {
                go.handles(&mut r, c, false, |_| false, &mut ops);
            }
            assert_eq!(keys(&ops), [true, false], "{ended:?}: the next one");
        }
    }

    /// The server has the user's Floe let go of a key that an input helper left
    /// down and that no other helper is there for.
    #[test]
    fn a_key_that_the_other_side_pressed_goes_up_right_away_once_told_of_it_and_its_release() {
        let mut r = Repeating::new(State::new(Screen::new(vec![desk()]).unwrap()));
        let (mut go, mut ops) = (LetGo::default(), Vec::new());
        go.handles(&mut r, Cmd::Enter { x: 1, y: 1 }, false, |_| true, &mut ops);
        ops.clear();
        let key = |down| Cmd::Key { code: 29, down };
        let op = |down| Op::Key { code: 29, down };
        go.handles(&mut r, key(false), false, |_| true, &mut ops);
        assert_eq!(ops, [], "not its own");
        let holds = Cmd::HoldsKey {
            code: 29,
            down: true,
        };
        for c in [holds, key(false)] {
            go.handles(&mut r, c, false, |_| true, &mut ops);
        }
        assert_eq!(ops, [op(false)]);
        for c in [key(true), key(false)] {
            go.handles(&mut r, c, false, |_| false, &mut ops);
        }
        assert_eq!(ops, [op(false), op(true), op(false)], "pressed again");
    }

    #[test]
    fn what_was_let_go_of_for_the_helper_before_goes_down_the_next_time() {
        let mut r = Repeating::new(State::new(Screen::new(vec![desk()]).unwrap()));
        let mut go = LetGo::new([30, BTN_LEFT].into_iter());
        let mut ops = Vec::new();
        let button = |down| Cmd::Button {
            button: BUTTON_LEFT,
            down,
        };
        for c in [
            Cmd::Enter { x: 1, y: 1 },
            Cmd::HoldsKey {
                code: 30,
                down: true,
            },
            Cmd::HoldsButton {
                button: BUTTON_LEFT,
                down: true,
            },
        ] {
            go.handles(&mut r, c, false, |_| false, &mut ops);
        }
        ops.clear();
        for c in [
            button(false),
            Cmd::Key {
                code: 30,
                down: false,
            },
        ] {
            go.handles(&mut r, c, false, |_| false, &mut ops);
        }
        assert_eq!(ops, [], "let go of before");
        assert_eq!(r.state.pressed().count(), 0);
        for down in [true, false] {
            go.handles(&mut r, button(down), false, |_| false, &mut ops);
        }
        let op = |down| Op::Button {
            code: BTN_LEFT,
            down,
        };
        assert_eq!(ops, [op(true), op(false)], "the next click");
    }

    /// A page as the service makes it, and the note of a helper that starts.
    fn page() -> &'static HeldPage {
        Box::leak(Box::default())
    }

    fn left_of(page: &'static HeldPage, last: Option<u32>) -> Vec<u32> {
        let mut next = HeldNote::new(Some(page));
        next.hears(&Cmd::Leave);
        next.let_go(last)
            .into_iter()
            .map(|(code, _)| code)
            .collect()
    }

    #[test]
    fn what_a_helper_ended_with_is_there_for_the_next_at_any_moment() {
        let page = page();
        let mut note = HeldNote::new(Some(page));
        assert_eq!(left_of(page, Some(0)), []);
        assert!(!holds_any(page));
        // About to be pressed, pressed, and with a key more.
        note.puts([BTN_LEFT].into_iter(), 100, || Some(50));
        assert_eq!(left_of(page, Some(100)), [BTN_LEFT]);
        assert!(holds_any(page));
        note.went_in([BTN_LEFT].into_iter(), 101);
        note.puts([119, BTN_LEFT].into_iter(), 200, || Some(101));
        note.went_in([119, BTN_LEFT].into_iter(), 201);
        assert_eq!(left_of(page, Some(201)), [119, BTN_LEFT]);
        // A release that is about to go in may not have.
        note.puts([119].into_iter(), 300, || Some(200));
        assert_eq!(left_of(page, Some(300)), [119, BTN_LEFT]);
        note.went_in([119].into_iter(), 301);
        assert_eq!(left_of(page, Some(301)), [119]);
        // Let go of, or another side has it.
        note.holds([].into_iter());
        assert_eq!(left_of(page, Some(301)), []);
        assert!(!holds_any(page));
    }

    #[test]
    fn what_a_helper_held_goes_up_with_no_next_one_and_the_button_first() {
        // Ctrl, A, Pause and the left button.
        let held = [29, 30, 119, BTN_LEFT];
        let ended = || {
            let page = page();
            let mut note = HeldNote::new(Some(page));
            note.puts(held.into_iter(), 100, || Some(50));
            note.went_in(held.into_iter(), 101);
            assert!(holds_any(page));
            page
        };
        let up = [(BTN_LEFT, false), (29, false), (30, false), (119, false)];
        let page = ended();
        let put = std::cell::RefCell::new(Vec::new());
        let puts = |held: &[(u32, bool)]| {
            put.borrow_mut().extend_from_slice(held);
            true
        };
        // Ended while it waits, the keys are there for the next helper.
        let waits = || {
            assert_eq!(*put.borrow(), up[..1]);
            assert_eq!(left_of(page, Some(200)), held[..3]);
        };
        let_go_of_held(page, Some(101), || 200, puts, waits);
        assert_eq!(*put.borrow(), up);
        assert!(!holds_any(page));
        assert!(left_of(page, Some(200)).is_empty());
        // Once: nothing is left to let go of.
        let_go_of_held(page, Some(200), || 300, |_| panic!("again"), || {});

        // It did not go in: all is there for the next helper.
        let page = ended();
        let_go_of_held(page, Some(101), || 200, |_| false, || panic!("no drop"));
        assert_eq!(left_of(page, Some(200)), held);
        // Without a button or without a key there is nothing to wait for.
        for alone in [29, BTN_LEFT] {
            let page = self::page();
            let mut note = HeldNote::new(Some(page));
            note.puts([alone].into_iter(), 100, || Some(50));
            let_go_of_held(page, Some(100), || 200, |_| true, || panic!("{alone}"));
            assert!(!holds_any(page));
        }
        // Other input since: they may be held at this computer.
        for last in [Some(102), None] {
            let page = ended();
            let_go_of_held(page, last, || 200, |_| panic!("{last:?}"), || {});
            assert_eq!(left_of(page, Some(101)), held);
        }
    }

    #[test]
    fn nothing_is_let_go_of_after_other_input() {
        let page = page();
        let mut note = HeldNote::new(Some(page));
        let held = || [BTN_LEFT].into_iter();
        let at = u32::MAX - 5;
        note.puts(held(), at, || None);
        note.went_in(held(), at);
        for (last, left) in [
            (Some(at), &[BTN_LEFT][..]),
            (Some(at - 1), &[BTN_LEFT]),
            (Some(at + 1), &[]),
            (Some(3), &[]),
            (None, &[]),
        ] {
            assert_eq!(left_of(page, last), left, "{last:?}");
        }
        // Nothing went in: the button may be held at this computer since.
        note.holds(held());
        assert_eq!(left_of(page, Some(3)), []);
        // Nor does a move that goes in after that make it this helper's.
        note.puts(held(), 10, || Some(3));
        note.went_in(held(), 11);
        assert_eq!(left_of(page, Some(11)), []);
        note.puts(held(), 20, || Some(11));
        note.went_in(held(), 21);
        assert_eq!(left_of(page, Some(21)), []);
        // It does once all was let go of.
        note.went_in([].into_iter(), 30);
        note.puts(held(), 40, || Some(35));
        note.went_in(held(), 41);
        assert_eq!(left_of(page, Some(41)), [BTN_LEFT]);
    }

    /// The virtual keys of a US keyboard, as far as the tests need them.
    fn vk_of(scan: u16) -> u16 {
        match scan {
            0x1C | 0xE01C => 0x0D,
            0x1D => 0xA2,
            0xE01D => 0xA3,
            0x1E => 0x41,
            0x47 | 0xE047 => 0x24,
            _ => 0,
        }
    }

    /// A button and Pause held as the helper ended, and what came here until
    /// the server said that nobody has them.
    #[test]
    fn other_input_leaves_down_only_what_it_pressed() {
        let click = Pressed::buttons(1);
        let (mv, pause, a) = (
            Pressed::buttons(0),
            Pressed::key(VK_PAUSE, 0x1D, 4),
            Pressed::key(0x41, 0x1E, 0),
        );
        let both = [119, BTN_LEFT];
        for (what, inputs, last, let_go) in [
            ("nothing", &[][..], 100, &both[..]),
            ("the mouse moved", &[(150, mv)], 150, &both),
            ("another key", &[(150, a), (160, mv)], 160, &both),
            ("the button", &[(150, mv), (160, click)], 160, &[119]),
            ("the key", &[(150, pause)], 150, &[BTN_LEFT]),
            ("both", &[(150, pause), (150, click)], 150, &[]),
            (
                "the mouse moved, and what was not seen",
                &[(150, mv)],
                151,
                &[],
            ),
        ] {
            let page = page();
            let mut ended = HeldNote::new(Some(page));
            ended.puts(both.into_iter(), 100, || Some(50));
            ended.went_in(both.into_iter(), 100);
            let mut next = HeldNote::new(Some(page));
            {
                let left = next.left().unwrap();
                let mut left = lock(&left);
                assert!(left.watched(Some(100)));
                for (at, pressed) in inputs {
                    left.input(*at, pressed, vk_of);
                }
            }
            // The one after, had this one ended as well.
            assert_eq!(left_of(page, Some(last)), let_go, "{what}, the one after");
            next.hears(&Cmd::Leave);
            let got = next.let_go(Some(last));
            let got: Vec<u32> = got.into_iter().map(|(code, _)| code).collect();
            assert_eq!(got, let_go, "{what}");
        }
    }

    #[test]
    fn input_before_it_was_looked_at_leaves_all_down() {
        let page = page();
        HeldNote::new(Some(page)).puts([BTN_LEFT].into_iter(), 100, || None);
        for (watched, last) in [(Some(101), 101), (None, 100), (Some(101), 300)] {
            let mut next = HeldNote::new(Some(page));
            {
                let left = next.left().unwrap();
                let mut left = lock(&left);
                assert!(!left.watched(watched));
                left.input(300, &Pressed::Nothing, vk_of);
            }
            next.hears(&Cmd::Leave);
            assert_eq!(next.let_go(Some(last)), []);
        }
        // One that could not be read.
        let next = HeldNote::new(Some(page));
        let left = next.left().unwrap();
        assert!(lock(&left).watched(Some(100)));
        lock(&left).missed();
        lock(&left).input(300, &Pressed::Nothing, vk_of);
        assert_eq!(page[0].load(Ordering::Relaxed), 100);
    }

    #[test]
    fn a_raw_press_is_told_as_the_key_or_button_it_is() {
        let has = |p: Pressed, code| p.has(code, vk_of);
        // Down and up, moves and the wheel.
        for (flags, code) in RAW_BUTTONS.iter().map(|&(code, flag)| (flag, code)) {
            for &(other, _) in RAW_BUTTONS {
                assert_eq!(has(Pressed::buttons(flags), other), other == code);
            }
            assert_eq!(Pressed::buttons(flags << 1), Pressed::Nothing);
        }
        assert_eq!(Pressed::buttons(0x0400), Pressed::Nothing);
        assert!(has(Pressed::buttons(0x0005), BTN_LEFT));
        // A key by its scan code, or as the same virtual key.
        let (enter, pad_enter) = (28, 96);
        assert!(has(Pressed::key(0x0D, 0x1C, 0), enter));
        assert!(has(Pressed::key(0x0D, 0x1C, 2), enter));
        assert!(has(Pressed::key(0x0D, 0x1C, 0), pad_enter));
        assert!(!has(Pressed::key(0x0D, 0x1C, 1), enter));
        // The left Ctrl is not the right one, whose virtual key is the same
        // in raw input.
        let (left, right) = (Pressed::key(0x11, 0x1D, 0), Pressed::key(0x11, 0x1D, 2));
        assert!(has(left, 29) && !has(left, 97));
        assert!(has(right, 97) && !has(right, 29));
        assert!(!has(Pressed::buttons(1), enter) && !has(Pressed::key(0x0D, 0x1C, 0), BTN_LEFT));
    }

    #[test]
    fn only_what_the_server_says_nobody_has_is_let_go_of() {
        let page = page();
        let enter = Cmd::Enter { x: 1, y: 1 };
        for (says, due) in [(Cmd::Kept, false), (enter, false), (Cmd::Leave, true)] {
            HeldNote::new(Some(page)).puts([BTN_LEFT].into_iter(), 7, || None);
            let mut next = HeldNote::new(Some(page));
            assert!(!next.due());
            next.hears(&Cmd::Helped(true));
            assert!(!next.due());
            next.hears(&says);
            assert_eq!(next.due(), due, "{says:?}");
        }
        // Ended before it heard of it, the one after knows of it still, and
        // of when it was put in.
        let mut unheard = HeldNote::new(Some(page));
        unheard.puts([].into_iter(), 9, || Some(7));
        unheard.went_in([].into_iter(), 9);
        assert_eq!(left_of(page, Some(7)), [BTN_LEFT]);
        assert_eq!(left_of(page, Some(8)), []);
        // Said by the server that the user's Floe has it: gone from there too.
        let mut next = HeldNote::new(Some(page));
        next.hears(&Cmd::Kept);
        assert_eq!(left_of(page, Some(7)), []);
        // No memory: nothing is noted.
        let mut none = HeldNote::new(None);
        none.puts([BTN_LEFT].into_iter(), 1, || None);
        assert!(!none.due());
    }

    /// A 0.4 server has the cursor enter, and says what the user's Floe holds
    /// right behind that.
    #[test]
    fn an_older_server_lists_what_others_have_as_the_cursor_enters() {
        let enter = Cmd::Enter { x: 1, y: 1 };
        let key = Cmd::Key {
            code: 30,
            down: true,
        };
        let holds_key = Cmd::HoldsKey {
            code: 119,
            down: true,
        };
        let holds_left = Cmd::HoldsButton {
            button: BUTTON_LEFT,
            down: true,
        };
        let both = [119, BTN_LEFT];
        for (says, let_go) in [
            (&[enter][..], None),
            (&[enter, key], Some(&both[..])),
            (&[enter, Cmd::Leave], Some(&both)),
            (&[enter, holds_key], None),
            (&[enter, holds_key, key], Some(&[BTN_LEFT])),
            (&[enter, holds_left, Cmd::Leave], Some(&[119])),
            (&[enter, holds_key, holds_left, key], Some(&[])),
            (&[enter, Cmd::Kept, key], None),
            // One of 0.5 would have said so before.
            (
                &[
                    Cmd::Word {
                        word: 1,
                        sent: 0,
                        on: false,
                    },
                    enter,
                    key,
                ],
                None,
            ),
        ] {
            let page = page();
            let mut ended = HeldNote::new(Some(page));
            ended.puts(both.into_iter(), 100, || Some(50));
            ended.went_in(both.into_iter(), 100);
            let mut next = HeldNote::new(Some(page));
            for c in says {
                assert!(!next.due(), "{says:?}");
                next.hears(c);
            }
            assert_eq!(next.due(), let_go.is_some(), "{says:?}");
            if let Some(let_go) = let_go {
                let got = next.let_go(Some(100));
                let got: Vec<u32> = got.into_iter().map(|(code, _)| code).collect();
                assert_eq!(got, let_go, "{says:?}");
            }
        }
    }

    /// The pixel Windows puts the cursor on for normalized `n`.
    fn pixel(n: i32, origin: i32, size: u32) -> i64 {
        i64::from(origin) + i64::from(n) * i64::from(size) / 65536
    }

    #[test]
    fn what_the_other_side_left_down_is_put_right_and_no_other_key_is() {
        // A as VK 0x41, the left and right Ctrl as 0xA2 and 0xA3, Home
        // (extended) and the number pad's 7 as 0x24.
        let vk_of = |scan: u16| match scan {
            0x1E => 0x41,
            0x1D => 0xA2,
            0xE01D => 0xA3,
            0x47 | 0xE047 => 0x24,
            _ => 0,
        };
        let up = |vk, scan, extended: bool| Input::Key {
            vk,
            scan,
            flags: KEYEVENTF_KEYUP | if extended { KEYEVENTF_EXTENDEDKEY } else { 0 },
        };
        let left_up = Input::Mouse {
            dx: 0,
            dy: 0,
            data: 0,
            flags: MOUSEEVENTF_LEFTUP,
        };
        let none = BTreeSet::new();
        let down = |vks: &'static [u16]| move |vk| vks.contains(&vk);
        let gone = |codes: &[u32]| codes.iter().map(|&c| (c, false)).collect::<Vec<_>>();
        let all = down(&[0x01, 0x41, 0xA3]);
        assert_eq!(
            leftovers(&gone(&[30, 97, BTN_LEFT]), &none, vk_of, |_| false),
            []
        );
        // Those of the other side alone: A may be down under a finger.
        assert_eq!(leftovers(&[], &none, vk_of, all), []);
        assert_eq!(
            leftovers(&gone(&[97, BTN_LEFT]), &none, vk_of, all),
            [up(0xA3, 0x1D, true), left_up]
        );
        // Pressed anew on the other side: that one's.
        assert_eq!(leftovers(&[(BTN_LEFT, true)], &none, vk_of, all), []);
        // Pressed here since: this side's to let go of.
        let held = BTreeSet::from([30, BTN_LEFT]);
        assert_eq!(leftovers(&gone(&[30, BTN_LEFT]), &held, vk_of, all), []);
        // Held as the input came here: a modifier the other side let go of
        // goes down again, another key does not.
        let held = BTreeSet::from([29, 30]);
        let both = [(29, true), (30, true)];
        assert_eq!(
            leftovers(&both, &held, vk_of, |_| false),
            [Input::Key {
                vk: 0,
                scan: 0x1D,
                flags: KEYEVENTF_SCANCODE
            }]
        );
        assert_eq!(leftovers(&both, &held, vk_of, down(&[0xA2, 0x41])), []);
        // One virtual key of two keys: not while either is held.
        assert_eq!(
            leftovers(&gone(&[71]), &none, vk_of, down(&[0x24, 0x67])),
            [up(0x24, 0x47, false), up(0x67, 0x47, false)]
        );
        let home = BTreeSet::from([102]);
        assert_eq!(leftovers(&gone(&[71]), &home, vk_of, down(&[0x24])), []);
    }

    /// The input comes and goes back in one batch: what the other side holds
    /// is over with that, and stays down.
    #[test]
    fn what_the_other_side_had_is_noted_before_the_input_goes_back_to_it() {
        let (w, shift) = (17, 42);
        let enter = Cmd::Enter { x: 1, y: 1 };
        let holds = |code, down| Cmd::HoldsKey { code, down };
        // The last is what is looked at later.
        type Keys<'a> = &'a [(u32, bool)];
        let moves = Cmd::Motion(crate::inject::Pos::new(2, 2));
        let cases: [(&[Cmd], Option<Keys>, Keys); 7] = [
            (
                &[moves, moves, moves, Cmd::Kept, enter, holds(w, true)],
                Some(&[]),
                &[(w, true)],
            ),
            (
                &[enter, holds(w, true), holds(shift, true), Cmd::Kept],
                Some(&[(w, true), (shift, true)]),
                &[],
            ),
            (&[Cmd::Kept, enter, holds(w, true)], Some(&[]), &[(w, true)]),
            (
                &[
                    holds(w, true),
                    Cmd::Kept,
                    enter,
                    holds(shift, true),
                    Cmd::Kept,
                ],
                Some(&[(w, true), (shift, true)]),
                &[],
            ),
            (
                &[holds(w, true), Cmd::Kept, enter, holds(w, false)],
                Some(&[(w, true)]),
                &[(w, false)],
            ),
            (
                &[enter, holds(w, true), holds(shift, false)],
                None,
                &[(w, true), (shift, false)],
            ),
            (
                &[
                    Cmd::HoldsButton {
                        button: 1,
                        down: true,
                    },
                    Cmd::Kept,
                ],
                Some(&[(0x110, true)]),
                &[],
            ),
        ];
        for (batch, first, later) in cases {
            let mut had = Had::of(batch);
            assert_eq!(had.first.as_deref(), first, "{batch:?}");
            let now = Instant::now();
            let mut taken = Taken::default();
            for &(code, held) in had.first.iter().flatten() {
                taken.take(code, held, true, now);
            }
            if had.first.is_some() {
                taken.leaves(now);
                taken.all();
            }
            // The injector takes moves out before it gets to the rest.
            for c in batch.iter().filter(|c| **c != moves) {
                if let Some((code, held)) = had.next(c) {
                    taken.take(code, held, true, now);
                }
            }
            assert_eq!(taken.look_at().is_some(), !later.is_empty(), "{batch:?}");
            assert_eq!(taken.all(), later, "{batch:?}");
        }
    }

    #[test]
    fn what_the_other_side_had_is_looked_at_once_and_not_after_the_input_left() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut taken = Taken::default();
        assert_eq!(taken.look_at(), None);
        taken.take(29, true, true, t);
        taken.take(30, false, true, ms(10));
        taken.take(29, true, true, ms(20));
        assert_eq!(taken.look_at(), Some(ms(270)));
        assert_eq!(taken.all(), [(30, false), (29, true)]);
        assert_eq!((taken.look_at(), taken.all()), (None, vec![]));
        // The input goes back before that: the key held is held there.
        taken.take(29, true, true, t);
        taken.leaves(ms(5));
        assert_eq!((taken.look_at(), taken.all()), (None, vec![]));
        taken.take(29, true, true, t);
        taken.take(30, false, true, t);
        taken.leaves(ms(5));
        assert_eq!(taken.look_at(), Some(ms(5)));
        assert_eq!(taken.all(), [(30, false)]);
    }

    /// The user's Floe lets go of a drag with a window in front for which
    /// Windows drops that: the files are to drop where the cursor is then.
    #[test]
    fn what_the_other_side_cannot_let_go_of_is_looked_at_right_away() {
        let t = Instant::now();
        let mut taken = Taken::default();
        taken.now(t);
        assert_eq!(taken.look_at(), None, "there is nothing to look at");
        taken.take(BTN_LEFT, false, true, t);
        taken.now(t);
        assert_eq!(taken.look_at(), Some(t));
        assert_eq!(taken.all(), [(BTN_LEFT, false)]);
        assert!(is_button(BTN_LEFT) && !is_button(30));
    }

    #[test]
    fn what_the_other_side_let_go_of_goes_up_before_it_is_pressed_again() {
        let t = Instant::now();
        let mut taken = Taken::default();
        taken.take(29, true, true, t);
        taken.take(BTN_LEFT, false, true, t);
        assert!(!taken.pressed(30), "the other side did not have it");
        assert!(!taken.pressed(29), "it is held");
        assert!(taken.pressed(BTN_LEFT));
        assert!(!taken.pressed(BTN_LEFT), "once");
        // The rest is looked at as before.
        assert!(taken.look_at().is_some());
        assert_eq!(taken.all(), [(29, true)]);
        taken.take(BTN_LEFT, false, true, t);
        assert!(taken.pressed(BTN_LEFT));
        assert_eq!((taken.look_at(), taken.all()), (None, vec![]));
    }

    #[test]
    fn what_the_other_side_let_go_of_and_is_up_is_not_looked_at_again() {
        let t = Instant::now();
        let mut taken = Taken::default();
        // The release went in there: a press that comes before this would be
        // looked at is a new one.
        taken.take(BTN_LEFT, false, false, t);
        assert_eq!((taken.look_at(), taken.all()), (None, vec![]));
        // Nor is what was told of it before.
        taken.take(BTN_LEFT, true, true, t);
        taken.take(BTN_LEFT, false, false, t);
        assert_eq!((taken.look_at(), taken.all()), (None, vec![]));
        // What is held there and up here is: it may have to go down again.
        taken.take(29, true, false, t);
        taken.take(BTN_LEFT, false, false, t);
        assert!(taken.look_at().is_some());
        assert_eq!(taken.all(), [(29, true)]);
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
    fn a_button_is_pressed_and_let_go_of_where_it_was() {
        // A monitor left of the main one.
        let desk = Rect {
            x: -1920,
            y: 0,
            w: 4480,
            h: 1440,
        };
        let one = |op: Op| {
            let mut out = Vec::new();
            assert!(inputs_of(&op, &desk, &mut out));
            assert_eq!(out.len(), 1);
            out[0]
        };
        for code in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
            for (down, (x, y)) in [(true, (-1900, 7)), (false, (2559, 1439))] {
                let button = one(Op::Button { code, down });
                let to = one(Op::MoveTo {
                    x: x as f32,
                    y: y as f32,
                });
                let (
                    Input::Mouse { data, flags, .. },
                    Input::Mouse {
                        dx, dy, flags: how, ..
                    },
                ) = (button, to)
                else {
                    panic!("{button:?}, {to:?}");
                };
                let want = Input::Mouse {
                    dx,
                    dy,
                    data,
                    flags: flags | how,
                };
                assert_eq!(placed(button, (x, y), &desk), want);
                assert_ne!(how & MOUSEEVENTF_VIRTUALDESK, 0);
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

    /// What a stroke of moves 1 ms apart, `at_once` of them each time, comes
    /// to at a window that takes `takes` ms for each: how far the line it
    /// draws passes from the stroke, in pixels, and how late it is at worst.
    /// Its thread runs for 10 ms, then not for `away` ms, as on a computer
    /// whose processor others keep busy.
    /// Windows merges the moves waiting as seen with a window of our own (see
    /// [`uncoalesced`]).
    fn drawn(stroke: &[(i32, i32)], at_once: usize, takes: f64, away: f64) -> (f64, f64) {
        let start = Instant::now();
        let keep = Keep { all: 1, most: 9 };
        let mut turns = Turns::default();
        let mut out = Vec::new();
        // The moves waiting (which of the stroke, kept apart), when each
        // came, and those the window took, with when it was done.
        let mut waiting: std::collections::VecDeque<(usize, bool, f64)> = Default::default();
        let mut free = 0.0f64;
        let mut took = vec![(0, 0.0)];
        let mut take = |waiting: &mut std::collections::VecDeque<(usize, bool, f64)>, until| {
            while let Some(&(i, _, came)) = waiting.front()
                && free.max(came) < until
            {
                free = free.max(came);
                if free % (10.0 + away) >= 10.0 {
                    free += 10.0 + away - free % (10.0 + away);
                }
                free += takes;
                took.push((i, free));
                waiting.pop_front();
            }
        };
        for from in (1..stroke.len()).step_by(at_once) {
            let points = &stroke[from..stroke.len().min(from + at_once)];
            let t = (from + points.len() - 1) as f64;
            take(&mut waiting, t);
            let now = start + Duration::from_millis(t as u64);
            turns.choose(Some(stroke[from - 1]), points, keep, now, &mut out);
            for &(i, apart) in &out {
                match waiting.back_mut() {
                    Some(last) if !last.1 => *last = (from + i, apart, last.2),
                    _ => waiting.push_back((from + i, apart, t)),
                }
            }
        }
        take(&mut waiting, f64::INFINITY);
        let (mut off, mut late) = (0.0f64, 0.0f64);
        for two in took.windows(2) {
            let ((a, _), (b, done)) = (two[0], two[1]);
            late = late.max(done - (a + 1) as f64);
            for i in a + 1..b {
                off = off.max(off_segment(stroke[i], stroke[a], stroke[b]));
            }
        }
        (off, late)
    }

    /// 800 moves of a stroke 40 px up and down, `step` px a move.
    fn zigzag(step: f64) -> Vec<(i32, i32)> {
        (0..=800)
            .map(|i| {
                let d = f64::from(i) * step;
                let u = (d / 50.0).rem_euclid(4.0);
                let up = if u < 1.0 {
                    u
                } else if u < 3.0 {
                    2.0 - u
                } else {
                    u - 4.0
                };
                (d.round() as i32, (40.0 * up).round() as i32)
            })
            .collect()
    }

    fn circle(step: f64) -> Vec<(i32, i32)> {
        (0..=800)
            .map(|i| {
                let a = f64::from(i) * step / 100.0;
                let (sin, cos) = a.sin_cos();
                (
                    (100.0 * sin).round() as i32,
                    (100.0 - 100.0 * cos).round() as i32,
                )
            })
            .collect()
    }

    #[test]
    fn a_stroke_keeps_its_shape_at_a_slow_window_that_keeps_up() {
        for (takes, away) in [
            (0.05, 0.0),
            (2.0, 0.0),
            (4.0, 0.0),
            (8.0, 0.0),
            (10.0, 0.0),
            (1.0, 60.0),
        ] {
            // 100: held up on the way; a fast circle turns more in that time
            // than moves may go in at once.
            for at_once in [1, 2, 5, 13, 100] {
                for (stroke, most_off) in [
                    (zigzag(1.0), 2.0),
                    (zigzag(3.0), 4.0),
                    (circle(1.0), 2.0),
                    (circle(3.0), if at_once == 100 { 4.5 } else { 3.0 }),
                ] {
                    let (off, late) = drawn(&stroke, at_once, takes, away);
                    let what = format!(
                        "{takes} ms, {away} ms away, {at_once} at once, {:?}",
                        stroke[1]
                    );
                    assert!(off <= most_off, "{what}: {off} px off");
                    assert!(
                        late <= 60.0 + 1.5 * away + at_once as f64,
                        "{what}: {late} ms late"
                    );
                }
            }
        }
    }

    #[test]
    fn a_stroke_that_turns_all_the_time_is_not_all_kept_apart() {
        let start = Instant::now();
        let mut turns = Turns::default();
        let mut out = Vec::new();
        let mut kept = 0;
        for ms in 1..=2000u64 {
            let p = [(ms as i32 * 5, if ms % 2 == 0 { 40 } else { 0 })];
            let now = start + Duration::from_millis(ms);
            let from = Some((ms as i32 * 5 - 5, if ms % 2 == 0 { 0 } else { 40 }));
            turns.choose(from, &p, Keep { all: 1, most: 9 }, now, &mut out);
            assert_eq!(out.len(), 1);
            kept += usize::from(out[0].1);
        }
        assert!((160..=180).contains(&kept), "{kept}");
    }

    #[test]
    fn a_straight_stroke_is_merged_and_a_turn_is_not() {
        let keep = Keep { all: 1, most: 9 };
        let now = Instant::now();
        let mut out = Vec::new();
        let mut turns = Turns::default();
        let straight: Vec<_> = (1..=20).map(|x| (x, 0)).collect();
        turns.choose(Some((0, 0)), &straight, keep, now, &mut out);
        assert_eq!(out, [(19, false)]);
        // The turn itself, in the middle of those that came.
        let corner = [(30, 0), (40, 0), (40, 10), (40, 20)];
        turns.choose(Some((20, 0)), &corner, keep, now, &mut out);
        assert_eq!(out, [(1, true), (3, false)]);
        // (40, 20) went in before and cannot be kept any more: the one after.
        turns.choose(Some((40, 20)), &[(50, 20)], keep, now, &mut out);
        assert_eq!(out, [(0, true)]);
        // A button between a place and the turn there: that place stays anyway.
        turns.choose(Some((50, 20)), &[(60, 20)], keep, now, &mut out);
        assert_eq!(out, [(0, false)]);
        let mut unbroken = turns.clone();
        unbroken.choose(Some((60, 20)), &[(60, 40)], keep, now, &mut out);
        assert_eq!(out, [(0, true)]);
        turns.restart();
        turns.choose(Some((60, 20)), &[(60, 40)], keep, now, &mut out);
        assert_eq!(out, [(0, false)]);
    }

    #[test]
    fn the_end_of_a_stroke_that_comes_with_its_release_keeps_its_turns() {
        let to = |(x, y): (i32, i32)| Op::MoveTo {
            x: x as f32,
            y: y as f32,
        };
        let button = |down| Op::Button {
            code: BTN_LEFT,
            down,
        };
        let now = Instant::now();
        let mut out = Vec::new();
        let mut turns = Turns::default();
        let end = [(30, 0), (40, 0), (40, 10), (40, 20)].map(to);
        let mut ops = end.to_vec();
        ops.push(button(false));
        ops.extend([(50, 20), (50, 60)].map(to));
        turns.among(&ops, 1, Some((20, 0)), now, &mut out);
        assert_eq!(out, [1]);
        // It goes on from the places that went in before it came.
        let mut went = Vec::new();
        let mut turns = Turns::default();
        let keep = Keep { all: 1, most: 9 };
        turns.choose(Some((0, 0)), &[(10, 0), (20, 0)], keep, now, &mut went);
        let release = [to((20, 30)), button(false)];
        turns.among(&release, 1, Some((20, 0)), now, &mut out);
        assert_eq!(out, [0]);
        // A whole stroke at once, and moves with no button down.
        let whole = [
            to((0, 0)),
            to((0, 9)),
            button(true),
            to((9, 9)),
            to((9, 0)),
            button(false),
        ];
        turns.among(&whole, 0, Some((5, 5)), now, &mut out);
        assert_eq!(out, [3]);
        // A key in between is no end of the stroke.
        let key = Op::Key {
            code: 30,
            down: true,
        };
        let ops = [to((10, 0)), key, to((20, 0)), to((20, 10))];
        turns.among(&ops, 1, Some((0, 0)), now, &mut out);
        assert_eq!(out, [2]);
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

        // A key the other side pressed repeats here too, once this side has
        // it, and no more once it went back.
        ops.clear();
        for c in [
            Cmd::Enter { x: 0, y: 0 },
            Cmd::HoldsKey {
                code: 30,
                down: true,
            },
            key(30, true),
            Cmd::Kept,
            Cmd::Enter { x: 0, y: 0 },
            key(30, false),
        ] {
            r.handle(c, &mut ops);
        }
        ops.retain(|o| !matches!(o, Op::MoveTo { .. }));
        assert_eq!(
            ops,
            [Op::Key {
                code: 30,
                down: true
            }]
        );
        assert_eq!(r.repeats, 4);
    }

    #[test]
    fn a_key_the_other_side_is_not_told_of_goes_up_before_the_input_goes_there() {
        for paused in [false, true] {
            let mut r = Repeating::new(State::new(Screen::new(vec![desk()]).unwrap()));
            let mut ops = Vec::new();
            r.handle(Cmd::Enter { x: 0, y: 0 }, &mut ops);
            for code in [30, 42] {
                r.handle(Cmd::Key { code, down: true }, &mut ops);
            }
            ops.clear();
            // Not one that is up, nor one it does not hold.
            for code in [30, 30, 31] {
                match paused {
                    true => r.handle_paused(Cmd::LetGo { code }, &mut ops),
                    false => r.handle(Cmd::LetGo { code }, &mut ops),
                }
            }
            r.handle(Cmd::Kept, &mut ops);
            let up = Op::Key {
                code: 30,
                down: false,
            };
            assert_eq!(ops, [up], "{paused}");
        }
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

    #[test]
    fn what_goes_in_as_the_clock_stands_has_another_time_than_the_input_before() {
        assert_eq!(another_time(5000, 4984), None);
        assert_eq!(another_time(5000, 5000), Some(4999));
        // The one after it has the clock's again.
        assert_eq!(another_time(5000, 4999), None);
        assert_eq!(another_time(0, 0), Some(u32::MAX));
    }
}
