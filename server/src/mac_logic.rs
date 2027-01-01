//! The parts of the macOS capture that need no macOS calls, so their tests
//! run on every platform: key codes for the engine, modifier state from event
//! flags, buttons, wheel, screen geometry and the calls for the server sink.

use std::collections::VecDeque;
use std::io;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use proto::mac_keys;
use proto::{
    BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, SUBPIXELS, WHEEL_DELTA,
};

use crate::edge::Rect;
use crate::engine::{Engine, Out, key_bit};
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

/// The buttons macOS saw go down, a bit for each macOS number.
#[derive(Debug, Default)]
pub struct LetBy(u32);

impl LetBy {
    /// Button `number` goes `down` or up, and the engine says whether to
    /// `swallow` that: whether it is swallowed. A drag takes the buttons held
    /// along to a client, where they go up. macOS is to hear of it too: it
    /// would keep the button down, and begin no drag until the next press of
    /// it. The left one ends the drag, on the window that takes its drop.
    pub fn swallows(&mut self, number: i64, down: bool, swallow: bool) -> bool {
        let bit = u32::try_from(number)
            .ok()
            .and_then(|n| 1u32.checked_shl(n))
            .unwrap_or(0);
        let seen = self.0 & bit != 0;
        self.0 &= !bit;
        if down && !swallow {
            self.0 |= bit;
        }
        swallow && (down || !seen || number == 0)
    }
}

/// Whether a move that macOS gets, dragging with the button of macOS number
/// `drag`, is to go as one of the left button. A file drag that came over from
/// a client is `carried` with that one, `put_in` for whatever button the user
/// holds, and macOS hands the moves of any other to the window under the
/// cursor: the drag sees none. A `put_in` button whose release went missing
/// changes no move once the drag is over.
pub fn moves_sink(drag: Option<i64>, put_in: bool, carried: bool) -> bool {
    put_in && carried && drag.is_some_and(|number| number != 0)
}

/// A mouse button by its macOS number, or a key by its macOS code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    Button(i64),
    Key(u16),
}

/// What an event tells of the buttons and keys held, whether macOS was let to
/// see them go down or not (measured on macOS 26, for the events of a mouse
/// and a keyboard).
#[derive(Debug, Clone, Copy)]
pub struct Seen {
    /// The process that posted it, 0 for the mouse and the keyboard. Each
    /// tells only of its own.
    pub from: i64,
    /// When it was made.
    pub at: u64,
    /// Of a move: the button it is a drag with, the left one before the right
    /// one before the others, or that it is with none.
    pub drag: Option<Option<i64>>,
    /// Its CGEventFlags.
    pub flags: u64,
    /// The button or key it is of, and whether that goes down anew.
    pub of: Option<(Input, bool)>,
}

#[derive(Debug)]
struct Held {
    input: Input,
    from: i64,
    /// When it went down, as the event says.
    at: u64,
    /// The tap was off since: it may have gone up.
    doubt: bool,
}

/// The last time each mouse button went up, from a second tap, which hears of
/// it while the other one is off.
#[derive(Debug, Default)]
pub struct Ups(VecDeque<(Input, i64, u64)>);

impl Ups {
    /// Most of them kept: more only come of programs that post events.
    const MOST: usize = 64;

    pub const fn new() -> Ups {
        Ups(VecDeque::new())
    }

    /// `input` went up `at`, in an event posted by `from`.
    pub fn add(&mut self, input: Input, from: i64, at: u64) {
        self.0.retain(|u| (u.0, u.1) != (input, from));
        if self.0.len() == Ups::MOST {
            self.0.pop_front();
        }
        self.0.push_back((input, from, at));
    }

    /// Whether `h` went up since it is down, and before `then`.
    fn has(&self, h: &Held, then: Stamp) -> bool {
        self.0
            .iter()
            .any(|u| (u.0, u.1) == (h.input, h.from) && u.2 > h.at && made_before(u.2, then))
    }
}

/// What the tap saw go down and not up yet. macOS turns a tap off that does
/// not answer in time, and what goes up until it is on again is not seen. What
/// macOS keeps of the buttons and keys (`CGEventSourceButtonState`) has a
/// press the tap swallowed as up all along, so [`Ups`] tells, or the events
/// that come next.
#[derive(Debug, Default)]
pub struct Holds {
    held: Vec<Held>,
    /// Whether any of them is in doubt.
    doubt: bool,
    /// Whether the next move is to be asked: once after the tap was off, and
    /// after each button-up while a button is still in doubt.
    ask_move: bool,
    /// When the tap was last on again.
    on_again: Stamp,
}

impl Holds {
    /// How long the events the tap was too late for have to come first, in
    /// nanoseconds.
    const LATE_ONES: u64 = 100_000_000;

    /// The tap was off, and is on again `now`. Returns the keys other than modifiers that are up for
    /// `up`, the last one pressed first: no other event tells of those.
    pub fn tap_was_off(&mut self, now: Stamp, up: impl Fn(u16) -> bool) -> Vec<Input> {
        self.on_again = now;
        for h in &mut self.held {
            h.doubt = true;
        }
        let gone = self.take(|h| match h.input {
            Input::Key(k) if modifier_down(k, 0).is_none() => Some(up(k)).filter(|up| *up),
            _ => None,
        });
        self.ask_move = self.doubt;
        gone
    }

    /// What went up while the tap was off, as `ups` tells `now`. What goes up
    /// with the tap on comes to the tap itself, and so may one it was too late
    /// for, in the moment after it is on again ([`Holds::LATE_ONES`]).
    pub fn up_unseen(&mut self, now: Stamp, ups: &Ups) -> Vec<Input> {
        let then = self.on_again;
        if !self.doubt || now[0].saturating_sub(then[0]) < Holds::LATE_ONES {
            return Vec::new();
        }
        self.take(|h| ups.has(h, then).then_some(true))
    }

    /// Whether something may have gone up unseen, and an event (a `moved` one
    /// or another) is to be asked for it ([`Holds::gone`]).
    pub fn in_doubt(&self, moved: bool) -> bool {
        if moved { self.ask_move } else { self.doubt }
    }

    /// `input` goes `down` or up, in an event posted by `from`, made `at`.
    pub fn goes(&mut self, input: Input, down: bool, from: i64, at: u64) {
        let i = self.held.iter().position(|h| h.input == input);
        match (i, down) {
            (Some(i), true) => {
                self.held[i].doubt = false;
                self.held[i].at = at;
            }
            (Some(i), false) => {
                self.held.remove(i);
            }
            (None, true) => self.held.push(Held {
                input,
                from,
                at,
                doubt: false,
            }),
            (None, false) => return,
        }
        self.look_again();
        if !down && matches!(input, Input::Button(_)) {
            self.ask_move = self.doubt;
        }
    }

    /// What went up while the tap was off, as the event `seen` tells, which
    /// comes after that: the buttons in the order they went down, then the
    /// keys, the last one first. What it does not tell of counts as held.
    ///
    /// The tap is handed an event it was too late for once it is on again. One
    /// made before that does not tell that what it has as held still is.
    pub fn gone(&mut self, seen: &Seen) -> Vec<Input> {
        let old = made_before(seen.at, self.on_again);
        if !old && seen.drag.is_some() && self.held.iter().any(|h| h.doubt && h.from == seen.from) {
            self.ask_move = false;
        }
        let tells = |h: &Held| {
            if let Some((_, anew)) = seen.of.filter(|(input, _)| *input == h.input) {
                return Some(anew);
            }
            if h.from != seen.from {
                return None;
            }
            match (h.input, seen.drag) {
                (Input::Key(k), _) => modifier_down(k, seen.flags).map(|down| !down),
                (Input::Button(_), Some(None)) => Some(true),
                (Input::Button(b), Some(Some(with))) if b == with => Some(false),
                // Which of the others a drag names is not known.
                (Input::Button(b), Some(Some(with))) => (b < with && b < 2).then_some(true),
                (Input::Button(_), None) => None,
            }
        };
        self.take(|h| tells(h).filter(|up| *up || !old))
    }

    /// Takes out those in doubt that are up for `up`, which returns `None` for
    /// one it cannot tell of.
    fn take(&mut self, up: impl Fn(&Held) -> Option<bool>) -> Vec<Input> {
        let mut gone = Vec::new();
        self.held.retain_mut(|h| {
            let up = if h.doubt { up(h) } else { None };
            h.doubt &= up.is_none();
            if up == Some(true) {
                gone.push(h.input);
            }
            up != Some(true)
        });
        self.look_again();
        let (mut gone, keys): (Vec<_>, Vec<_>) = gone
            .into_iter()
            .partition(|i| matches!(i, Input::Button(_)));
        gone.extend(keys.into_iter().rev());
        gone
    }

    fn look_again(&mut self) {
        self.doubt = self.held.iter().any(|h| h.doubt);
        self.ask_move &= self.doubt;
    }
}

/// Tells the engine of the button-ups and key releases `up`, which the tap did
/// not see. macOS got them.
pub fn let_go(up: Vec<Input>, engine: &mut Engine, let_by: &mut LetBy, out: &mut Vec<Out>) {
    for input in up {
        match input {
            Input::Button(number) => {
                if let Some(b) = button_of(number) {
                    let swallow = engine.on_button(b, false, out);
                    let_by.swallows(number, false, swallow);
                }
            }
            Input::Key(key) => {
                let (vk, scan, ext) = engine_key(key);
                engine.on_key(vk, scan, ext, false, out);
            }
        }
    }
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

/// Jobs done one after the other on a thread of their own: what the event tap
/// has done with the cursor. The calls for it wait for the window server,
/// mostly for less than 1 ms, but for as long as 0.76 s when it is busy
/// (measured in a virtual machine). All input waits for the tap to answer, and
/// a button-up it does not answer in time goes to the local program under the
/// cursor.
pub(crate) struct Aside<J> {
    jobs: Sender<J>,
    left: Arc<(Mutex<Left>, Condvar)>,
    thread: JoinHandle<()>,
}

/// How many jobs were given and done.
#[derive(Default)]
struct Left {
    given: u64,
    done: u64,
    /// The job that puts the cursor back to the user, unless a later one takes
    /// it again.
    back: Option<Back>,
}

#[derive(Clone, Copy)]
struct Back {
    job: u64,
    at: (i32, i32),
    /// Since when the cursor is there.
    there: Option<Stamp>,
}

impl Left {
    /// Whether the cursor is still on its way back.
    fn coming(&self) -> bool {
        self.back.is_some_and(|b| b.there.is_none())
    }
}

/// What a job for [`Aside`] does with the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Put {
    /// It stays where it is.
    Not,
    /// Takes it from the user.
    Held,
    /// Puts it back to the user, here.
    Back((i32, i32)),
}

/// A time on each of the two clocks the time of an event may be on:
/// nanoseconds the system was up, and the ticks of `mach_absolute_time`, which
/// are not nanoseconds on every Mac.
pub(crate) type Stamp = [u64; 2];

/// Whether an event made at `made` was made before `then`. A time far from
/// both clocks says nothing.
fn made_before(made: u64, then: Stamp) -> bool {
    /// 10 s, in nanoseconds.
    const FAR: u64 = 10_000_000_000;
    then.iter()
        .any(|t| t.checked_sub(made).is_some_and(|d| d > 0 && d < FAR))
}

impl<J: Send + 'static> Aside<J> {
    /// `run` does a job, and `now` gives the time after it.
    pub(crate) fn new(
        name: &str,
        mut run: impl FnMut(J) + Send + 'static,
        now: impl Fn() -> Stamp + Send + 'static,
    ) -> io::Result<Aside<J>> {
        let (jobs, given) = channel();
        let left = Arc::<(Mutex<Left>, Condvar)>::default();
        let done = left.clone();
        let thread = thread::Builder::new().name(name.into()).spawn(move || {
            for job in given {
                run(job);
                let at = now();
                let mut left = crate::lock(&done.0);
                left.done += 1;
                let n = left.done;
                if let Some(b) = left.back.as_mut().filter(|b| b.job == n) {
                    b.there = Some(at);
                }
                drop(left);
                done.1.notify_all();
            }
        })?;
        Ok(Aside { jobs, left, thread })
    }

    /// Has `job`, which does `put` with the cursor, done after those before it.
    pub(crate) fn give(&self, job: J, put: Put) {
        let mut left = crate::lock(&self.left.0);
        if self.jobs.send(job).is_ok() {
            left.given += 1;
            match put {
                Put::Not => {}
                Put::Held => left.back = None,
                Put::Back(at) => {
                    left.back = Some(Back {
                        job: left.given,
                        at,
                        there: None,
                    });
                }
            }
        }
    }

    /// Whether a job is not done yet.
    pub(crate) fn busy(&self) -> bool {
        let left = crate::lock(&self.left.0);
        left.given > left.done
    }

    /// For an event made at `made` while the cursor was not back from a client
    /// yet: where it is put back. Such an event still has the place the cursor
    /// was held at, also when it comes a moment after the cursor is back.
    pub(crate) fn late(&self, made: u64) -> Option<(i32, i32)> {
        let back = crate::lock(&self.left.0).back?;
        back.there
            .is_none_or(|there| made_before(made, there))
            .then_some(back.at)
    }

    /// Waits for the cursor to be back, for `most` at most.
    pub(crate) fn wait_back(&self, most: Duration) {
        let left = crate::lock(&self.left.0);
        let _ = self
            .left
            .1
            .wait_timeout_while(left, most, |left| left.coming());
    }

    /// Returns once every job is done.
    pub(crate) fn finish(self) {
        drop(self.jobs);
        let _ = self.thread.join();
    }
}

/// An event tap that macOS turned off, and that a thread of its own
/// ([`Aside`]) turns on again: that call waits for the window server too, for
/// as long as 4.9 s (measured as [`Quiet`]), while events may come already.
#[derive(Debug, Default)]
pub(crate) struct Off(Mutex<Turning>);

#[derive(Debug, Default)]
struct Turning {
    /// It is to be turned on, and that has not begun.
    due: bool,
    /// It was, and [`Off::over`] has not told yet.
    on: bool,
}

impl Off {
    /// The tap is off: whether a job is to be given that calls
    /// [`turn_on`](Self::turn_on). Not when one is to begin still.
    pub(crate) fn found(&self) -> bool {
        let mut t = crate::lock(&self.0);
        t.on = false;
        !std::mem::replace(&mut t.due, true)
    }

    /// Turns the tap on with `enable`.
    pub(crate) fn turn_on(&self, enable: impl FnOnce()) {
        crate::lock(&self.0).due = false;
        enable();
        let mut t = crate::lock(&self.0);
        // Else it went off again meanwhile.
        t.on = !t.due;
    }

    /// Whether the tap is on again. True once.
    pub(crate) fn over(&self) -> bool {
        std::mem::take(&mut crate::lock(&self.0).on)
    }
}

/// When to ask the window server whether the event tap is still on. The answer
/// takes as long as 3.9 s while a file drag starts on a busy Mac (measured in a
/// virtual machine), and a tap that went off is turned on again only after it.
/// macOS tells the tap itself when it turns it off, so this is for when it did
/// not: not asked while events come, since the tap is on then, and seldom with
/// a button held.
#[derive(Debug, Default)]
pub(crate) struct Quiet {
    came: bool,
    /// Bit `n` set: button `n` is held.
    held: u64,
    /// How often in a row no event had come.
    times: u32,
}

/// How often [`Quiet::asks`] finds no event before it asks with a button held.
/// A drag that starts may bring none for some seconds.
const HELD_QUIET: u32 = 10;

impl Quiet {
    /// An event came: of the button of this number going down (true) or up,
    /// or another one.
    pub(crate) fn event(&mut self, button: Option<(i64, bool)>) {
        self.came = true;
        if let Some((number, down)) = button {
            let bit = 1 << number.clamp(0, 63);
            if down {
                self.held |= bit;
            } else {
                self.held &= !bit;
            }
        }
    }

    /// Whether to ask now. To be called once every second.
    pub(crate) fn asks(&mut self) -> bool {
        if std::mem::take(&mut self.came) {
            self.times = 0;
            return false;
        }
        self.times = self.times.wrapping_add(1);
        self.held == 0 || self.times.is_multiple_of(HELD_QUIET)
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
    use crate::engine::LeaveReason;
    use crate::engine::tests::{self as engine, drag_state, hit, single};
    use proto::Msg;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Instant;

    #[test]
    fn a_tap_that_goes_off_again_while_it_is_turned_on_is_turned_on_once_more() {
        let off = Off::default();
        assert!(!off.over());
        assert!(off.found());
        assert!(!off.found(), "the one job is to begin still");
        assert!(!off.over());
        off.turn_on(|| assert!(off.found(), "it began already"));
        assert!(!off.over(), "off again");
        off.turn_on(|| {});
        assert!(off.over());
        assert!(!off.over());
        assert!(off.found());
    }

    #[test]
    fn nothing_is_asked_while_events_come_and_seldom_with_a_button_held() {
        let mut q = Quiet::default();
        assert!(q.asks());
        q.event(None);
        assert!(!q.asks());
        assert!(q.asks());
        assert!(q.asks());
        q.event(Some((0, true)));
        q.event(Some((1, true)));
        q.event(Some((1, false)));
        // The drag starts, and no event comes for a while.
        assert!(!q.asks());
        for _ in 1..HELD_QUIET {
            assert!(!q.asks());
        }
        // Its button may have gone up with the tap off.
        assert!(q.asks());
        assert!(!q.asks());
        q.event(Some((0, false)));
        assert!(!q.asks());
        assert!(q.asks());
    }

    #[test]
    fn macos_hears_a_button_it_saw_go_down_go_up_on_a_client() {
        let mut l = LetBy::default();
        // The right one, taken along by a drag of the left one.
        assert!(!l.swallows(0, true, false));
        assert!(!l.swallows(1, true, false));
        assert!(!l.swallows(1, false, true), "it went up on the client");
        assert!(l.swallows(0, false, true), "the drag is ended elsewhere");
        // Both of a click on the client are the client's.
        assert!(l.swallows(1, true, true) && l.swallows(1, false, true));
        // A click here, and one after a button-up nobody saw.
        assert!(!l.swallows(1, true, false) && !l.swallows(1, false, false));
        assert!(!l.swallows(1, true, false));
        assert!(l.swallows(1, true, true) && l.swallows(1, false, true));
        assert!(l.swallows(40, true, true) && l.swallows(-1, false, true));
    }

    #[test]
    fn only_the_moves_of_a_drag_from_a_client_become_ones_of_the_left_button() {
        for other in [1, 2, 4] {
            assert!(moves_sink(Some(other), true, true));
            // The drag is over, its button-up went in or not: called off, not
            // begun, or the client is gone. The user's own right drag stays.
            assert!(!moves_sink(Some(other), true, false));
            assert!(!moves_sink(Some(other), false, false));
            // Another drag is made ready, its press not in yet.
            assert!(!moves_sink(Some(other), false, true));
        }
        assert!(!moves_sink(Some(0), true, true) && !moves_sink(None, true, true));
    }

    /// The capture as far as the buttons and keys go, with the engine.
    struct Tap {
        holds: Holds,
        let_by: LetBy,
        e: Engine,
        out: Vec<Out>,
        /// When the last event was made.
        now: u64,
    }

    /// A move of the mouse, dragging with `drag`.
    fn moved(drag: Option<i64>) -> Seen {
        Seen {
            from: 0,
            at: u64::MAX,
            drag: Some(drag),
            flags: 0,
            of: None,
        }
    }

    impl Tap {
        fn new((e, out): (Engine, Vec<Out>)) -> Tap {
            Tap {
                holds: Holds::default(),
                let_by: LetBy::default(),
                e,
                out,
                now: 0,
            }
        }

        fn off(&mut self) {
            let e = &self.e;
            self.now += 10;
            let up = self.holds.tap_was_off([self.now; 2], |k| {
                let (vk, scan, ext) = engine_key(k);
                e.key_on_client(vk, scan, ext) == Some(true)
            });
            let_go(up, &mut self.e, &mut self.let_by, &mut self.out);
        }

        /// The run loop goes round, `later` than the last event.
        fn hears(&mut self, ups: &Ups, later: u64) {
            let up = self.holds.up_unseen([self.now + later; 2], ups);
            let_go(up, &mut self.e, &mut self.let_by, &mut self.out);
        }

        fn sees(&mut self, seen: Seen) {
            if self.holds.in_doubt(seen.of.is_none()) {
                let up = self.holds.gone(&seen);
                let_go(up, &mut self.e, &mut self.let_by, &mut self.out);
            }
        }

        /// An event of `input`, with `flags`; `repeats`: of a key held.
        fn event(&mut self, input: Input, down: bool, repeats: bool, flags: u64) {
            self.now += 1;
            self.sees(Seen {
                of: Some((input, down && !repeats)),
                drag: None,
                from: 0,
                at: self.now,
                flags,
            });
            self.holds.goes(input, down, 0, self.now);
            match input {
                Input::Button(n) => {
                    let b = button_of(n).unwrap();
                    let swallow = self.e.on_button(b, down, &mut self.out);
                    self.let_by.swallows(n, down, swallow);
                }
                Input::Key(k) => {
                    press(&mut self.e, k, down, &mut self.out);
                }
            }
        }

        fn goes(&mut self, input: Input, down: bool) {
            self.event(input, down, false, 0);
        }

        /// The buttons (as codes from 1000 on) and keys sent since the last
        /// call.
        fn sent(&mut self) -> Vec<(u32, bool)> {
            let sent = self.out.drain(..).filter_map(|o| match o {
                Out::Send(Msg::Button { button, down }) => Some((1000 + u32::from(button), down)),
                Out::Send(Msg::Key { code, down }) => Some((code, down)),
                _ => None,
            });
            sent.collect()
        }
    }

    const LEFT_ONE: Input = Input::Button(0);
    const RIGHT_ONE: Input = Input::Button(1);
    const SENT_LEFT: u32 = 1000 + BUTTON_LEFT as u32;
    const SENT_RIGHT: u32 = 1000 + BUTTON_RIGHT as u32;
    const KEY_A: Input = Input::Key(0x00);
    const KEY_S: Input = Input::Key(0x01);
    const SHIFT: Input = Input::Key(0x38);
    const SHIFT_DOWN: u64 = FLAG_SHIFT | FLAG_LEFT_SHIFT;

    #[test]
    fn a_button_up_while_the_tap_was_off_reaches_the_client_with_the_next_move() {
        let mut t = Tap::new(entered());
        t.goes(LEFT_ONE, true);
        assert_eq!(t.sent(), [(SENT_LEFT, true)]);
        // No event is asked while the tap is on.
        assert!(!t.holds.in_doubt(true) && !t.holds.in_doubt(false));
        t.off();
        assert_eq!(t.sent(), []);
        t.sees(moved(None));
        assert_eq!(t.sent(), [(SENT_LEFT, false)]);
        assert!(!t.holds.in_doubt(true) && !t.holds.in_doubt(false));
        // The next click is one of its own.
        t.goes(LEFT_ONE, true);
        t.goes(LEFT_ONE, false);
        assert_eq!(t.sent(), [(SENT_LEFT, true), (SENT_LEFT, false)]);
        // One that comes before a move told: the first has to end.
        t.goes(LEFT_ONE, true);
        t.off();
        t.goes(LEFT_ONE, true);
        t.goes(LEFT_ONE, false);
        let twice = [(SENT_LEFT, true), (SENT_LEFT, false)].repeat(2);
        assert_eq!(t.sent(), twice);
    }

    #[test]
    fn a_button_up_while_the_tap_was_off_reaches_the_client_without_a_move() {
        let mut t = Tap::new(entered());
        let mut ups = Ups::default();
        t.goes(LEFT_ONE, true);
        t.goes(SHIFT, true);
        t.goes(RIGHT_ONE, true);
        t.sent();
        let down = t.now;
        ups.add(LEFT_ONE, 0, down + 1);
        t.hears(&ups, Holds::LATE_ONES);
        assert_eq!(t.sent(), [], "the tap is on, and has it to come");
        t.off();
        t.hears(&ups, Holds::LATE_ONES / 2);
        assert_eq!(t.sent(), [], "the tap may have been too late for it");
        t.hears(&ups, Holds::LATE_ONES);
        assert_eq!(t.sent(), [(SENT_LEFT, false)]);
        // Heard of only after the tap was on again.
        ups.add(SHIFT, 0, down + 2);
        t.hears(&ups, Holds::LATE_ONES);
        assert_eq!(t.sent(), [(42, false)]);
        // This one goes up with the tap on: it comes there too.
        ups.add(RIGHT_ONE, 0, t.now + 1);
        t.hears(&ups, Holds::LATE_ONES);
        assert_eq!(t.sent(), []);
        t.goes(RIGHT_ONE, false);
        t.hears(&ups, Holds::LATE_ONES);
        assert_eq!(t.sent(), [(SENT_RIGHT, false)]);
    }

    #[test]
    fn a_move_of_before_the_tap_was_on_again_does_not_tell_what_is_held() {
        let mut t = Tap::new(entered());
        t.goes(SHIFT, true);
        t.goes(LEFT_ONE, true);
        t.sent();
        let late = Seen {
            at: t.now + 1,
            flags: SHIFT_DOWN,
            ..moved(Some(0))
        };
        // Both go up after that move, which the tap was too late for.
        t.off();
        t.sees(late);
        assert_eq!(t.sent(), []);
        assert!(t.holds.in_doubt(true));
        t.sees(moved(None));
        assert_eq!(t.sent(), [(SENT_LEFT, false), (42, false)]);
        assert!(!t.holds.in_doubt(true) && !t.holds.in_doubt(false));
    }

    #[test]
    fn a_button_up_of_before_or_of_another_source_leaves_the_button_held() {
        let mut t = Tap::new(entered());
        let mut ups = Ups::default();
        t.goes(LEFT_ONE, true);
        t.goes(LEFT_ONE, false);
        ups.add(LEFT_ONE, 0, t.now);
        t.goes(LEFT_ONE, true);
        t.sent();
        ups.add(LEFT_ONE, 77, t.now + 1);
        t.off();
        t.hears(&ups, Holds::LATE_ONES);
        assert_eq!(t.sent(), []);
        t.sees(moved(Some(0)));
        t.goes(LEFT_ONE, false);
        assert_eq!(t.sent(), [(SENT_LEFT, false)]);
        for from in 0..200 {
            ups.add(LEFT_ONE, from, 1);
        }
        assert_eq!(ups.0.len(), Ups::MOST);
    }

    #[test]
    fn a_button_still_held_once_the_tap_is_on_again_goes_up_once() {
        let mut t = Tap::new(entered());
        t.goes(LEFT_ONE, true);
        t.off();
        t.sees(moved(Some(0)));
        assert!(!t.holds.in_doubt(true) && !t.holds.in_doubt(false));
        assert_eq!(t.sent(), [(SENT_LEFT, true)]);
        t.goes(LEFT_ONE, false);
        t.sees(moved(None));
        assert_eq!(t.sent(), [(SENT_LEFT, false)]);
    }

    #[test]
    fn a_button_the_move_does_not_name_counts_as_held() {
        let mut t = Tap::new(entered());
        t.goes(LEFT_ONE, true);
        t.goes(RIGHT_ONE, true);
        t.sent();
        // The right one went up; the move names the left one alone.
        t.off();
        t.sees(moved(Some(0)));
        assert_eq!(t.sent(), []);
        // Asked once, and again when the left one is up.
        assert!(!t.holds.in_doubt(true));
        t.goes(LEFT_ONE, false);
        assert!(t.holds.in_doubt(true));
        t.sees(moved(None));
        assert_eq!(t.sent(), [(SENT_LEFT, false), (SENT_RIGHT, false)]);
        // The left one went up: the move names the right one.
        t.goes(LEFT_ONE, true);
        t.goes(RIGHT_ONE, true);
        t.sent();
        t.off();
        t.sees(moved(Some(1)));
        assert_eq!(t.sent(), [(SENT_LEFT, false)]);
        assert!(!t.holds.in_doubt(false));
    }

    #[test]
    fn keys_held_on_the_client_go_up_when_the_tap_was_off_and_repeat_down_again() {
        let mut t = Tap::new(entered());
        t.goes(SHIFT, true);
        t.event(KEY_S, true, false, SHIFT_DOWN);
        t.event(KEY_A, true, false, SHIFT_DOWN);
        t.event(KEY_A, true, true, SHIFT_DOWN);
        assert_eq!(t.sent(), [(42, true), (31, true), (30, true), (30, true)]);
        t.off();
        assert_eq!(t.sent(), [(30, false), (31, false)]);
        // Still held, the last one repeats. The flags tell of the modifier.
        t.event(KEY_A, true, true, SHIFT_DOWN);
        t.event(KEY_A, false, false, SHIFT_DOWN);
        assert_eq!(t.sent(), [(30, true), (30, false)]);
        assert!(!t.holds.in_doubt(false));
        t.off();
        t.sees(moved(None));
        assert_eq!(t.sent(), [(42, false)]);
        // It went up and down again meanwhile.
        t.goes(SHIFT, true);
        t.off();
        t.event(SHIFT, true, false, SHIFT_DOWN);
        t.goes(SHIFT, false);
        assert_eq!(t.sent(), [(42, true), (42, false)].repeat(2));
        // Its release the tap was too late for is handled first, and is the
        // only one.
        t.event(KEY_S, true, false, 0);
        t.event(KEY_S, false, false, 0);
        t.off();
        assert_eq!(t.sent(), [(31, true), (31, false)]);
    }

    #[test]
    fn keys_the_server_has_go_up_as_it_says() {
        let mut h = Holds::default();
        for k in [SHIFT, KEY_A, KEY_S] {
            h.goes(k, true, 0, 1);
        }
        assert_eq!(h.tap_was_off([9; 2], |k| k == 0x01), [KEY_S]);
        let held = Seen {
            flags: SHIFT_DOWN,
            ..moved(None)
        };
        assert_eq!(h.gone(&held), []);
        assert_eq!(h.tap_was_off([9; 2], |k| k == 0x00), [KEY_A]);
        assert_eq!(h.gone(&moved(None)), [SHIFT]);
    }

    #[test]
    fn an_event_tells_only_of_what_its_own_source_holds() {
        let mut h = Holds::default();
        h.goes(Input::Button(2), true, 0, 1);
        h.goes(Input::Button(3), true, 0, 1);
        h.goes(RIGHT_ONE, true, 77, 1);
        h.tap_was_off([9; 2], |_| false);
        assert_eq!(h.gone(&moved(Some(3))), []);
        h.goes(Input::Button(3), false, 0, 2);
        assert_eq!(h.gone(&moved(None)), [Input::Button(2)]);
        let posted = Seen {
            from: 77,
            ..moved(None)
        };
        assert_eq!(h.gone(&posted), [RIGHT_ONE]);
    }

    /// A move Floe puts in during a drag is one with no button, held or not.
    #[test]
    fn a_move_a_program_puts_in_during_a_drag_leaves_the_button_held() {
        let mut t = Tap::new(entered());
        t.goes(LEFT_ONE, true);
        t.off();
        t.sees(Seen {
            from: 77,
            ..moved(None)
        });
        assert_eq!(t.sent(), [(SENT_LEFT, true)]);
        // The next move of the mouse is still asked.
        assert!(t.holds.in_doubt(true));
        t.sees(moved(Some(0)));
        assert_eq!(t.sent(), []);
        t.goes(LEFT_ONE, false);
        assert_eq!(t.sent(), [(SENT_LEFT, false)]);
    }

    #[test]
    fn a_button_up_on_the_server_while_the_tap_was_off_lets_the_cursor_over() {
        let mut t = Tap::new((single(engine::RIGHT, engine::CLIENT), Vec::new()));
        t.goes(LEFT_ONE, true);
        t.off();
        t.sees(moved(Some(0)));
        assert!(!t.e.on_local_move(&hit(1919, 540), &mut t.out), "held");
        t.off();
        t.sees(moved(None));
        assert!(t.e.on_local_move(&hit(1919, 540), &mut t.out));
    }

    #[test]
    fn a_carried_drag_drops_with_the_move_that_tells_of_its_button_up() {
        let d = drag_state(true);
        let e = single(engine::RIGHT, engine::CLIENT).with_drag(d.clone());
        let mut t = Tap::new((e, Vec::new()));
        t.goes(LEFT_ONE, true);
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(t.e.on_local_move(&hit(1919, 540), &mut t.out));
        assert_eq!(t.sent(), [(SENT_LEFT, true)]);
        t.off();
        t.sees(moved(Some(0)));
        assert_eq!((t.sent(), t.e.drag_buttons()), (vec![], 1 << BUTTON_LEFT));
        t.off();
        t.sees(moved(None));
        assert_eq!(t.sent(), [(SENT_LEFT, false)]);
        assert_eq!(t.e.drag_buttons(), 0);
    }

    #[test]
    fn the_tap_does_not_wait_for_the_cursor() {
        let (go, wait) = channel::<()>();
        let done = Arc::new(Mutex::new(Vec::new()));
        let put = done.clone();
        let aside = Aside::new(
            "aside-test",
            move |job: u32| {
                let _ = wait.recv();
                put.lock().unwrap().push(job);
            },
            || [1000, 1000],
        )
        .unwrap();
        assert!(!aside.busy() && aside.late(500).is_none());
        // The window server does not answer: neither job is done.
        aside.give(1, Put::Held);
        assert!(aside.busy() && aside.late(500).is_none());
        aside.give(2, Put::Back((1919, 300)));
        aside.give(3, Put::Not);
        assert_eq!(aside.late(500), Some((1919, 300)));
        assert_eq!(aside.late(2000), Some((1919, 300)));
        // A click waits for the cursor, but not without end.
        let from = Instant::now();
        aside.wait_back(Duration::from_millis(30));
        assert!(from.elapsed() >= Duration::from_millis(30));
        assert_eq!(aside.late(500), Some((1919, 300)));
        assert!(done.lock().unwrap().is_empty());
        go.send(()).unwrap();
        go.send(()).unwrap();
        // It is back, whatever comes after that.
        aside.wait_back(Duration::from_secs(20));
        assert_eq!(*done.lock().unwrap(), [1, 2]);
        assert!(aside.busy());
        // What was made before that comes late, what was made since does not.
        assert_eq!(aside.late(999), Some((1919, 300)));
        assert_eq!((aside.late(1000), aside.late(1001)), (None, None));
        go.send(()).unwrap();
        // On its way back and taken again: the later one counts.
        aside.give(4, Put::Back((0, 0)));
        aside.give(5, Put::Held);
        assert!(aside.late(500).is_none() && aside.busy());
        go.send(()).unwrap();
        go.send(()).unwrap();
        aside.finish();
        assert_eq!(*done.lock().unwrap(), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn an_event_is_older_by_the_clock_it_is_on() {
        // An hour up; a tick is 125/3 ns.
        let ns = 3_600_000_000_000;
        let ticks = ns / 125 * 3;
        let then = [ns, ticks];
        assert!(made_before(ns - 1_000_000, then) && !made_before(ns + 1_000_000, then));
        assert!(made_before(ticks - 24_000, then) && !made_before(ticks + 24_000, then));
        assert!(!made_before(ns, then) && !made_before(ticks, then));
        // No time at all.
        assert!(!made_before(0, then));
    }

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
