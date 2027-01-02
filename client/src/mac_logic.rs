//! The parts of the macOS injector that need no macOS calls, so their tests
//! run on every platform: modifier flags, Control and Command swapped,
//! mouse buttons, double clicks, wheel lines and the Korean keys.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use proto::WHEEL_DELTA;

use crate::inject::{BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, Op};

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
                && Self::near(p, at));
        self.count = if again { self.count + 1 } else { 1 };
        self.last = Some((button, at, now));
        self.count
    }

    /// The click count of the release of `button` at `at` that follows a
    /// press. Let go of elsewhere it was a drag, and the next press is no
    /// second click.
    pub fn release(&mut self, button: u32, at: (f64, f64)) -> i64 {
        if matches!(self.last, Some((b, p, _)) if b == button && !Self::near(p, at)) {
            self.last = None;
        }
        self.count.max(1)
    }

    fn near(a: (f64, f64), b: (f64, f64)) -> bool {
        (a.0 - b.0).abs() <= MULTI_CLICK_DISTANCE && (a.1 - b.1).abs() <= MULTI_CLICK_DISTANCE
    }
}

/// Whether the cursor stayed where it was since the button held was pressed.
#[derive(Debug, Default)]
pub struct Still(bool);

impl Still {
    /// A button went down, with others held before it or not.
    pub fn press(&mut self, others: bool) {
        if !others {
            self.0 = true;
        }
    }

    pub fn moved(&mut self) {
        self.0 = false;
    }

    /// True when a button-up needs a move with the button held before it, in
    /// the same place: the drop of files `carrying` that did not move yet.
    pub fn needs_move(&mut self, carrying: bool) -> bool {
        carrying && std::mem::take(&mut self.0)
    }
}

/// The button-up of files dragged here, while it waits for the drag to see
/// where the mouse is, and what came after it, to go in behind it. The moves
/// too: macOS drops the files where the cursor is by the time it looks.
#[derive(Debug, Default)]
pub struct Dropping {
    /// The button-up first.
    ops: Vec<Op>,
    /// That one is in, and the rest waits for the files to be where they go.
    up_in: bool,
    /// Counts the drops: one that was ended is no longer waited for.
    n: u64,
}

impl Dropping {
    /// `up` waits from now on, as the drop returned.
    pub fn begin(&mut self, up: Op) -> u64 {
        (self.ops, self.up_in) = (vec![up], false);
        self.n += 1;
        self.n
    }

    /// The button-up of drop `n`, to go in now, when it still waits.
    pub fn up(&mut self, n: u64) -> Option<Op> {
        let up = (self.ops.first().copied()).filter(|_| self.n == n && !self.up_in)?;
        self.up_in = true;
        Some(up)
    }

    /// The wait of drop `n` is over: what is to go in behind its button-up.
    pub fn landed(&mut self, n: u64) -> Vec<Op> {
        if self.n == n { self.end() } else { Vec::new() }
    }

    /// `op` comes next: handed back when it goes in at once. So does a key
    /// while nothing but moves waits, for an Escape to end the drag.
    pub fn next(&mut self, op: Op) -> Option<Op> {
        let moves = |op: &Op| matches!(op, Op::MoveTo { .. });
        let Some((_, after)) = self.ops.split_first_mut() else {
            return Some(op);
        };
        if matches!(op, Op::Key { .. }) && after.iter().all(moves) {
            return Some(op);
        }
        match after.last_mut() {
            Some(last) if moves(last) && moves(&op) => *last = op,
            _ => self.ops.push(op),
        }
        None
    }

    /// The wait is over: the button-up, unless it is in, and all that is to go
    /// in behind it, in order.
    pub fn end(&mut self) -> Vec<Op> {
        let mut ops = std::mem::take(&mut self.ops);
        if std::mem::take(&mut self.up_in) {
            ops.remove(0);
        }
        ops
    }
}

/// Whether the window server took the moves posted so far.
///
/// Posting returns at once, and the window server puts the cursor there
/// later: usually in 0.2 ms, but at times a busy Mac took 10 to 250 ms for
/// each event, for a second. The moves posted meanwhile waited in its queue
/// and the cursor went through all of those old places, up to 1.2 s late. So
/// no more are read until it took those posted: the ones that come by then
/// go in together.
///
/// It counts the events of each type it took, right after it moved the
/// cursor, also while a program holds the cursor or puts it elsewhere. Where
/// the cursor is tells nothing: it is said to be at a move's place before
/// the move is taken, and goes back when another program takes that one out.
///
/// Such a move is never counted, nor are those of a session that is not on
/// the screen, or late. Which it is shows only later, so after a wait for
/// nothing the next moves go in and are waited for as well, but for a
/// shorter time ([`Landing::patience`]). Posted without a wait, they made
/// a queue the cursor stood still behind for a second more when the first
/// were late only. When none is taken for [`LATE_MOST`] such waits,
/// nothing is awaited for a while, and for longer each time it comes again.
///
/// What took the moves out may be gone long before that is over. From then
/// on the window server takes them all, and on a busy Mac those posted
/// without a wait make a queue, 0.3 s of moves and more. The count, read for
/// each move anyway, tells: it stays where it is while they are taken out.
/// Once it rises after that, the queue is let run out, and all is as before.
/// How many are in the queue is not known: some were taken out, and the
/// window server may take none for 0.3 s first.
///
/// Where only some are taken out, the count rises all the time as well, but
/// falls ever further behind what was posted. When it does not, all may be
/// taken since before that could be told, and the next moves are waited for
/// on trial: with the first that is not taken it is as it was before, and
/// the next trial comes later ([`Behind`]).
#[derive(Debug, Default)]
pub struct Landing {
    /// The type of the moves posted last, and its count once all are taken.
    awaited: Option<(u32, u32)>,
    /// Nothing is awaited until then. `None` once all were taken.
    off_until: Option<Instant>,
    /// How long that was the last time.
    off: Duration,
    /// How often all were taken since.
    fine: u32,
    /// What the waits for nothing add up to since all were taken.
    late: u32,
    /// The moves posted last, to see whether they are taken again.
    run: Run,
    /// The queue is run out: the wait is for the count to stay where it is.
    draining: bool,
    /// So many times the queue may be run out once more.
    drains: u32,
    /// Whether all are taken out in this time without waiting.
    out: Out,
    /// Whether some are, or none any more.
    behind: Behind,
    /// Moves are waited for on trial.
    trial: Option<Trial>,
}

/// A trial in a time without waiting.
#[derive(Debug)]
struct Trial {
    /// The end of that time.
    until: Instant,
    /// So many more waits all moves must be taken in.
    left: u32,
}

/// The moves posted in a time without waiting while the count stayed where
/// it is.
#[derive(Debug, Default)]
struct Out {
    posted: u32,
    time: Active,
    /// They were enough: all are taken out.
    all: bool,
}

impl Out {
    fn look(&mut self, now: Instant) {
        self.time.look(now);
        self.all |= self.posted >= RUN && self.time.sum >= OUT_WAIT;
    }
}

/// How far the count is behind the moves posted in a time without waiting:
/// by those taken out and those in the queue. The least of that in each
/// [`BEHIND_LOOK`] goes on growing only where some are taken out.
#[derive(Debug, Default)]
struct Behind {
    /// The moves without a button, and those with one.
    types: [OfType; 2],
    /// The least since the last look, and the least before that.
    least: Option<i32>,
    before: Option<i32>,
    posted: u32,
    time: Active,
    /// How long from one look to the next, once a trial failed.
    every: Duration,
    /// It did not grow.
    kept_up: bool,
}

#[derive(Debug, Default, Clone, Copy)]
struct OfType {
    ty: u32,
    /// The count before the first one.
    from: u32,
    posted: u32,
    /// How far the count was behind when the last one was posted.
    behind: i32,
}

impl Behind {
    fn posting(&mut self, ty: u32, count: u32) {
        let Some(t) = self.types.iter_mut().find(|t| t.ty == ty || t.ty == 0) else {
            // Yet another button.
            *self = Self::after(self.every);
            return;
        };
        if t.ty == 0 {
            (t.ty, t.from) = (ty, count);
        }
        t.behind = t.posted.wrapping_sub(count.wrapping_sub(t.from)) as i32;
        t.posted += 1;
        self.posted += 1;
        let behind = self.types.iter().map(|t| t.behind).sum();
        self.least = Some(self.least.map_or(behind, |l| l.min(behind)));
    }

    fn look(&mut self, now: Instant) {
        self.time.look(now);
        if self.time.sum < self.every.max(BEHIND_LOOK) || self.posted < RUN {
            return;
        }
        let least = self.least.take();
        self.kept_up = least
            .zip(self.before)
            .is_some_and(|(least, before)| least - before <= (self.posted / RUN) as i32);
        self.before = least;
        self.posted = 0;
        self.time.sum = Duration::ZERO;
    }

    fn after(every: Duration) -> Self {
        Self {
            every,
            ..Self::default()
        }
    }
}

/// How long moves were posted, pauses of the mouse left out.
#[derive(Debug, Default)]
struct Active {
    sum: Duration,
    looked: Option<Instant>,
}

impl Active {
    fn look(&mut self, now: Instant) {
        if let Some(was) = self.looked.replace(now) {
            self.sum += now.saturating_duration_since(was).min(LOOK_MOST);
        }
    }
}

/// Up to [`RUN`] moves of one type.
#[derive(Debug, Default)]
struct Run {
    ty: u32,
    /// The count before the first of them.
    from: u32,
    posted: u32,
}

impl Run {
    /// One more is about to be posted. Returns how far the count rose since
    /// the first of them.
    fn posting(&mut self, ty: u32, count: u32) -> u32 {
        if self.ty != ty || self.posted == RUN {
            (self.ty, self.from, self.posted) = (ty, count, 0);
        }
        self.posted += 1;
        count.wrapping_sub(self.from)
    }
}

/// How long the moves are waited for: longer than the 250 ms one event was
/// seen to take on a busy Mac.
const LAND_WAIT: Duration = Duration::from_millis(300);
/// How long after a wait for nothing.
const LATE_WAIT: Duration = Duration::from_millis(100);
/// What the waits for nothing add up to until nothing is awaited: 5 without
/// any event taken, or 20 where some were.
const LATE_MOST: u32 = 20;
const LATE_NONE: u32 = 4;
const LATE_SOME: u32 = 1;

/// How long nothing is awaited after moves were not taken: at first, and at
/// most.
const OFF_FIRST: Duration = Duration::from_secs(1);
const OFF_MOST: Duration = Duration::from_secs(600);
/// So many times all were taken in a row: what was in the way is gone.
const FINE: u32 = 200;

/// Moves are taken again when the count rises by so much, in a run of so
/// many. The few of another program that come behind what takes the moves
/// out are no sign.
const RUN_TAKEN: u32 = 8;
const RUN: u32 = 64;
/// How long the count stays where it is once the queue ran out, and how
/// often it is run out: a busy Mac may take none for longer than that and go
/// on then.
const DRAIN_WAIT: Duration = Duration::from_millis(50);
const DRAINS: u32 = 5;
/// All are taken out when the count stays where it is for so long while
/// moves are posted.
const OUT_WAIT: Duration = Duration::from_millis(250);
/// How long moves are posted from one look at how far the count is behind to
/// the next, at first and at most.
const BEHIND_LOOK: Duration = Duration::from_millis(500);
const BEHIND_MOST: Duration = Duration::from_secs(16);
/// A trial is over when all were taken in so many waits.
const TRIAL_WAITS: u32 = 100;
/// More than there are in a queue.
const DRAIN_ALL: u32 = 1 << 24;
/// The queue is run out for so long at most: the count goes on rising while
/// another mouse moves.
const DRAIN_MOST: Duration = Duration::from_secs(1);

impl Landing {
    /// A move of type `ty` is about to be posted, with `count` taken. True
    /// when that ends a time without waiting.
    pub fn posting(&mut self, ty: u32, count: u32) -> bool {
        let behind = match self.awaited {
            // More than awaited when another mouse moves too.
            Some((t, all)) if t == ty && rises_to(count, all) => all,
            _ => count,
        };
        self.awaited = Some((ty, behind.wrapping_add(1)));
        let off = self.off_until.is_some();
        if self.draining || !off && self.drains == 0 {
            return false;
        }
        let rose = self.run.posting(ty, count);
        if off {
            let again = rose >= RUN_TAKEN;
            self.behind.posting(ty, count);
            if !(again && self.out.all || self.behind.kept_up) {
                self.out.posted += 1;
                if again {
                    self.out = Out::default();
                    self.run = Run::default();
                }
                return false;
            }
            let until = self.off_until.take();
            if !(again && self.out.all) {
                self.trial = until.map(|until| Trial {
                    until,
                    left: TRIAL_WAITS,
                });
            }
            self.drains = DRAINS;
        } else if rose < self.run.posted + RUN_TAKEN {
            if self.run.posted == RUN {
                // No more than were posted since: the queue is gone.
                self.drains = 0;
            }
            return false;
        }
        self.drains -= 1;
        self.draining = true;
        self.awaited = Some((ty, count.wrapping_add(DRAIN_ALL)));
        off
    }

    /// The type and the count to wait for at `now`; `None` when there is
    /// nothing to wait for.
    pub fn awaited(&mut self, now: Instant) -> Option<(u32, u32)> {
        if let Some(until) = self.off_until {
            if now < until {
                self.awaited = None;
            }
            if self.out.posted > 0 {
                self.out.look(now);
            }
            if self.behind.posted > 0 {
                self.behind.look(now);
            }
        }
        self.awaited
    }

    /// All were taken.
    pub fn landed(&mut self) {
        self.fine = self.fine.saturating_add(1);
        self.late = 0;
        self.off_until = None;
        self.draining = false;
        if let Some(trial) = &mut self.trial {
            trial.left -= 1;
            if trial.left == 0 {
                self.trial = None;
                self.behind = Behind::default();
            }
        }
    }

    /// How long the count may stay where it is before the wait ends.
    pub fn patience(&self) -> Duration {
        match self.late {
            _ if self.draining => DRAIN_WAIT,
            0 if self.trial.is_none() => LAND_WAIT,
            _ => LATE_WAIT,
        }
    }

    /// How long the wait may take although the count rises.
    pub fn most(&self) -> Duration {
        if self.draining {
            DRAIN_MOST
        } else {
            Duration::MAX
        }
    }

    /// The wait took that long: the queue is not run out again.
    pub fn over(&mut self) {
        self.awaited = None;
        self.draining = false;
        self.drains = 0;
    }

    /// The count did not rise for as long as it is waited for, but had
    /// before in the same wait when `rose`. Returns how long nothing is
    /// awaited now; `None` when the next moves are waited for as well.
    pub fn lost(&mut self, now: Instant, rose: bool) -> Option<Duration> {
        if std::mem::take(&mut self.draining) {
            self.awaited = None;
            self.run = Run::default();
            return None;
        }
        if let Some(trial) = self.trial.take() {
            self.behind.every = (self.behind.every * 2).clamp(2 * BEHIND_LOOK, BEHIND_MOST);
            if now < trial.until {
                self.start_off(trial.until);
                return Some(trial.until - now);
            }
        }
        self.late += if rose { LATE_SOME } else { LATE_NONE };
        if self.late < LATE_MOST {
            return None;
        }
        self.off = if self.off.is_zero() || self.fine >= FINE {
            OFF_FIRST
        } else {
            (self.off * 4).min(OFF_MOST)
        };
        self.start_off(now + self.off);
        Some(self.off)
    }

    /// Nothing is awaited from now `until` then.
    fn start_off(&mut self, until: Instant) {
        self.off_until = Some(until);
        self.awaited = None;
        self.late = 0;
        self.fine = 0;
        self.drains = 0;
        self.out = Out::default();
        self.run = Run::default();
        self.behind = Behind::after(self.behind.every);
    }
}

/// A wait for the count to rise to `all`.
#[derive(Debug)]
pub struct LandWait {
    all: u32,
    was: u32,
    /// How long the count stayed at `was`.
    quiet: Duration,
    patience: Duration,
    /// What is left of the longest the wait may take.
    left: Duration,
    /// Whether it rose at all.
    pub rose: bool,
}

/// What one look adds to the time the count stayed where it is, at most. A
/// process that was stopped, or got no processor, finds the clock far on:
/// the window server may have had no chance either.
const LOOK_MOST: Duration = Duration::from_millis(20);

/// What a look at the count shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Landed,
    Wait,
    Lost,
    /// It took as long as it may.
    Over,
}

impl LandWait {
    pub fn new(all: u32, count: u32, patience: Duration, most: Duration) -> Self {
        Self {
            all,
            was: count,
            quiet: Duration::ZERO,
            patience,
            left: most,
            rose: false,
        }
    }

    /// The count is `count`, `since` after the last look.
    pub fn look(&mut self, count: u32, since: Duration) -> Look {
        if !rises_to(count, self.all) {
            return Look::Landed;
        }
        self.left = self.left.saturating_sub(since);
        if self.left.is_zero() {
            return Look::Over;
        }
        if count != self.was {
            self.was = count;
            self.quiet = Duration::ZERO;
            self.rose = true;
            return Look::Wait;
        }
        self.quiet += since.min(LOOK_MOST);
        if self.quiet >= self.patience {
            Look::Lost
        } else {
            Look::Wait
        }
    }
}

/// Whether the count `now` has yet to rise to `all`; it wraps around.
pub fn rises_to(now: u32, all: u32) -> bool {
    (all.wrapping_sub(now) as i32) > 0
}

/// Points of a line of scrolling, as CGEventSourceGetPixelsPerLine has it
/// unless it is set.
const POINTS_PER_LINE: i32 = 10;

/// The amounts of a scroll event, axis 1 (positive up) and axis 2 (positive
/// left).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollEvent {
    /// Whole lines (kCGScrollWheelEventDeltaAxis1 and 2), which the event is
    /// made with.
    pub lines: (i32, i32),
    /// Lines with fractions (kCGScrollWheelEventFixedPtDeltaAxis1 and 2) and
    /// points (kCGScrollWheelEventPointDeltaAxis1 and 2), to be set when they
    /// are not what macOS makes of `lines`.
    pub parts: Option<((f64, f64), (i32, i32))>,
}

/// Turns wheel amounts (120 per notch, positive = down / right, as
/// `inject::Op::Scroll` has them) into scroll events, a line for a notch.
/// Part of a notch goes out as the whole points it fills, also in the lines
/// with fractions: AppKit's text views round those to points in each event
/// and drop the rest, so smaller parts would not scroll at all. What is left
/// is kept for the next amount the same way.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WheelLines {
    /// Of a line not sent whole yet, per axis. Its whole points are sent.
    rest: (i32, i32),
}

impl WheelLines {
    /// The event for the amount `(dx, dy)`; none while it fills no point.
    pub fn scroll(&mut self, dx: i32, dy: i32) -> Option<ScrollEvent> {
        const POINT: i32 = WHEEL_DELTA / POINTS_PER_LINE;
        // Lines and points.
        let axis = |rest: &mut i32, d: i32| {
            if rest.signum() == -d.signum() {
                *rest = 0;
            }
            if d % WHEEL_DELTA == 0 {
                let n = d / WHEEL_DELTA;
                return (n, n.saturating_mul(POINTS_PER_LINE));
            }
            let sum = rest.saturating_add(d);
            let points = sum / POINT - *rest / POINT;
            *rest = sum % WHEEL_DELTA;
            (sum / WHEEL_DELTA, points)
        };
        let v = axis(&mut self.rest.0, dy.saturating_neg());
        let h = axis(&mut self.rest.1, dx.saturating_neg());
        if v.1 == 0 && h.1 == 0 {
            return None;
        }
        let plain = |(lines, points): (i32, i32)| points == lines.saturating_mul(POINTS_PER_LINE);
        let fixed = |points: i32| f64::from(points) / f64::from(POINTS_PER_LINE);
        Some(ScrollEvent {
            lines: (v.0, h.0),
            parts: (!plain(v) || !plain(h)).then_some(((fixed(v.1), fixed(h.1)), (v.1, h.1))),
        })
    }
}

/// The Korean keys of a PC keyboard, as evdev KEY_HANGEUL and KEY_HANJA.
/// macOS takes neither from a posted key: its Korean input method switches
/// with the input menu, Control-Space or Caps Lock when set up so, and
/// shows Hanja with Option-Return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KoreanKey {
    HanYeong,
    Hanja,
}

impl KoreanKey {
    pub fn of(code: u32) -> Option<KoreanKey> {
        match code {
            122 => Some(KoreanKey::HanYeong),
            123 => Some(KoreanKey::Hanja),
            _ => None,
        }
    }
}

/// A keyboard input source, as the Korean keys look at it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// kTISPropertyInputSourceID.
    pub id: String,
    /// Its first language is Korean and it is not ASCII capable: it types
    /// Hangul (2-Set Korean, not the U.S. layout).
    pub korean: bool,
}

impl Source {
    pub fn new(id: &str, first_language: Option<&str>, ascii_capable: bool) -> Source {
        Source {
            id: id.to_string(),
            korean: !ascii_capable && first_language == Some("ko"),
        }
    }
}

/// What the Han/Yeong key does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HanYeong {
    /// Select this Korean input source.
    Korean(String),
    /// Select the ASCII capable keyboard layout used last (ABC, U.S.).
    Latin,
    /// No Korean input source is on: post the JIS Kana key, which a Mac
    /// keyboard's LANG1 key also is, for a Japanese input method.
    Kana,
}

/// Remembers the Korean input source left with Han/Yeong, so the next
/// press goes back to it when several are on.
#[derive(Debug, Default)]
pub struct HanYeongToggle {
    last: Option<String>,
}

impl HanYeongToggle {
    pub const fn new() -> HanYeongToggle {
        HanYeongToggle { last: None }
    }

    /// From the current input source and the ones that can be selected.
    pub fn press(&mut self, current: &Source, selectable: &[Source]) -> HanYeong {
        if current.korean {
            self.last = Some(current.id.clone());
            return HanYeong::Latin;
        }
        let mut korean = selectable.iter().filter(|s| s.korean);
        let Some(first) = korean.clone().next() else {
            return HanYeong::Kana;
        };
        let back = self
            .last
            .as_deref()
            .and_then(|l| korean.find(|s| s.id == l));
        HanYeong::Korean(back.unwrap_or(first).id.clone())
    }
}

// macOS virtual key codes posted for the Korean keys.
pub const MAC_KANA: u16 = 0x68;
pub const MAC_EISU: u16 = 0x66;
const MAC_OPTION: u16 = 0x3A;
const MAC_RETURN: u16 = 0x24;

/// The keys posted for Hanja, `(macOS key, down, flags)`: Option-Return,
/// which shows the Hanja of the syllables before the cursor, in a Korean
/// input source; elsewhere the JIS Eisu key, which a Mac keyboard's LANG2
/// key also is.
pub fn hanja_keys(korean: bool) -> &'static [(u16, bool, u64)] {
    const OPTION: u64 = FLAG_OPTION | FLAG_LEFT_OPTION;
    if korean {
        &[
            (MAC_OPTION, true, OPTION),
            (MAC_RETURN, true, OPTION),
            (MAC_RETURN, false, OPTION),
            (MAC_OPTION, false, 0),
        ]
    } else {
        &[(MAC_EISU, true, 0), (MAC_EISU, false, 0)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: &str, lang: &str, ascii: bool) -> Source {
        Source::new(id, Some(lang), ascii)
    }

    #[test]
    fn only_the_korean_keys_are_korean_keys() {
        assert_eq!(KoreanKey::of(122), Some(KoreanKey::HanYeong));
        assert_eq!(KoreanKey::of(123), Some(KoreanKey::Hanja));
        for code in [0, 30, 58, 92, 93, 94, 121, 124] {
            assert_eq!(KoreanKey::of(code), None, "evdev {code}");
        }
    }

    #[test]
    fn a_source_types_hangul_when_korean_and_not_ascii() {
        assert!(source("com.apple.inputmethod.Korean.2SetKorean", "ko", false).korean);
        assert!(!source("com.apple.keylayout.US", "en", true).korean);
        // A Korean method's roman mode is ASCII capable.
        assert!(!source("org.youknowone.inputmethod.Gureum.system", "ko", true).korean);
        assert!(!source("com.apple.inputmethod.Kotoeri.Japanese", "ja", false).korean);
        assert!(!Source::new("x", None, false).korean);
    }

    #[test]
    fn han_yeong_goes_between_korean_and_the_latin_layout() {
        let us = source("com.apple.keylayout.US", "en", true);
        let ko = source("com.apple.inputmethod.Korean.2SetKorean", "ko", false);
        let all = [us.clone(), ko.clone()];
        let mut t = HanYeongToggle::default();
        assert_eq!(t.press(&us, &all), HanYeong::Korean(ko.id.clone()));
        assert_eq!(t.press(&ko, &all), HanYeong::Latin);
        assert_eq!(t.press(&us, &all), HanYeong::Korean(ko.id.clone()));
    }

    #[test]
    fn han_yeong_goes_back_to_the_korean_source_it_left() {
        let abc = source("com.apple.keylayout.ABC", "en", true);
        let two = source("com.apple.inputmethod.Korean.2SetKorean", "ko", false);
        let three = source("com.apple.inputmethod.Korean.3SetKorean", "ko", false);
        let all = [abc.clone(), two.clone(), three.clone()];
        let mut t = HanYeongToggle::default();
        // None left yet: the first one on.
        assert_eq!(t.press(&abc, &all), HanYeong::Korean(two.id.clone()));
        // Left 3-Set (chosen in the menu): back to 3-Set.
        assert_eq!(t.press(&three, &all), HanYeong::Latin);
        assert_eq!(t.press(&abc, &all), HanYeong::Korean(three.id.clone()));
        // 3-Set turned off since: the first one on.
        let fewer = [abc.clone(), two.clone()];
        assert_eq!(t.press(&abc, &fewer), HanYeong::Korean(two.id.clone()));
    }

    #[test]
    fn han_yeong_without_a_korean_source_is_the_kana_key() {
        let us = source("com.apple.keylayout.US", "en", true);
        let ja = source("com.apple.inputmethod.Kotoeri.Japanese", "ja", false);
        let mut t = HanYeongToggle::default();
        assert_eq!(t.press(&us, &[us.clone(), ja.clone()]), HanYeong::Kana);
        assert_eq!(t.press(&ja, &[us.clone(), ja.clone()]), HanYeong::Kana);
    }

    #[test]
    fn hanja_is_option_return_in_korean_and_eisu_elsewhere() {
        let option = FLAG_OPTION | FLAG_LEFT_OPTION;
        assert_eq!(
            hanja_keys(true),
            [
                (0x3A, true, option),
                (0x24, true, option),
                (0x24, false, option),
                (0x3A, false, 0),
            ]
        );
        assert_eq!(
            hanja_keys(false),
            [(MAC_EISU, true, 0), (MAC_EISU, false, 0)]
        );
    }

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
        assert_eq!(c.release(0, (10.0, 10.0)), 1);
        assert_eq!(c.press(0, (10.0, 10.0), t), 1);
        assert_eq!(c.release(0, (12.0, 10.0)), 1);
        assert_eq!(c.press(0, (11.0, 9.0), t + Duration::from_millis(200)), 2);
        assert_eq!(c.release(0, (11.0, 9.0)), 2);
        assert_eq!(c.press(0, (11.0, 9.0), t + Duration::from_millis(400)), 3);
        // Too late, too far, or another button: a new click.
        assert_eq!(c.press(0, (11.0, 9.0), t + Duration::from_millis(1000)), 1);
        assert_eq!(c.press(0, (30.0, 9.0), t + Duration::from_millis(1100)), 1);
        assert_eq!(c.press(1, (30.0, 9.0), t + Duration::from_millis(1200)), 1);
    }

    #[test]
    fn a_press_after_a_drag_is_no_second_click() {
        let t = Instant::now();
        let mut c = Clicks::default();
        assert_eq!(c.press(0, (10.0, 10.0), t), 1);
        assert_eq!(c.release(0, (80.0, 10.0)), 1);
        assert_eq!(c.press(0, (10.0, 10.0), t + Duration::from_millis(100)), 1);
        // The release of another button says nothing of this one.
        assert_eq!(c.release(1, (80.0, 10.0)), 1);
        assert_eq!(c.press(0, (10.0, 10.0), t + Duration::from_millis(200)), 2);
    }

    #[test]
    fn only_files_dropped_without_a_move_need_one() {
        let mut s = Still::default();
        assert!(!s.needs_move(true), "nothing pressed");
        s.press(false);
        assert!(!s.needs_move(false), "a plain click");
        assert!(s.needs_move(true));
        assert!(!s.needs_move(true), "it had its move");
        s.press(false);
        s.moved();
        assert!(!s.needs_move(true), "it moved");
        s.press(true);
        assert!(!s.needs_move(true), "it moved before the second button");
    }

    #[test]
    fn what_comes_while_a_drop_waits_goes_in_behind_it() {
        let to = |x| Op::MoveTo { x, y: 0.0 };
        let button = |code, down| Op::Button { code, down };
        let key = |code| Op::Key { code, down: true };
        let wheel = Op::Scroll { dx: 0, dy: 120 };
        let up = button(BTN_LEFT, false);
        let mut b = Dropping::default();
        for op in [to(1.0), up, key(30), wheel] {
            assert_eq!(b.next(op), Some(op), "nothing waits");
        }
        assert_eq!(b.end(), []);

        b.begin(up);
        assert_eq!(b.next(to(1.0)), None);
        assert_eq!(b.next(key(1)), Some(key(1)), "an Escape ends the drag");
        assert_eq!(b.next(to(2.0)), None);
        assert_eq!(b.next(button(BTN_LEFT, true)), None);
        assert_eq!(b.next(to(3.0)), None);
        assert_eq!(b.next(key(30)), None, "typed where the click goes");
        assert_eq!(b.next(wheel), None);
        let all = [up, to(2.0), button(BTN_LEFT, true), to(3.0), key(30), wheel];
        assert_eq!(b.end(), all);
        assert_eq!(b.next(to(4.0)), Some(to(4.0)));

        // In two steps: what comes in between waits on, and the button-up goes
        // in once.
        let n = b.begin(up);
        assert_eq!(b.next(to(1.0)), None);
        assert_eq!(b.up(n), Some(up));
        assert_eq!(b.up(n), None);
        assert_eq!(b.next(button(BTN_LEFT, true)), None);
        assert_eq!(b.landed(n), [to(1.0), button(BTN_LEFT, true)]);
        assert_eq!(b.next(wheel), Some(wheel));
        let n = b.begin(up);
        assert_eq!(b.up(n), Some(up));
        assert_eq!(b.end(), [], "let go of at once: it is in already");
        // One ended otherwise meanwhile is not taken for the next.
        let then = b.begin(up);
        assert_eq!((b.up(n), b.landed(n)), (None, vec![]));
        assert_eq!(b.up(then), Some(up));
    }

    #[test]
    fn the_moves_posted_are_awaited_until_all_are_taken() {
        let (moved, dragged) = (5, 6);
        let now = Instant::now();
        let mut l = Landing::default();
        assert_eq!(l.awaited(now), None, "nothing posted");
        // Around the end of the count.
        let start = u32::MAX - 1;
        for _ in 0..3 {
            l.posting(moved, start);
        }
        assert_eq!(l.awaited(now), Some((moved, 1)));
        assert!(rises_to(start, 1) && rises_to(0, 1) && !rises_to(1, 1));
        // One more behind those still on their way.
        l.posting(moved, 0);
        assert_eq!(l.awaited(now), Some((moved, 2)));
        // Another mouse moved as well: the count is past what was awaited.
        l.posting(moved, 9);
        assert_eq!(l.awaited(now), Some((moved, 10)));
        assert!(!rises_to(12, 10));
        // A button went down: drags are counted on their own.
        l.posting(dragged, 100);
        assert_eq!(l.awaited(now), Some((dragged, 101)));
    }

    /// Loses waits until nothing is awaited; returns how many and for how
    /// long that is.
    fn lose(l: &mut Landing, now: Instant, rose: bool) -> (u32, Duration) {
        for n in 1.. {
            if let Some(off) = l.lost(now, rose) {
                return (n, off);
            }
        }
        unreachable!()
    }

    #[test]
    fn moves_that_are_not_taken_are_awaited_ever_more_seldom() {
        let start = Instant::now();
        let mut now = start;
        let mut l = Landing::default();
        let mut waited = Duration::ZERO;
        // An hour of moves none of which is taken.
        while now < start + Duration::from_secs(3600) {
            l.posting(5, 7);
            if l.awaited(now).is_some() {
                waited += l.patience();
                if let Some(off) = l.lost(now, false) {
                    assert_eq!(l.awaited(now), None);
                    l.posting(5, 7);
                    assert_eq!(l.awaited(now + off / 2), None, "still off");
                    l.posting(5, 7);
                    assert_eq!(l.awaited(now + off), Some((5, 8)), "tried again");
                }
            }
            now += Duration::from_millis(10);
        }
        assert!(
            waited < Duration::from_secs(10),
            "{waited:?} waited for nothing"
        );
    }

    /// Posts up to `n` moves, 1 ms apart; before each, the window server
    /// takes what `takes` makes of the count. Returns how many it took to
    /// have a time without waiting ended.
    fn posts(
        l: &mut Landing,
        (now, count): (&mut Instant, &mut u32),
        n: u32,
        takes: impl Fn(u32) -> u32,
    ) -> Option<u32> {
        (0..n).find(|&i| {
            *now += Duration::from_millis(1);
            *count += takes(i);
            let ended = l.posting(6, *count);
            assert_eq!(l.awaited(*now).is_some(), ended, "{i}");
            ended
        })
    }

    #[test]
    fn moves_taken_again_are_awaited_at_once_when_the_queue_ran_out() {
        let mut now = Instant::now();
        let mut l = Landing::default();
        for _ in 0..4 {
            lose(&mut l, now, false);
        }
        // Taken out, for as long as it goes on.
        let mut count = 100;
        assert_eq!(posts(&mut l, (&mut now, &mut count), 20_000, |_| 0), None);
        // What took them out is gone. The window server takes none for a
        // while, and all then.
        let late = |i| u32::from(i >= 1000);
        let ended = posts(&mut l, (&mut now, &mut count), 2000, late);
        assert!((1007..1007 + RUN).contains(&ended.unwrap()), "{ended:?}");
        let drained = |l: &mut Landing, count: u32| {
            let (_, all) = l.awaited(now).expect("the queue");
            assert_eq!(l.patience(), DRAIN_WAIT);
            assert!(rises_to(count + 100_000, all), "however many it takes");
        };
        drained(&mut l, count);
        // It took none for long, with half of them in the queue still.
        count += 500;
        assert_eq!(l.lost(now, true), None);
        l.posting(6, count);
        assert_eq!(l.awaited(now), Some((6, count + 1)));
        assert_eq!(l.patience(), LAND_WAIT, "not a wait for nothing");
        l.landed();
        // More are taken than were posted since: once more.
        assert!(!l.posting(6, count + 20));
        drained(&mut l, count);
        count += 500;
        assert_eq!(l.lost(now, true), None);
        // No more than those: as ever.
        for _ in 0..10 * RUN {
            l.posting(6, count);
            assert_eq!(l.awaited(now), Some((6, count + 1)));
            count += 1;
            l.landed();
        }
        // Also when another mouse moves later.
        l.posting(6, count + 1000);
        assert_eq!(l.awaited(now), Some((6, count + 1001)));
    }

    #[test]
    fn a_queue_is_not_run_out_without_end_while_another_mouse_moves() {
        let mut now = Instant::now();
        let mut l = Landing::default();
        assert_eq!(l.most(), Duration::MAX);
        lose(&mut l, now, false);
        let mut count = 0;
        assert_eq!(posts(&mut l, (&mut now, &mut count), 400, |_| 0), None);
        assert!(posts(&mut l, (&mut now, &mut count), 100, |_| 1).is_some());
        let (_, all) = l.awaited(now).expect("the queue");
        let mut wait = LandWait::new(all, count, l.patience(), l.most());
        // One more each 8 ms.
        let looks = (1..)
            .find(|_| {
                count += 1;
                wait.look(count, Duration::from_millis(8)) == Look::Over
            })
            .unwrap();
        assert_eq!(looks, 125);
        l.over();
        assert_eq!(l.awaited(now), None);
        // Each move is awaited again, and no more than that.
        for _ in 0..10 * RUN {
            assert!(!l.posting(6, count));
            assert_eq!(l.awaited(now), Some((6, count + 1)));
            assert_eq!(l.most(), Duration::MAX);
            count += 2;
            l.landed();
        }
    }

    /// The time without waiting is 600 s, and what took the moves out is gone
    /// `after` ms of it, with `queue` moves on their way all the time then.
    /// Returns how many ms later the moves are waited for again.
    fn back_after(after: u32, queue: u32) -> Option<u32> {
        let mut now = Instant::now();
        let mut l = Landing::default();
        for _ in 0..8 {
            lose(&mut l, now, false);
        }
        let mut count = 7;
        assert_eq!(posts(&mut l, (&mut now, &mut count), after, |_| 0), None);
        let takes = |i| u32::from(i >= queue);
        let back = posts(&mut l, (&mut now, &mut count), 20_000, takes);
        // All are taken from then on.
        l.lost(now, true);
        for _ in 0..2 * TRIAL_WAITS {
            l.posting(6, count);
            assert_eq!(l.awaited(now), Some((6, count + 1)));
            count += 1;
            l.landed();
        }
        assert!(l.trial.is_none());
        back
    }

    #[test]
    fn moves_taken_again_too_soon_to_tell_are_awaited_within_two_seconds() {
        for after in [0, 1, 50, 100, 200, 240] {
            for queue in [0, 5, 300] {
                let back = back_after(after, queue);
                assert!(
                    back.is_some_and(|ms| ms < 2000),
                    "{after} {queue}: {back:?}"
                );
            }
        }
    }

    #[test]
    fn a_trial_where_some_are_taken_out_ends_with_the_first_and_the_next_comes_later() {
        let mut now = Instant::now();
        let mut l = Landing::default();
        for _ in 0..8 {
            lose(&mut l, now, false);
        }
        let until = l.off_until.unwrap();
        let mut count = 0;
        let mut waits = Vec::new();
        for _ in 0..6 {
            // So few are taken out that it does not show at first.
            let from = now;
            while posts(&mut l, (&mut now, &mut count), 1, |_| 1).is_none() {}
            waits.push((now - from).as_millis());
            l.lost(now, true);
            for _ in 0..TRIAL_WAITS / 2 {
                l.posting(6, count);
                count += 1;
                l.landed();
            }
            // Not five waits, and not one of 300 ms.
            assert_eq!(l.patience(), LATE_WAIT);
            assert_eq!(l.lost(now, false), Some(until - now));
            assert_eq!(l.awaited(now), None);
        }
        assert!(waits[0] < 2000, "{waits:?}");
        assert!(
            waits.windows(2).take(4).all(|w| w[1] >= 2 * w[0] - 10),
            "{waits:?}"
        );
    }

    #[test]
    fn a_time_without_waiting_is_not_ended_early_where_only_some_are_taken_out() {
        for nth in [2, 3, 10, 50] {
            let mut now = Instant::now();
            let mut l = Landing::default();
            let mut count = 0;
            for _ in 0..4 {
                // The few moves between two strokes may all be out.
                let (_, off) = lose(&mut l, now, false);
                l.posting(6, count);
                assert_eq!(l.awaited(now), None);
                now += off / 4;
                let n = off.as_millis() as u32 / 2;
                let some = |i| u32::from(i % nth != 0);
                let ended = posts(&mut l, (&mut now, &mut count), n, some);
                assert_eq!(ended, None, "one of {nth}, {off:?}");
            }
        }
    }

    #[test]
    fn where_all_are_taken_out_again_the_time_without_waiting_ends_early_again() {
        let mut now = Instant::now();
        let mut l = Landing::default();
        let mut count = 0;
        for n in 0..8 {
            lose(&mut l, now, false);
            let mut posts = |ms, takes| posts(&mut l, (&mut now, &mut count), ms, |_| takes);
            // Gone for a moment too soon.
            assert_eq!(posts(240, 0), None, "{n}");
            assert_eq!(posts(100, 1), None, "{n}");
            assert_eq!(posts(300, 0), None, "{n}");
            assert!(posts(100, 1).is_some(), "{n}");
            // The queue ran out, a few are taken, and all are out again.
            l.lost(now, true);
            l.landed();
        }
    }

    #[test]
    fn after_all_are_taken_for_long_the_next_loss_is_a_first_one() {
        let now = Instant::now();
        let mut l = Landing::default();
        assert_eq!(lose(&mut l, now, false), (5, OFF_FIRST));
        assert_eq!(lose(&mut l, now, false), (5, OFF_FIRST * 4));
        for _ in 0..FINE {
            l.landed();
        }
        assert_eq!(lose(&mut l, now, true), (20, OFF_FIRST));
    }

    #[test]
    fn moves_that_are_late_only_go_on_being_awaited() {
        let now = Instant::now();
        let mut l = Landing::default();
        l.posting(6, 10);
        assert_eq!(l.patience(), LAND_WAIT);
        assert_eq!(l.lost(now, false), None);
        // The next one goes in behind it, and both are waited for.
        l.posting(6, 10);
        assert_eq!(l.awaited(now), Some((6, 12)));
        assert_eq!(l.patience(), LATE_WAIT);
        assert_eq!(l.lost(now, true), None);
        assert_eq!(l.awaited(now), Some((6, 12)));
        l.landed();
        assert_eq!(l.patience(), LAND_WAIT);
        assert_eq!(lose(&mut l, now, false).0, 5, "counted anew");
    }

    #[test]
    fn a_wait_ends_when_all_are_taken_or_none_for_long() {
        let ms = Duration::from_millis;
        let mut w = LandWait::new(12, 10, ms(100), Duration::MAX);
        for _ in 0..9 {
            assert_eq!(w.look(10, ms(10)), Look::Wait);
        }
        assert!(!w.rose);
        // One is taken: as long again for the next.
        assert_eq!(w.look(11, ms(10)), Look::Wait);
        assert!(w.rose);
        for _ in 0..9 {
            assert_eq!(w.look(11, ms(10)), Look::Wait);
        }
        assert_eq!(w.look(11, ms(10)), Look::Lost);
        assert_eq!(w.look(12, ms(10)), Look::Landed);
    }

    #[test]
    fn the_time_this_process_was_stopped_is_not_waited() {
        let ms = Duration::from_millis;
        let mut w = LandWait::new(11, 10, ms(300), Duration::MAX);
        assert_eq!(w.look(10, ms(1200)), Look::Wait);
        assert_eq!(w.look(11, ms(1)), Look::Landed);
    }

    #[test]
    fn whole_notches_are_plain_line_events() {
        let mut w = WheelLines::default();
        let plain = |v, h| {
            Some(ScrollEvent {
                lines: (v, h),
                parts: None,
            })
        };
        // One notch down: one line on axis 1, negative (down).
        assert_eq!(w.scroll(0, WHEEL_DELTA), plain(-1, 0));
        // Two notches up, one right.
        assert_eq!(w.scroll(WHEEL_DELTA, -2 * WHEEL_DELTA), plain(2, -1));
        assert_eq!(w.scroll(-WHEEL_DELTA, 0), plain(0, 1));
        // Also between parts of a notch.
        w.scroll(-90, -90);
        assert_eq!(w.scroll(0, -WHEEL_DELTA), plain(1, 0));
        assert_eq!(w.scroll(3 * WHEEL_DELTA, 0), plain(0, -3));
        assert_eq!(w.scroll(0, 0), None);
    }

    /// Scrolls by each amount and sums up the events, per axis: lines and
    /// points. Each event has whole points, the same in both fields.
    fn summed(w: &mut WheelLines, amounts: &[(i32, i32)]) -> ((i32, i32), (i32, i32)) {
        let (mut lines, mut points) = ((0, 0), (0, 0));
        for &(dx, dy) in amounts {
            let Some(e) = w.scroll(dx, dy) else {
                continue;
            };
            let (l, whole) = (e.lines, (e.lines.0 * 10, e.lines.1 * 10));
            let (f, p) = e.parts.unwrap_or(((f64::from(l.0), f64::from(l.1)), whole));
            assert_ne!(p, (0, 0), "{dx} {dy}");
            for (l, f, p) in [(l.0, f.0, p.0), (l.1, f.1, p.1)] {
                assert_eq!(f * 10.0, f64::from(p), "{dx} {dy}");
                assert!(l == 0 || p.signum() == l.signum(), "{dx} {dy}: {e:?}");
            }
            lines = (lines.0 + l.0, lines.1 + l.1);
            points = (points.0 + p.0, points.1 + p.1);
        }
        (lines, points)
    }

    #[test]
    fn parts_of_a_notch_go_out_in_points_and_add_up_to_lines() {
        for (d, n) in [
            (15, 8),
            (5, 24),
            (1, 120),
            (50, 12),
            (20, 6),
            (119, 120),
            (180, 2),
        ] {
            let want = d * n as i32 / WHEEL_DELTA;
            for (sx, sy) in [(0, 1), (0, -1), (1, 0), (-1, 0), (1, -1)] {
                let mut w = WheelLines::default();
                let (lines, points) = summed(&mut w, &vec![(sx * d, sy * d); n]);
                assert_eq!(lines, (-sy * want, -sx * want), "{d} x {n}");
                assert_eq!(points, (lines.0 * 10, lines.1 * 10), "{d} x {n}");
                assert_eq!(w, WheelLines::default());
            }
        }
        // As soon as it fills a point.
        let mut w = WheelLines::default();
        assert_eq!(w.scroll(0, -11), None);
        let e = w.scroll(0, -1).unwrap();
        assert_eq!((e.lines, e.parts), ((0, 0), Some(((0.1, 0.0), (1, 0)))));
    }

    /// No line without points, from anything left before it.
    #[test]
    fn a_line_never_goes_out_without_points() {
        for rest in -119..120 {
            for d in -400..=400 {
                let mut w = WheelLines { rest: (rest, 0) };
                summed(&mut w, &[(0, d)]);
                let mut w = WheelLines { rest: (rest, 0) };
                let left = if rest.signum() == d.signum() { 0 } else { rest };
                if w.scroll(0, d).is_none() {
                    assert_eq!((left - d) / 120, 0, "{rest} {d}");
                }
            }
        }
    }

    #[test]
    fn a_turn_the_other_way_starts_a_line_anew() {
        let mut w = WheelLines::default();
        assert_eq!(summed(&mut w, &[(0, 110)]), ((0, 0), (-9, 0)));
        assert_eq!(summed(&mut w, &[(0, -15); 8]), ((1, 0), (10, 0)));
        assert_eq!(w, WheelLines::default());
        // Also after a whole notch the other way.
        w.scroll(0, 110);
        assert_eq!(summed(&mut w, &[(0, -120)]), ((1, 0), (10, 0)));
        assert_eq!(w, WheelLines::default());
    }

    #[test]
    fn each_axis_scrolls_on_its_own() {
        // One axis whole, the other not: both are set.
        let mut w = WheelLines::default();
        assert_eq!(
            w.scroll(60, -WHEEL_DELTA),
            Some(ScrollEvent {
                lines: (1, 0),
                parts: Some(((1.0, -0.5), (10, -5))),
            })
        );
        let mut w = WheelLines::default();
        let mixed = summed(&mut w, &[(5, -15); 24]);
        assert_eq!(mixed, ((3, -1), (30, -10)));
        assert_eq!(w, WheelLines::default());
    }
}
