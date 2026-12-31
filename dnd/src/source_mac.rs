//! macOS drag source: learns which files a drag in another program carries
//! when it reaches a screen edge that leads to a client.
//!
//! Along each such edge lies a borderless, nearly transparent window one
//! point wide, above the other windows on every Space, whose view is
//! registered for dragged file URLs (`public.file-url`, and the older
//! `NSFilenamesPboardType`). When a drag enters it, the file URLs on the
//! dragging pasteboard are read and reported. The view answers "copy" while
//! the drag is over it, so the drag goes on, and refuses the drop: files let
//! go on the strip stay where they are. The windows lie there always, but let
//! the mouse through to what is below them until it moves with a button down
//! ([`Look`]): a click at the very edge goes there, and files thrown at the
//! edge, there within a tenth of a second, find a strip that is on the screen
//! already. A window put on it only then may take half a second to come up,
//! and is not told of a drag that is at rest by then. With each press they
//! are put where the edges are then: the monitors may have changed.
//!
//! macOS tells no window of a drag in the first half second of it or so, and
//! after that may do so only as the mouse moves: a drag that came to rest on a
//! strip by then can be there unseen. The strips have macOS look again
//! ([`Rest`]) with a move to where the cursor is already.
//!
//! A drag that crossed to a client stays alive here: its button-up went to
//! the client. When it is over there ([`DragSource::end_drag`]) a small
//! window of the same refusing view is put under the local cursor and a
//! button-up is posted onto it: the drag ends on Floe's own window, declined,
//! and falls onto no other window. It is posted where the mouse's own events
//! come in, marked ([`RELEASE_MARK`]) for the capture's event tap to let it
//! by: that swallowed the mouse's button-up, and macOS drops the next press
//! of a button it still has down there.
//!
//! On a client ([`MacDragSource::holding`]) the server puts the button-up in
//! right after the crossing, while the cursor is still on the strip: the
//! strip declines the drop and the drag ends there by itself. Nothing is
//! posted when it is over: a button still held then is the one of a drag the
//! server carries in.
//!
//! AppKit windows live on the main thread, and their drag messages arrive
//! through its event loop: the windows are made there (through the main
//! dispatch queue) and the main thread has to run [`pump_main`] for the drags
//! to be seen.
//!
//! The parts that need no macOS calls are outside `imp`, so their tests run
//! on every platform.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::source::Edge;
use crate::{Rect, Side};

/// How wide the strip along the edge is, in points.
const STRIP: f64 = 1.0;
/// How often the buttons are looked at while a drag may begin or go on; not at
/// all otherwise.
const POLL: Duration = Duration::from_millis(50);
/// The same while a button is down: for the strips to be there before what is
/// dragged is, and to be gone before the click after it.
const POLL_DOWN: Duration = Duration::from_millis(10);
/// How far from where the button went down the cursor has to be for a drag to
/// go on, in points: a hand that clicks stays within.
const MOVED: f64 = 3.0;
/// How long after a press was told of they are looked at: on a client the
/// press may go in a little later.
const STIRRED: Duration = Duration::from_secs(1);
/// How long at most the strips take the mouse after the button-up of a drag
/// that is theirs to decline ([`Watch::declines`]).
const DROP_WAIT: Duration = Duration::from_millis(500);

/// How long a file drag is at rest on a strip that was not told of it before
/// macOS is to look again, how long until it is once more, and how often at
/// most: macOS may take a second from the start of the drag to be ready.
const ASK_EVERY: Duration = Duration::from_millis(100);
const ASKS: u32 = 12;

/// A rectangle in Cocoa screen coordinates: points, origin at the bottom
/// left of the main display, y growing upward.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CocoaRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl CocoaRect {
    /// Whether the point is in it, and not at its border.
    fn holds(&self, (x, y): (f64, f64)) -> bool {
        x > self.x && x < self.x + self.w && y > self.y && y < self.y + self.h
    }

    /// Whether the point is in it or at its border.
    fn touches(&self, (x, y): (f64, f64)) -> bool {
        x >= self.x && x <= self.x + self.w && y >= self.y && y <= self.y + self.h
    }
}

/// The strip `thickness` points wide along the `side` border of `screen`,
/// given in global display coordinates (origin at the top left of the main
/// display, y growing downward), turned into Cocoa coordinates;
/// `main_height` is the height of the main display.
fn strip(side: Side, screen: Rect, main_height: f64, thickness: f64) -> CocoaRect {
    let (left, top) = (f64::from(screen.left), f64::from(screen.top));
    let (w, h) = (f64::from(screen.width()), f64::from(screen.height()));
    // The bottom of the screen in Cocoa coordinates.
    let bottom = main_height - (top + h);
    match side {
        Side::Left => CocoaRect {
            x: left,
            y: bottom,
            w: thickness,
            h,
        },
        Side::Right => CocoaRect {
            x: left + w - thickness,
            y: bottom,
            w: thickness,
            h,
        },
        Side::Top => CocoaRect {
            x: left,
            y: bottom + h - thickness,
            w,
            h: thickness,
        },
        Side::Bottom => CocoaRect {
            x: left,
            y: bottom,
            w,
            h: thickness,
        },
    }
}

/// The square `size` points wide centred on `(x, y)`.
fn around((x, y): (f64, f64), size: f64) -> CocoaRect {
    CocoaRect {
        x: x - size / 2.0,
        y: y - size / 2.0,
        w: size,
        h: size,
    }
}

/// The monitors (from `monitors`, the list the capture uses) whose `side`
/// border is the edge: the one numbered `server_monitor`, or, with none, each
/// monitor that reaches the outer border of the whole desktop on that side.
pub(crate) fn edge_screens(edge: Edge, monitors: &[Rect]) -> Vec<Rect> {
    if let Some(i) = edge.server_monitor {
        return monitors.get(i).copied().into_iter().collect();
    }
    let Some(desk) = desktop(monitors) else {
        return Vec::new();
    };
    monitors
        .iter()
        .copied()
        .filter(|m| match edge.side {
            Side::Left => m.left == desk.left,
            Side::Right => m.right == desk.right,
            Side::Top => m.top == desk.top,
            Side::Bottom => m.bottom == desk.bottom,
        })
        .collect()
}

/// The strips for `edges` on `monitors`: the side, the monitor and where the
/// strip goes. An edge on a monitor that is not there has none.
fn strips_on(edges: &[Edge], monitors: &[Rect], main_height: f64) -> Vec<(Side, Rect, CocoaRect)> {
    edges
        .iter()
        .flat_map(|&edge| {
            edge_screens(edge, monitors)
                .into_iter()
                .map(move |m| (edge.side, m, strip(edge.side, m, main_height, STRIP)))
        })
        .collect()
}

/// What is seen of the mouse in one look at it.
#[derive(Debug, Clone, Copy, Default)]
struct Sight {
    /// A button is down.
    down: bool,
    /// Where the cursor is.
    at: (f64, f64),
    /// On a client: the server holds a button near the border
    /// ([`crate::source::OnFiles::near`]).
    held: bool,
    /// A file drag is a strip's to decline ([`Watch::declines`]).
    drag: bool,
    /// On a client: the cursor is on this screen. No press is told of there.
    here: bool,
}

/// When the strips take the mouse, and whether the mouse is looked at.
#[derive(Debug, Default)]
struct Look {
    /// A look is to come.
    going: bool,
    /// The strips take the mouse.
    taking: bool,
    /// When it was last told that a drag may begin.
    stirred: Option<Instant>,
    /// When a button was last seen down.
    down: Option<Instant>,
    /// Where the cursor was as the button went down, or before.
    from: Option<(f64, f64)>,
    /// [`Sight::held`] of the look before, and whether that or a button down
    /// was seen then.
    held: bool,
    pressed: bool,
}

impl Look {
    /// A drag may begin with the cursor `at`: true when nothing looks yet, and
    /// a look is to come.
    fn stir(&mut self, at: (f64, f64), now: Instant) -> bool {
        self.stirred = Some(now);
        self.from = Some(at);
        !std::mem::replace(&mut self.going, true)
    }

    /// What `sight` at `now` means: whether the strips are to take the mouse.
    /// Another look is to come while `going`.
    fn look(&mut self, sight: Sight, now: Instant) -> bool {
        let within = |t: Option<Instant>, d| t.is_some_and(|t| now.duration_since(t) < d);
        // Held for two looks, so that the press has gone to the window below
        // before a strip is there for it.
        let held = std::mem::replace(&mut self.held, sight.held) && sight.held;
        self.pressed = sight.down || sight.held;
        if sight.down || held {
            self.down = Some(now);
            let from = *self.from.get_or_insert(sight.at);
            let moved = (sight.at.0 - from.0).hypot(sight.at.1 - from.1) >= MOVED;
            self.taking |= held || moved;
        } else {
            self.from = Some(sight.at);
            self.taking &= sight.drag && within(self.down, DROP_WAIT);
        }
        self.going = sight.down || self.taking || sight.here || within(self.stirred, STIRRED);
        self.taking
    }

    /// A press at `at` came to a strip and goes on to what is below: it is
    /// the user's, made before the button-up of the drag was seen. Whether
    /// the strips have to be told to let the mouse through.
    fn let_by(&mut self, at: (f64, f64)) -> bool {
        self.from = Some(at);
        self.going && std::mem::replace(&mut self.taking, false)
    }

    /// In how long the next look is, with a button `down` or not.
    fn next_in(&self, down: bool) -> Duration {
        if down || self.taking { POLL_DOWN } else { POLL }
    }
}

/// The cursor at rest on a strip, a button down and no drag told of there.
#[derive(Debug, Default)]
struct Rest {
    /// Where, and when it came there or macOS was last to look again; `None`
    /// when it is not on one.
    at: Option<((f64, f64), Instant)>,
    /// How often macOS was to look again there.
    asked: u32,
}

impl Rest {
    /// Whether macOS is to look again now. `at`: where on a strip the cursor
    /// is, if it is there with a button down and the strip was told of no drag.
    fn asks(&mut self, at: Option<(f64, f64)>, now: Instant) -> bool {
        match (at, &mut self.at) {
            (Some(at), Some((was, last))) if at == *was => {
                let due = self.asked < ASKS && now - *last >= ASK_EVERY;
                if due {
                    *last = now;
                    self.asked += 1;
                }
                due
            }
            _ => {
                *self = Rest {
                    at: at.map(|at| (at, now)),
                    asked: 0,
                };
                false
            }
        }
    }
}

/// The rectangle around all of `monitors`; `None` when there are none.
fn desktop(monitors: &[Rect]) -> Option<Rect> {
    let first = *monitors.first()?;
    Some(monitors.iter().fold(first, |a, m| Rect {
        left: a.left.min(m.left),
        top: a.top.min(m.top),
        right: a.right.max(m.right),
        bottom: a.bottom.max(m.bottom),
    }))
}

/// What the strips saw of the file drag going on, to tell when a drag left
/// them without crossing and so has to be reported gone.
#[derive(Debug, Default)]
struct Watch {
    /// A file drag is over a strip.
    over: bool,
    /// The drag last reported crossed to a client.
    crossed: bool,
    /// Counts the drags entering, so a late check of one that left is not
    /// taken for the next.
    generation: u64,
}

impl Watch {
    /// A drag with files entered a strip; it is reported.
    fn entered(&mut self) {
        self.over = true;
        self.crossed = false;
        self.generation += 1;
    }

    /// The cursor crossed to a client with the drag.
    fn crossed(&mut self) {
        self.crossed = true;
    }

    /// Whether the button-up of the drag is still to come to a strip after
    /// it was seen: on a client (`hold`) that of one that crossed is put in
    /// there. After any other the next click is the user's, and macOS may
    /// tell the strip of the drop only much later.
    fn declines(&self, hold: bool) -> bool {
        hold && self.over && self.crossed
    }

    /// The drag left a strip, or ended on it. Returns the generation to
    /// [`settle`](Self::settle) a moment later: leaving because the capture
    /// moved the cursor away on crossing comes before the crossing is known.
    fn left(&mut self) -> u64 {
        self.over = false;
        self.generation
    }

    /// Whether the drag that left at `generation` went without crossing and
    /// is to be reported gone now (once).
    fn settle(&mut self, generation: u64) -> bool {
        if generation != self.generation || self.over || self.crossed {
            return false;
        }
        self.generation += 1;
        true
    }
}

/// How many presses on the strips go on at most within [`PASSES_IN`]: more
/// than a hand makes, and an end to it should one come to the strip again.
const PASSES: u32 = 6;
const PASSES_IN: Duration = Duration::from_secs(1);
/// How often a press that came to the strip again is tried again: macOS keeps
/// the strip under the mouse until the drag let go there is over for it too.
const TRIES: u32 = 25;

/// What the events of the clicks that go on wait for.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
enum Step {
    /// There are none.
    #[default]
    Idle,
    /// The strip to let the mouse through.
    Soon,
    /// macOS to take the button from the strip. It keeps a button with the
    /// window its press came to until it goes up, the next press too.
    Freeing,
}

/// The buttons whose press came to a strip and went on to what is below: their
/// button-up goes there too, that of a drag does not.
#[derive(Debug, Default)]
struct Passed {
    /// Those whose button-up did not come to a strip, as when it went to what
    /// is below by itself.
    down: Vec<isize>,
    /// The button pressed last, until its button-up came.
    held: Option<isize>,
    step: Step,
    /// A press is among the events still to be posted.
    fresh: bool,
    /// How often the last press came to the strip again.
    tries: u32,
    /// The presses that went on since then.
    lately: Option<(Instant, u32)>,
    /// The last press posted, until its button-up is: that may come later.
    posted: Option<(isize, (f64, f64))>,
}

impl Passed {
    /// Whether `button` going `down` or up on a strip at `now` goes on.
    fn goes(&mut self, button: isize, down: bool, now: Instant) -> bool {
        if !down {
            return self.up(button);
        }
        let (since, n) = self
            .lately
            .filter(|(t, _)| now.duration_since(*t) < PASSES_IN)
            .unwrap_or((now, 0));
        if n == PASSES {
            self.up(button);
            return false;
        }
        self.lately = Some((since, n + 1));
        self.press(button);
        self.tries = 0;
        true
    }

    /// Whether a button other than `button` is down (`held`, a bit for each)
    /// that was pressed elsewhere, not on a strip a moment before `now`: a
    /// drag came to the strip, and goes on.
    fn drags(&self, button: isize, held: usize, now: Instant) -> bool {
        let lately = self
            .lately
            .is_some_and(|(t, _)| now.duration_since(t) < PASSES_IN);
        let bit = |b: isize| 1usize.checked_shl(b as u32).unwrap_or(0);
        let here = self.down.iter().filter(|_| lately);
        held & !here.fold(bit(button), |bits, b| bits | bit(*b)) != 0
    }

    fn press(&mut self, button: isize) {
        self.up(button);
        self.down.push(button);
        self.held = Some(button);
        self.fresh = true;
    }

    /// Whether the press of `button` went on.
    fn up(&mut self, button: isize) -> bool {
        let pressed = self.down.contains(&button);
        self.down.retain(|b| *b != button);
        self.held = self.held.filter(|b| *b != button);
        pressed
    }

    /// An event that went on came to the strip again: whether it is to go on
    /// once more.
    fn again(&mut self, button: isize, down: bool) -> bool {
        if !down {
            return self.up(button);
        }
        self.tries += 1;
        if self.tries > TRIES {
            self.up(button);
            return false;
        }
        self.press(button);
        true
    }

    /// The event of `button`, going `down` or up at `at`, is posted: whether
    /// a move goes in before it.
    fn move_first(&mut self, button: isize, down: bool, at: (f64, f64)) -> bool {
        dragged(&mut self.posted, button, down, at)
    }

    /// An event that goes on is there: whether [`due`](Self::due) is to be
    /// asked for in a moment.
    fn wait(&mut self) -> bool {
        let idle = self.step == Step::Idle;
        if idle {
            self.step = Step::Soon;
        }
        idle
    }

    /// The strip lets the mouse through: the button to take from it first,
    /// by a button-up. With `None` the events are posted now.
    fn due(&mut self) -> Option<isize> {
        let held = self.held.filter(|_| self.fresh);
        self.step = if held.is_some() {
            Step::Freeing
        } else {
            Step::Idle
        };
        self.fresh &= held.is_some();
        held
    }

    /// That button-up came to the strip, or did not in time: whether the
    /// events are posted now.
    fn freed(&mut self) -> bool {
        let was = self.step == Step::Freeing;
        if was {
            self.step = Step::Idle;
            self.fresh = false;
        }
        was
    }
}

/// How the drag that crossed ends on the cover window. macOS looks for the
/// window under a drag only when an event of the mouse comes to it, and may
/// come to that much later than the event was posted: the cover stays until
/// the drag ended there. Taken away at a fixed time, the drag would now and
/// then be dropped on what is below.
///
/// One move is posted, no more: those that wait when the drag ends go to the
/// program it came from, which may take them for the start of another.
#[derive(Default)]
struct Cover {
    /// The button-up was posted.
    released: bool,
    /// The drag ended.
    ended: bool,
    /// How often [`next`](Self::next) was asked since the cover was put where
    /// it is, or the button-up was posted.
    ticks: u32,
    /// How often the cover went after the cursor.
    moves: u32,
}

/// How often [`Cover::next`] is asked before the button-up is posted, for
/// the cover to be in place: 100 ms.
const COVER_SETTLE: u32 = 5;

/// How often at most after it, for the drag to end: 2 s.
const COVER_TICKS: u32 = 100;

/// How often at most the cover goes after the cursor.
const COVER_MOVES: u32 = 10;

/// kCGEventSourceUserData of the button-up posted for a drag that crossed,
/// of the move before it and of the move for macOS to look again: the
/// capture's tap lets these by.
pub const RELEASE_MARK: i64 = 0x466c_6f67;

/// What to do next with a [`Cover`].
#[derive(Debug, PartialEq, Eq)]
enum CoverStep {
    Wait,
    /// Post a move, for the drag to see the cover, and the button-up.
    Release,
    Close,
}

impl Cover {
    fn next(&mut self) -> CoverStep {
        self.ticks += 1;
        if !self.released && self.ticks >= COVER_SETTLE {
            self.released = true;
            self.ticks = 0;
            CoverStep::Release
        } else if self.released && (self.ended || self.ticks > COVER_TICKS) {
            CoverStep::Close
        } else {
            CoverStep::Wait
        }
    }

    /// The cursor is not on the cover: whether that goes after it.
    fn follows(&mut self) -> bool {
        let goes = !self.released && self.moves < COVER_MOVES;
        if goes {
            self.moves += 1;
            self.ticks = 0;
        }
        goes
    }

    /// The drag left the cover, or was let go of on it.
    fn left(&mut self) {
        self.ended |= self.released;
    }
}

/// Whether a move goes before the event of `button`, going `down` or up at
/// `at`, when the events go on one after the other: with the button-up where
/// the press was not, the mouse was dragged, and its moves went to the strip.
/// `pressed` keeps the last press, `None` at the first event.
fn dragged(
    pressed: &mut Option<(isize, (f64, f64))>,
    button: isize,
    down: bool,
    at: (f64, f64),
) -> bool {
    if down {
        *pressed = Some((button, at));
        return false;
    }
    pressed
        .take_if(|(b, _)| *b == button)
        .is_some_and(|(_, from)| from != at)
}

/// Set once a press that came to a strip goes on to what is below.
static GOES_ON: AtomicBool = AtomicBool::new(false);

/// Kept by who has the events of the buttons before macOS finds the window
/// they go to: where the button was pressed.
#[derive(Default)]
pub struct Pressed(Option<(isize, (f64, f64))>);

impl Pressed {
    /// `button` goes `down` or up at `at`: whether a move to there is to go
    /// in first. A press that came to a strip goes on a moment later, and
    /// the strip had the moves made until macOS is done with that. When the
    /// button-up is the next thing, what is below hears of none that ends
    /// where it is.
    pub fn move_first(&mut self, button: isize, down: bool, at: (f64, f64)) -> bool {
        if down {
            GOES_ON.store(false, Ordering::Relaxed);
        }
        dragged(&mut self.0, button, down, at) && GOES_ON.load(Ordering::Relaxed)
    }
}

/// Whether an event of NSEventType `ty` is a button going down (true) or up;
/// `None` for any other.
fn button_event(ty: usize) -> Option<bool> {
    match ty {
        1 | 3 | 25 => Some(true),
        2 | 4 | 26 => Some(false),
        _ => None,
    }
}

/// The windows of one start, made and closed in jobs the main thread runs
/// later, one after the other.
struct Windows<T> {
    /// Set before the job that closes them is queued: a job making windows
    /// that comes after it makes none.
    stopped: AtomicBool,
    made: Mutex<Vec<T>>,
}

impl<T> Default for Windows<T> {
    fn default() -> Windows<T> {
        Windows {
            stopped: AtomicBool::new(false),
            made: Mutex::new(Vec::new()),
        }
    }
}

impl<T> Windows<T> {
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// `f` of the windows made.
    fn with<R>(&self, f: impl FnOnce(&[T]) -> R) -> R {
        f(&self.made.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn add(&self, window: T) {
        self.made
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(window);
    }

    /// The windows made so far, to close.
    fn take(&self) -> Vec<T> {
        std::mem::take(&mut *self.made.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[cfg(target_os = "macos")]
pub use imp::{MacDragSource, pump_main};

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::RefCell;
    use std::ffi::{CStr, CString, OsStr, c_char, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock, Weak};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        CocoaRect, Cover, CoverStep, GOES_ON, Look, POLL, Passed, RELEASE_MARK, Rest, Sight, Step,
        Watch, Windows, around, button_event, strips_on,
    };
    use crate::source::{DragSource, Edge, OnFiles};
    use crate::{Log, Rect};

    /// Where the log lines go: set by the last source made.
    static LOG: Mutex<Option<Log>> = Mutex::new(None);

    fn log_line(args: std::fmt::Arguments<'_>) {
        let log = *LOG.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(log) = log {
            log(args);
        }
    }

    macro_rules! log {
        ($($arg:tt)*) => {
            log_line(format_args!($($arg)*))
        };
    }

    type Id = *mut c_void;
    type Sel = *mut c_void;
    type Class = *mut c_void;

    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    struct NSPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    struct NSSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    struct NSRect {
        origin: NSPoint,
        size: NSSize,
    }

    impl From<CocoaRect> for NSRect {
        fn from(r: CocoaRect) -> NSRect {
            NSRect {
                origin: NSPoint { x: r.x, y: r.y },
                size: NSSize {
                    width: r.w,
                    height: r.h,
                },
            }
        }
    }

    /// Opaque structures only used by address.
    #[repr(C)]
    struct Opaque {
        _private: [u8; 0],
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Class;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
        fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra: usize) -> Class;
        fn objc_registerClassPair(class: Class);
        fn class_addMethod(class: Class, name: Sel, imp: *const c_void, types: *const c_char)
        -> u8;
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        static NSPasteboardTypeFileURL: Id;
        static NSPasteboardURLReadingFileURLsOnlyKey: Id;
        static NSPasteboardNameDrag: Id;
        static NSApp: Id;
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {
        static NSDefaultRunLoopMode: Id;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayBounds(display: u32) -> NSRect;
        fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
        fn CGEventCreate(source: *mut c_void) -> *mut c_void;
        fn CGEventGetLocation(event: *mut c_void) -> NSPoint;
        fn CGEventCreateMouseEvent(
            source: *mut c_void,
            ty: u32,
            position: NSPoint,
            button: u32,
        ) -> *mut c_void;
        fn CGEventPost(tap: u32, event: *mut c_void);
        fn CGEventGetFlags(event: *mut c_void) -> u64;
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventGetType(event: *mut c_void) -> u32;
        fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
        fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: *const c_void;
        fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
        fn CFRelease(cf: *const c_void);
    }

    // libdispatch and libpthread, both in libSystem.
    unsafe extern "C" {
        static _dispatch_main_q: Opaque;
        fn dispatch_async_f(
            queue: *const Opaque,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
        fn dispatch_after_f(
            when: u64,
            queue: *const Opaque,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
        fn dispatch_time(when: u64, delta: i64) -> u64;
        fn pthread_main_np() -> i32;
    }

    /// `objc_msgSend` with the signature of the method called. The runtime
    /// entry point has none of its own and must be called through the right
    /// one.
    macro_rules! msg {
        ($ret:ty; $obj:expr, $sel:expr $(, $arg:expr => $t:ty)*) => {{
            let f: unsafe extern "C" fn(Id, Sel $(, $t)*) -> $ret =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            f($obj, sel($sel) $(, $arg)*)
        }};
    }

    /// # Safety
    /// Calls into the Objective-C runtime.
    unsafe fn sel(name: &CStr) -> Sel {
        unsafe { sel_registerName(name.as_ptr()) }
    }

    /// # Safety
    /// Calls into the Objective-C runtime.
    unsafe fn class(name: &CStr) -> Id {
        unsafe { objc_getClass(name.as_ptr()) }
    }

    /// An autorelease pool for the calls made while it lives.
    struct Pool(*mut c_void);

    impl Pool {
        fn new() -> Pool {
            // SAFETY: popped on drop, on the same thread.
            Pool(unsafe { objc_autoreleasePoolPush() })
        }
    }

    impl Drop for Pool {
        fn drop(&mut self) {
            // SAFETY: pushed by `Pool::new`.
            unsafe { objc_autoreleasePoolPop(self.0) }
        }
    }

    // NSDragOperation.
    const DRAG_NONE: usize = 0;
    const DRAG_COPY: usize = 1;
    // NSWindowStyleMaskBorderless, NSBackingStoreBuffered.
    const BORDERLESS: usize = 0;
    const BUFFERED: usize = 2;
    /// NSStatusWindowLevel: above normal and floating windows and the Dock.
    const STATUS_LEVEL: isize = 25;
    // NSWindowCollectionBehavior: on every Space, left in place by Mission
    // Control, out of the window cycle, beside full screen windows.
    const ALL_SPACES: usize = 1 << 0;
    const STATIONARY: usize = 1 << 4;
    const IGNORES_CYCLE: usize = 1 << 6;
    const FULL_SCREEN_AUXILIARY: usize = 1 << 8;
    /// NSApplicationActivationPolicyAccessory: no Dock icon, no menu bar.
    const ACCESSORY: isize = 1;
    /// NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical.
    const NO_NAP: u64 = 0x00EF_FFFF | 0xFF_0000_0000;
    /// kCFRunLoopRunFinished: the mode had nothing to run.
    const RUN_FINISHED: i32 = 1;
    /// NSEventMaskAny.
    const ANY_EVENT: u64 = u64::MAX;
    /// The legacy type name, still put by some programs.
    const FILENAMES_TYPE: &CStr = c"NSFilenamesPboardType";
    /// The class of the strip's view.
    const VIEW_CLASS: &CStr = c"FloeDragEdgeView";
    /// NSPopUpMenuWindowLevel: the cover goes above everything else.
    const COVER_LEVEL: isize = 101;
    /// The size of the window put under the cursor to end a crossed drag.
    const COVER: f64 = 64.0;
    // CGEventType.
    const LEFT_MOUSE_UP: u32 = 2;
    const RIGHT_MOUSE_UP: u32 = 4;
    const OTHER_MOUSE_UP: u32 = 26;
    const MOUSE_MOVED: u32 = 5;
    const RIGHT_MOUSE_DRAGGED: u32 = 7;
    const OTHER_MOUSE_DRAGGED: u32 = 27;
    const LEFT_MOUSE_DRAGGED: u32 = 6;
    /// kCGSessionEventTap: after the capture's HID level tap, which so does
    /// not take the events for the client.
    const SESSION_EVENT_TAP: u32 = 1;
    /// kCGHIDEventTap: where the events of the mouse itself come in, in front
    /// of the capture's tap.
    const HID_EVENT_TAP: u32 = 0;
    /// How often it is looked at how the drag on the cover goes on.
    const COVER_POLL: Duration = Duration::from_millis(20);
    /// How long after a drag left a strip it is reported gone unless it
    /// crossed: the capture moves the cursor away from the edge on crossing
    /// before the crossing reaches [`DragSource::crossed`].
    const SETTLE: Duration = Duration::from_millis(400);
    /// How long the main thread may take to make the windows before the log
    /// says it runs no event loop.
    const MAIN_WAIT: Duration = Duration::from_secs(3);

    /// BOOL in a method type encoding.
    #[cfg(target_arch = "aarch64")]
    const BOOL_ENC: &str = "B";
    #[cfg(not(target_arch = "aarch64"))]
    const BOOL_ENC: &str = "c";

    /// How long a click that came to a strip waits for the strip to let the
    /// mouse through, before it goes on to what is below.
    const PASS_SETTLE: Duration = Duration::from_millis(5);
    /// The same for one that came to the strip again.
    const PASS_AGAIN: Duration = Duration::from_millis(20);
    /// How long at most the button-up that takes the button from the strip is
    /// waited for.
    const FREE_WAIT: Duration = Duration::from_millis(50);
    /// kCGMouseEventButtonNumber.
    const BUTTON_NUMBER: u32 = 3;
    /// kCGMouseEventClickState.
    const CLICK_STATE: u32 = 1;
    /// kCGEventSourceUserData, and what it is on an event that went on, and
    /// on the button-up that takes the button from the strip.
    const USER_DATA: u32 = 42;
    const WENT_ON: i64 = 0x466c_6f65;
    const FREES: i64 = WENT_ON + 1;

    /// What the strips of one `start` share with the source.
    struct Shared {
        on_files: OnFiles,
        watch: Mutex<Watch>,
        /// The strips themselves, for a click that comes to one.
        strips: OnceLock<Weak<Strips>>,
    }

    impl Shared {
        fn watch(&self) -> MutexGuard<'_, Watch> {
            self.watch.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    thread_local! {
        /// The strip views of this (main) thread and whom each reports to.
        /// A cover's view is not here: it reports nothing and refuses all.
        static VIEWS: RefCell<Vec<(Id, Arc<Shared>)>> = const { RefCell::new(Vec::new()) };
        /// The buttons going on to what is below the strips, and their events
        /// still to be posted.
        static PASSED: RefCell<(Passed, Vec<Id>)> =
            RefCell::default();
        /// The view of the cover shown last, and how its drag goes on.
        static COVERED: RefCell<Option<(Id, Cover)>> = const { RefCell::new(None) };
    }

    /// Runs `f` on what is known of the drag on the cover with this view;
    /// `None` when there is none, or a later one.
    fn covered<R>(view: Id, f: impl FnOnce(&mut Cover) -> R) -> Option<R> {
        COVERED.with(|c| match c.borrow_mut().as_mut() {
            Some((v, cover)) if *v == view => Some(f(cover)),
            _ => None,
        })
    }

    /// Has a click that came to a strip go on to what is below it, where it
    /// would have gone without the strip. False when `event` is none.
    ///
    /// # Safety
    /// Main thread only; an NSEvent.
    unsafe fn pass_on(event: Id) -> bool {
        unsafe {
            let Some(down) = button_event(msg!(usize; event, c"type")) else {
                return false;
            };
            let window = msg!(Id; event, c"window");
            if window.is_null() {
                return false;
            }
            let Some(shared) = shared_of(msg!(Id; window, c"contentView")) else {
                return false;
            };
            let of = msg!(Id; event, c"CGEvent");
            if of.is_null() {
                return false;
            }
            let mark = CGEventGetIntegerValueField(of, USER_DATA);
            if mark == FREES {
                if PASSED.with(|p| p.borrow_mut().0.freed()) {
                    post_passed();
                }
                return true;
            }
            let again = mark == WENT_ON;
            let button = msg!(isize; event, c"buttonNumber");
            let held = msg!(usize; class(c"NSEvent"), c"pressedMouseButtons");
            let goes = PASSED.with(|p| {
                let passed = &mut p.borrow_mut().0;
                // The strip stays for the drag, or it would not hear of it.
                if down && !again && passed.drags(button, held, Instant::now()) {
                    return false;
                }
                if again {
                    passed.again(button, down)
                } else {
                    passed.goes(button, down, Instant::now())
                }
            });
            if !goes {
                return again;
            }
            // A new one: a copy keeps the window it went to, the strip.
            let new = click_event(
                msg!(usize; event, c"type") as u32,
                button,
                CGEventGetLocation(of),
                CGEventGetIntegerValueField(of, CLICK_STATE),
                CGEventGetFlags(of),
                WENT_ON,
            );
            if new.is_null() {
                return false;
            }
            let at = CGEventGetLocation(of);
            if let Some(strips) = shared.strips.get().and_then(Weak::upgrade)
                && down
            {
                strips.let_by(if again { pointer() } else { (at.x, at.y) });
            }
            if down {
                GOES_ON.store(true, Ordering::Relaxed);
            }
            let first = PASSED.with(|p| {
                let (passed, waiting) = &mut *p.borrow_mut();
                waiting.push(new);
                passed.wait()
            });
            if first {
                on_main_after(if again { PASS_AGAIN } else { PASS_SETTLE }, || {
                    let Some(button) = PASSED.with(|p| p.borrow_mut().0.due()) else {
                        post_passed();
                        return;
                    };
                    let (x, y) = pointer();
                    let up = match button {
                        0 => LEFT_MOUSE_UP,
                        1 => RIGHT_MOUSE_UP,
                        _ => OTHER_MOUSE_UP,
                    };
                    let up = click_event(up, button, NSPoint { x, y }, 1, 0, FREES);
                    if !up.is_null() {
                        CGEventPost(SESSION_EVENT_TAP, up);
                        CFRelease(up as *const c_void);
                    }
                    on_main_after(FREE_WAIT, || {
                        if PASSED.with(|p| p.borrow_mut().0.freed()) {
                            post_passed();
                        }
                    });
                });
            }
            true
        }
    }

    /// A mouse event of type `ty`, marked `mark` ([`WENT_ON`], [`FREES`]); the
    /// caller's to release. Null when it cannot be made.
    ///
    /// # Safety
    /// Calls into Quartz.
    unsafe fn click_event(
        ty: u32,
        button: isize,
        at: NSPoint,
        clicks: i64,
        flags: u64,
        mark: i64,
    ) -> Id {
        unsafe {
            let e = CGEventCreateMouseEvent(null_mut(), ty, at, button as u32);
            if !e.is_null() {
                CGEventSetIntegerValueField(e, CLICK_STATE, clicks);
                CGEventSetIntegerValueField(e, USER_DATA, mark);
                CGEventSetFlags(e, flags);
            }
            e
        }
    }

    /// The type of a move with `button` held.
    fn drag_type(button: isize) -> u32 {
        match button {
            0 => LEFT_MOUSE_DRAGGED,
            1 => RIGHT_MOUSE_DRAGGED,
            _ => OTHER_MOUSE_DRAGGED,
        }
    }

    /// Posts the events of the clicks that go on, in the order they came,
    /// behind the capture's tap, which had them already.
    ///
    /// # Safety
    /// Main thread only.
    unsafe fn post_passed() {
        let (events, held) = PASSED.with(|p| {
            let (passed, waiting) = &mut *p.borrow_mut();
            (std::mem::take(waiting), passed.held)
        });
        let (x, y) = pointer();
        let mut moved = false;
        // The modifiers held, for the moves put in too.
        let mut flags = 0;
        for e in events {
            // SAFETY: made by `click_event`, let go of here.
            unsafe {
                let at = CGEventGetLocation(e);
                moved |= (at.x, at.y) != (x, y);
                flags = CGEventGetFlags(e);
                let button = CGEventGetIntegerValueField(e, BUTTON_NUMBER) as isize;
                let down = button_event(CGEventGetType(e) as usize) == Some(true);
                if PASSED.with(|p| p.borrow_mut().0.move_first(button, down, (at.x, at.y))) {
                    let drag = click_event(drag_type(button), button, at, 0, flags, WENT_ON);
                    if !drag.is_null() {
                        CGEventPost(SESSION_EVENT_TAP, drag);
                        CFRelease(drag as *const c_void);
                    }
                }
                CGEventPost(SESSION_EVENT_TAP, e);
                CFRelease(e as *const c_void);
            }
        }
        // A press puts the cursor where it was made, a button-up after it
        // does not: back to where it is.
        if moved {
            let ty = held.map_or(MOUSE_MOVED, drag_type);
            // SAFETY: made and let go of here.
            unsafe {
                let button = held.unwrap_or(0);
                let e = click_event(ty, button, NSPoint { x, y }, 0, flags, WENT_ON);
                if !e.is_null() {
                    CGEventPost(SESSION_EVENT_TAP, e);
                    CFRelease(e as *const c_void);
                }
            }
        }
    }

    /// The `Shared` of a strip view.
    fn shared_of(view: Id) -> Option<Arc<Shared>> {
        VIEWS.with(|v| {
            v.borrow()
                .iter()
                .find(|(w, _)| *w == view)
                .map(|(_, s)| s.clone())
        })
    }

    type Job = Box<dyn FnOnce() + Send>;

    unsafe extern "C" fn run_job(ctx: *mut c_void) {
        // SAFETY: made by `Box::into_raw` in `on_main` or `on_main_after`,
        // run once.
        let job = unsafe { Box::from_raw(ctx as *mut Job) };
        job();
    }

    /// Runs `f` on the main thread: now when called there, else through the
    /// main dispatch queue (run while the main thread runs [`pump_main`]).
    fn on_main(f: impl FnOnce() + Send + 'static) {
        // SAFETY: a plain query.
        if unsafe { pthread_main_np() } != 0 {
            f();
            return;
        }
        let job: Box<Job> = Box::new(Box::new(f));
        // SAFETY: the main queue; the context is taken back by `run_job`.
        unsafe {
            dispatch_async_f(
                &raw const _dispatch_main_q,
                Box::into_raw(job).cast(),
                run_job,
            )
        };
    }

    /// Runs `f` on the main thread after `delay`.
    fn on_main_after(delay: Duration, f: impl FnOnce() + Send + 'static) {
        let job: Box<Job> = Box::new(Box::new(f));
        let nanos = i64::try_from(delay.as_nanos()).unwrap_or(i64::MAX);
        // SAFETY: as in `on_main`; DISPATCH_TIME_NOW is 0.
        unsafe {
            dispatch_after_f(
                dispatch_time(0, nanos),
                &raw const _dispatch_main_q,
                Box::into_raw(job).cast(),
                run_job,
            )
        };
    }

    /// The shared application, set up once per process (by whichever drag
    /// part comes first) to have windows without a Dock icon.
    ///
    /// # Safety
    /// Main thread only.
    unsafe fn app() -> Id {
        static DONE: AtomicBool = AtomicBool::new(false);
        unsafe {
            let app = msg!(Id; class(c"NSApplication"), c"sharedApplication");
            if !DONE.swap(true, Ordering::AcqRel)
                && msg!(isize; app, c"activationPolicy") != ACCESSORY
            {
                msg!(u8; app, c"setActivationPolicy:", ACCESSORY => isize);
                msg!((); app, c"finishLaunching");
                // An application in the background may be napped, its timers
                // and threads slowed: the capture must not be.
                let info = msg!(Id; class(c"NSProcessInfo"), c"processInfo");
                let reason = msg!(Id; class(c"NSString"), c"stringWithUTF8String:",
                    c"Floe forwards input".as_ptr() => *const c_char);
                let token = msg!(Id; info, c"beginActivityWithOptions:reason:",
                    NO_NAP => u64, reason => Id);
                if !token.is_null() {
                    // Held for the life of the process.
                    msg!(Id; token, c"retain");
                }
            }
            app
        }
    }

    /// Runs the main thread's event loop for `wait`. Until a drag part made
    /// the application it only runs the main run loop, which runs what was
    /// queued for the main thread (the drag parts' setup); after, it also
    /// hands out the AppKit events that come (the drag messages among them).
    /// On another thread it only sleeps.
    pub fn pump_main(wait: Duration) {
        // SAFETY: a plain query.
        if unsafe { pthread_main_np() } == 0 {
            thread::sleep(wait);
            return;
        }
        let _pool = Pool::new();
        // SAFETY: CoreFoundation and AppKit calls on the main thread.
        unsafe {
            let app = std::ptr::read_volatile(&raw const NSApp);
            if app.is_null() {
                let start = Instant::now();
                let r = CFRunLoopRunInMode(kCFRunLoopDefaultMode, wait.as_secs_f64(), 0);
                if r == RUN_FINISHED {
                    thread::sleep(wait.saturating_sub(start.elapsed()));
                }
                return;
            }
            let until = msg!(Id; class(c"NSDate"), c"dateWithTimeIntervalSinceNow:",
                wait.as_secs_f64() => f64);
            loop {
                let event = msg!(Id; app, c"nextEventMatchingMask:untilDate:inMode:dequeue:",
                    ANY_EVENT => u64, until => Id, NSDefaultRunLoopMode => Id, 1u8 => u8);
                if event.is_null() {
                    break;
                }
                if !pass_on(event) {
                    msg!((); app, c"sendEvent:", event => Id);
                }
            }
        }
    }

    /// The file paths on the dragging pasteboard of `info` (an object of
    /// `NSDraggingInfo`).
    ///
    /// # Safety
    /// Main thread, inside a drag message.
    unsafe fn dragged_files(info: Id) -> Vec<PathBuf> {
        let _pool = Pool::new();
        let mut paths = Vec::new();
        unsafe {
            let pb = msg!(Id; info, c"draggingPasteboard");
            if pb.is_null() {
                return paths;
            }
            let classes = msg!(Id; class(c"NSArray"), c"arrayWithObject:",
                class(c"NSURL") => Id);
            let yes = msg!(Id; class(c"NSNumber"), c"numberWithBool:", 1u8 => u8);
            let options = msg!(Id; class(c"NSDictionary"), c"dictionaryWithObject:forKey:",
                yes => Id, NSPasteboardURLReadingFileURLsOnlyKey => Id);
            let urls = msg!(Id; pb, c"readObjectsForClasses:options:",
                classes => Id, options => Id);
            if urls.is_null() {
                return paths;
            }
            let n = msg!(usize; urls, c"count");
            for i in 0..n {
                let url = msg!(Id; urls, c"objectAtIndex:", i => usize);
                let fs = msg!(*const c_char; url, c"fileSystemRepresentation");
                if !fs.is_null() {
                    let bytes = CStr::from_ptr(fs).to_bytes();
                    paths.push(PathBuf::from(OsStr::from_bytes(bytes)));
                }
            }
        }
        paths
    }

    /// What `f` finds on the dragging pasteboard; `None` when there is none.
    ///
    /// # Safety
    /// Main thread only.
    unsafe fn drag_board<R>(f: impl FnOnce(Id) -> R) -> Option<R> {
        let _pool = Pool::new();
        // SAFETY: a plain query.
        let pb = unsafe {
            msg!(Id; class(c"NSPasteboard"), c"pasteboardWithName:", NSPasteboardNameDrag => Id)
        };
        (!pb.is_null()).then(|| f(pb))
    }

    /// Whether the pasteboard holds files, of the types the strips take.
    ///
    /// # Safety
    /// Main thread only; a pasteboard.
    unsafe fn has_files(pb: Id) -> bool {
        [c"public.file-url", FILENAMES_TYPE].iter().any(|ty| {
            // SAFETY: a plain query.
            unsafe {
                let ty = msg!(Id; class(c"NSString"), c"stringWithUTF8String:",
                    ty.as_ptr() => *const c_char);
                let types = msg!(Id; class(c"NSArray"), c"arrayWithObject:", ty => Id);
                !msg!(Id; pb, c"availableTypeFromArray:", types => Id).is_null()
            }
        })
    }

    /// A drag left a strip or ended on it: reported gone a moment later
    /// unless it crossed by then.
    fn left(shared: &Arc<Shared>) {
        let generation = shared.watch().left();
        let shared = shared.clone();
        on_main_after(SETTLE, move || {
            if shared.watch().settle(generation) {
                (shared.on_files)(Vec::new());
            }
        });
    }

    unsafe extern "C" fn dragging_entered(this: Id, _sel: Sel, info: Id) -> usize {
        let Some(shared) = shared_of(this) else {
            return DRAG_NONE;
        };
        // SAFETY: called by AppKit on the main thread with the drag.
        let paths = unsafe { dragged_files(info) };
        if paths.is_empty() {
            return DRAG_NONE;
        }
        log!("file drag at the edge: {} item(s)", paths.len());
        shared.watch().entered();
        (shared.on_files)(paths);
        DRAG_COPY
    }

    unsafe extern "C" fn dragging_updated(this: Id, _sel: Sel, _info: Id) -> usize {
        match shared_of(this) {
            Some(s) if s.watch().over => DRAG_COPY,
            _ => DRAG_NONE,
        }
    }

    /// A drag that was on the view ended, there or elsewhere.
    unsafe extern "C" fn dragging_ended(this: Id, _sel: Sel, _info: Id) {
        covered(this, Cover::left);
    }

    unsafe extern "C" fn dragging_exited(this: Id, _sel: Sel, _info: Id) {
        covered(this, Cover::left);
        if let Some(s) = shared_of(this)
            && s.watch().over
        {
            left(&s);
        }
    }

    /// Refuses the drop: the strip only watches drags go by. A drag let go
    /// on it ended without crossing.
    unsafe extern "C" fn refuse_drop(this: Id, _sel: Sel, _info: Id) -> u8 {
        covered(this, Cover::left);
        if let Some(s) = shared_of(this)
            && s.watch().over
        {
            left(&s);
        }
        0
    }

    /// The view class of the strip, made once.
    ///
    /// # Safety
    /// Calls into the Objective-C runtime.
    unsafe fn view_class() -> Class {
        static MADE: Once = Once::new();
        unsafe {
            MADE.call_once(|| {
                let cls = objc_allocateClassPair(class(c"NSView"), VIEW_CLASS.as_ptr(), 0);
                if cls.is_null() {
                    return;
                }
                let op = c"Q@:@";
                let none = c"v@:@";
                let boolean =
                    CString::new(format!("{BOOL_ENC}@:@")).expect("no NUL in the encoding");
                let entered: unsafe extern "C" fn(Id, Sel, Id) -> usize = dragging_entered;
                let updated: unsafe extern "C" fn(Id, Sel, Id) -> usize = dragging_updated;
                let exited: unsafe extern "C" fn(Id, Sel, Id) = dragging_exited;
                let ended: unsafe extern "C" fn(Id, Sel, Id) = dragging_ended;
                let refuse: unsafe extern "C" fn(Id, Sel, Id) -> u8 = refuse_drop;
                let methods: [(&CStr, *const c_void, *const c_char); 6] = [
                    (c"draggingEntered:", entered as *const c_void, op.as_ptr()),
                    (c"draggingUpdated:", updated as *const c_void, op.as_ptr()),
                    (c"draggingExited:", exited as *const c_void, none.as_ptr()),
                    (c"draggingEnded:", ended as *const c_void, none.as_ptr()),
                    (
                        c"prepareForDragOperation:",
                        refuse as *const c_void,
                        boolean.as_ptr(),
                    ),
                    (
                        c"performDragOperation:",
                        refuse as *const c_void,
                        boolean.as_ptr(),
                    ),
                ];
                for (name, imp, types) in methods {
                    class_addMethod(cls, sel(name), imp, types);
                }
                objc_registerClassPair(cls);
            });
            class(VIEW_CLASS)
        }
    }

    /// The active displays in global display points, in the order and form
    /// of the capture's monitor list (`Edge::server_monitor` counts in it).
    fn monitors() -> Vec<Rect> {
        let mut ids = [0u32; 32];
        let mut n = 0u32;
        // SAFETY: the list has room for the count passed.
        let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) };
        if err != 0 {
            return Vec::new();
        }
        ids[..n as usize]
            .iter()
            .map(|id| {
                // SAFETY: display ids from the list.
                let r = unsafe { CGDisplayBounds(*id) };
                let (left, top) = (r.origin.x.floor() as i32, r.origin.y.floor() as i32);
                Rect {
                    left,
                    top,
                    right: left + r.size.width.round() as i32,
                    bottom: top + r.size.height.round() as i32,
                }
            })
            .filter(|r| r.width() > 0 && r.height() > 0)
            .collect()
    }

    /// The height of the main display, which Cocoa coordinates count from.
    fn main_height() -> f64 {
        // SAFETY: plain calls with values.
        unsafe { CGDisplayBounds(CGMainDisplayID()).size.height }
    }

    /// Makes a window at `frame` whose view takes file drags and refuses the
    /// drop: a strip reporting to `shared`, or with `None` a cover that only
    /// refuses. It is not on the screen yet ([`show_window`]).
    ///
    /// # Safety
    /// Main thread only.
    unsafe fn open_window(
        frame: CocoaRect,
        shared: Option<&Arc<Shared>>,
        level: isize,
    ) -> Result<Id, String> {
        let _pool = Pool::new();
        unsafe {
            app();
            let view_cls = view_class();
            if view_cls.is_null() {
                return Err("cannot make the drop view class".into());
            }
            let frame: NSRect = frame.into();
            let window = msg!(Id; class(c"NSWindow"), c"alloc");
            let window = msg!(Id; window, c"initWithContentRect:styleMask:backing:defer:",
                frame => NSRect, BORDERLESS => usize, BUFFERED => usize, 0u8 => u8);
            if window.is_null() {
                return Err("cannot make the edge window".into());
            }
            msg!((); window, c"setReleasedWhenClosed:", 0u8 => u8);
            msg!((); window, c"setOpaque:", 0u8 => u8);
            msg!((); window, c"setHasShadow:", 0u8 => u8);
            // Nearly transparent: a window with nothing drawn would let the
            // drag through to the window below.
            let color = msg!(Id; class(c"NSColor"), c"colorWithCalibratedWhite:alpha:",
                0.0f64 => f64, 0.01f64 => f64);
            msg!((); window, c"setBackgroundColor:", color => Id);
            msg!((); window, c"setLevel:", level => isize);
            msg!((); window, c"setCollectionBehavior:",
                ALL_SPACES | STATIONARY | IGNORES_CYCLE | FULL_SCREEN_AUXILIARY => usize);
            let bounds = NSRect {
                origin: NSPoint { x: 0.0, y: 0.0 },
                size: frame.size,
            };
            let view = msg!(Id; view_cls, c"alloc");
            let view = msg!(Id; view, c"initWithFrame:", bounds => NSRect);
            if view.is_null() {
                msg!((); window, c"release");
                return Err("cannot make the drop view".into());
            }
            let filenames = msg!(Id; class(c"NSString"), c"stringWithUTF8String:",
                FILENAMES_TYPE.as_ptr() => *const c_char);
            let types = [NSPasteboardTypeFileURL, filenames];
            let types = msg!(Id; class(c"NSArray"), c"arrayWithObjects:count:",
                types.as_ptr() => *const Id, types.len() => usize);
            msg!((); view, c"registerForDraggedTypes:", types => Id);
            msg!((); window, c"setContentView:", view => Id);
            if let Some(shared) = shared {
                VIEWS.with(|v| v.borrow_mut().push((view, shared.clone())));
            }
            // The window keeps the view.
            msg!((); view, c"release");
            Ok(window)
        }
    }

    /// Puts a window of `open_window` on the screen, above the others.
    ///
    /// # Safety
    /// Main thread only; `window` from `open_window`.
    unsafe fn show_window(window: Id) {
        let _pool = Pool::new();
        unsafe {
            msg!((); window, c"orderFrontRegardless");
            // Drawn now: until its background is drawn the window is not
            // there for the pointer.
            msg!((); window, c"display");
        }
    }

    /// Has a window of `open_window` take the mouse, and what is dragged, or
    /// let it through to what is below.
    ///
    /// # Safety
    /// Main thread only; `window` from `open_window`.
    unsafe fn take_mouse(window: Id, on: bool) {
        let _pool = Pool::new();
        unsafe { msg!((); window, c"setIgnoresMouseEvents:", u8::from(!on) => u8) };
    }

    /// Takes a window of `open_window` away.
    ///
    /// # Safety
    /// Main thread only; `window` from `open_window`, not used after.
    unsafe fn close_window(window: Id) {
        let _pool = Pool::new();
        unsafe {
            let view = msg!(Id; window, c"contentView");
            VIEWS.with(|v| v.borrow_mut().retain(|(w, _)| *w != view));
            if !view.is_null() {
                msg!((); view, c"unregisterDraggedTypes");
            }
            msg!((); window, c"orderOut:", null_mut::<c_void>() => Id);
            msg!((); window, c"close");
            msg!((); window, c"release");
        }
    }

    /// Where the cursor is, in Cocoa screen coordinates.
    ///
    /// # Safety
    /// Calls into AppKit.
    unsafe fn cursor() -> (f64, f64) {
        let p = unsafe { msg!(NSPoint; class(c"NSEvent"), c"mouseLocation") };
        (p.x, p.y)
    }

    /// Where the cursor is, in global display coordinates; on any thread.
    fn pointer() -> (f64, f64) {
        // SAFETY: plain calls; the event is let go of here.
        unsafe {
            let probe = CGEventCreate(null_mut());
            if probe.is_null() {
                return (0.0, 0.0);
            }
            let at = CGEventGetLocation(probe);
            CFRelease(probe as *const c_void);
            (at.x, at.y)
        }
    }

    /// Posts a move to where the cursor is, should it still be `at` and a
    /// button still be down. One without a button, though one is down: the
    /// drag goes by it all the same, no window takes it for a button that is
    /// down should that have gone up meanwhile, and on a client it is not
    /// counted for one of the server's moves.
    ///
    /// # Safety
    /// Main thread only.
    unsafe fn post_still(at: (f64, f64)) {
        let (x, y) = pointer();
        // SAFETY: plain queries; the event is made and let go of here.
        unsafe {
            if cursor() != at || msg!(usize; class(c"NSEvent"), c"pressedMouseButtons") == 0 {
                return;
            }
            let e = CGEventCreateMouseEvent(null_mut(), MOUSE_MOVED, NSPoint { x, y }, 0);
            if !e.is_null() {
                CGEventSetIntegerValueField(e, USER_DATA, RELEASE_MARK);
                CGEventPost(HID_EVENT_TAP, e);
                CFRelease(e as *const c_void);
            }
        }
    }

    /// Posts a left drag move where the cursor is, and a button-up: the drag
    /// still held here sees the window under the cursor (the cover), and ends
    /// there. In front of the capture's tap, so that the button is up also in
    /// what macOS keeps of the mouse itself ([`RELEASE_MARK`]).
    ///
    /// # Safety
    /// Calls into Quartz.
    unsafe fn post_release() {
        let (x, y) = pointer();
        for ty in [LEFT_MOUSE_DRAGGED, LEFT_MOUSE_UP] {
            // SAFETY: made and let go of here.
            unsafe {
                let e = CGEventCreateMouseEvent(null_mut(), ty, NSPoint { x, y }, 0);
                if !e.is_null() {
                    CGEventSetIntegerValueField(e, USER_DATA, RELEASE_MARK);
                    CGEventPost(HID_EVENT_TAP, e);
                    CFRelease(e as *const c_void);
                }
            }
        }
    }

    /// Has the drag still held here end on `cover`, shown around `at`, and
    /// takes the cover away then ([`Cover`]). Until the button-up it goes after
    /// a cursor put elsewhere meanwhile: the drop is not to go to what is there.
    fn end_on(cover: Window, mut at: (f64, f64)) {
        on_main_after(COVER_POLL, move || {
            // SAFETY: on the main thread; the cover is made by `open_window`
            // and used by nothing after it is closed.
            unsafe {
                let view = msg!(Id; cover.id(), c"contentView");
                let now = cursor();
                if !around(at, COVER).holds(now) && covered(view, Cover::follows) == Some(true) {
                    let to = around(now, COVER);
                    msg!((); cover.id(), c"setFrameOrigin:",
                        NSPoint { x: to.x, y: to.y } => NSPoint);
                    at = now;
                }
                match covered(view, |c| (c.next(), c.ended)) {
                    Some((CoverStep::Wait, _)) => {}
                    Some((CoverStep::Release, _)) => post_release(),
                    Some((CoverStep::Close, ended)) => {
                        log!(
                            "the drag that crossed ended on the cover window{}",
                            if ended { "" } else { ", which did not see it" }
                        );
                        COVERED.with(|c| c.take());
                        close_window(cover.id());
                        return;
                    }
                    // A later one took over.
                    None => {
                        close_window(cover.id());
                        return;
                    }
                }
            }
            end_on(cover, at);
        });
    }

    /// A window, to hand to the main thread.
    struct Window(Id);
    // SAFETY: only touched on the main thread, where it was made.
    unsafe impl Send for Window {}

    impl Window {
        /// The window; a method, so a closure takes the whole `Window` (which
        /// is `Send`) and not only the pointer inside.
        fn id(&self) -> Id {
            self.0
        }
    }

    /// The strips of one start, made and changed on the main thread.
    struct Strips {
        edges: Vec<Edge>,
        shared: Arc<Shared>,
        /// Where each is, and its window.
        windows: Windows<(CocoaRect, Window)>,
        look: Mutex<Look>,
        rest: Mutex<Rest>,
        /// The change count of the dragging pasteboard before the button went
        /// down: another one since then is that of a drag going on.
        dragged: AtomicIsize,
        /// On a client (see [`MacDragSource::holding`]).
        hold: bool,
    }

    impl Strips {
        fn look(&self) -> MutexGuard<'_, Look> {
            self.look.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// A drag may begin: the mouse is looked at from now on until none
        /// does. Not at once, for the press to reach the window it is on.
        /// Called with locks of the caller's held.
        fn stir(self: &Arc<Strips>) {
            let at = pointer();
            if self.look().stir(at, Instant::now()) {
                let strips = self.clone();
                on_main_after(POLL, move || strips.look_now());
            }
        }

        /// A press at `at` came to a strip and goes on to what is below; on
        /// the main thread.
        fn let_by(&self, at: (f64, f64)) {
            if self.look().let_by(at) {
                self.take(false);
            }
            // The drag it came after is over, its end was not seen yet.
            if self.shared.watch().over {
                left(&self.shared);
            }
        }

        /// Looks at the mouse and has the strips take it or not; on the main
        /// thread.
        fn look_now(self: &Arc<Strips>) {
            if self.windows.stopped() {
                return;
            }
            // Asked before `look` is locked, as `stir` locks it last.
            let here = self.hold && !self.shared.on_files.away();
            // SAFETY: a plain query.
            let down = unsafe { msg!(usize; class(c"NSEvent"), c"pressedMouseButtons") } != 0;
            let held = self.hold && self.shared.on_files.near();
            // A press on its way to what is below must find no strip there.
            if PASSED.with(|p| p.borrow().0.step != Step::Idle) {
                self.let_by(pointer());
            }
            let (was, pressed) = {
                let look = self.look();
                (look.taking, look.pressed)
            };
            if (down || held) && !pressed {
                self.place();
            }
            let sight = Sight {
                down,
                at: pointer(),
                held,
                drag: self.shared.watch().declines(self.hold),
                here,
            };
            let (taking, next) = {
                let mut look = self.look();
                let taking = look.look(sight, Instant::now());
                (taking, look.going.then(|| look.next_in(down)))
            };
            if taking != was {
                self.take(taking);
                // One that ended on a strip without a word to it.
                if !taking && self.shared.watch().over {
                    left(&self.shared);
                }
            }
            if pressed && !(down || held) {
                self.no_drag();
            }
            self.look_again(taking && down);
            if let Some(next) = next {
                let strips = self.clone();
                on_main_after(next, move || strips.look_now());
            }
        }

        /// No button is down: what the dragging pasteboard holds is of a drag
        /// before; on the main thread.
        fn no_drag(&self) {
            // SAFETY: on the main thread.
            let n = unsafe { drag_board(|pb| msg!(isize; pb, c"changeCount")) };
            self.dragged.store(n.unwrap_or(0), Ordering::Relaxed);
        }

        /// Has macOS look again what is below a file drag that is at rest on a
        /// strip which was not told of it ([`Rest`]). `dragging`: a button is
        /// down that may drag. On the main thread, as the strips are told.
        fn look_again(&self, dragging: bool) {
            // SAFETY: on the main thread.
            let at = unsafe { cursor() };
            let unseen = dragging
                && !self.shared.watch().over
                && self.windows.with(|w| w.iter().any(|(r, _)| r.touches(at)));
            let asks = {
                let mut rest = self.rest.lock().unwrap_or_else(|e| e.into_inner());
                rest.asks(unseen.then_some(at), Instant::now())
            };
            if !asks {
                return;
            }
            // SAFETY: on the main thread.
            let files = unsafe {
                drag_board(|pb| {
                    msg!(isize; pb, c"changeCount") != self.dragged.load(Ordering::Relaxed)
                        && has_files(pb)
                })
            };
            if files == Some(true) {
                // SAFETY: on the main thread.
                unsafe { post_still(at) };
            }
        }

        /// Has the strips take the mouse or let it through; on the main
        /// thread.
        fn take(&self, on: bool) {
            self.windows.with(|w| {
                for (_, w) in w {
                    // SAFETY: on the main thread; made by `open_window`.
                    unsafe { take_mouse(w.id(), on) };
                }
            });
        }

        /// Puts the windows where the edges are now, letting the mouse through,
        /// unless they are there already; on the main thread.
        fn place(&self) {
            let wanted = strips_on(&self.edges, &monitors(), main_height());
            let there = self.windows.with(|made| {
                made.iter()
                    .map(|(r, _)| *r)
                    .eq(wanted.iter().map(|(_, _, r)| *r))
            });
            if there {
                return;
            }
            self.close();
            for (side, s, frame) in wanted {
                // SAFETY: on the main thread.
                match unsafe { open_window(frame, Some(&self.shared), STATUS_LEVEL) } {
                    Ok(w) => {
                        // SAFETY: on the main thread; made above.
                        unsafe {
                            take_mouse(w, false);
                            show_window(w);
                        }
                        log!(
                            "file drags watched at the {side:?} edge of ({}, {})-({}, {})",
                            s.left,
                            s.top,
                            s.right,
                            s.bottom
                        );
                        self.windows.add((frame, Window(w)));
                    }
                    Err(e) => log!("file drags not watched at the {side:?} edge: {e}"),
                }
            }
        }

        /// Takes the windows away; on the main thread.
        fn close(&self) {
            for (_, w) in self.windows.take() {
                // SAFETY: on the main thread; made by `open_window`.
                unsafe { close_window(w.id()) };
            }
        }
    }

    /// The macOS drag source: a strip window along each edge while started.
    pub struct MacDragSource {
        /// Those of the last start, until it is stopped.
        strips: Option<Arc<Strips>>,
        /// A crossed drag ends by itself (see [`MacDragSource::holding`]).
        hold: bool,
    }

    impl MacDragSource {
        pub fn new(log: Log) -> MacDragSource {
            *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(log);
            MacDragSource {
                strips: None,
                hold: false,
            }
        }

        /// For a client, where the button-up after a crossing is put in on
        /// this computer over the strip, which declines it: `end_drag`
        /// posts no button-up of its own.
        pub fn holding(log: Log) -> MacDragSource {
            let mut s = MacDragSource::new(log);
            s.hold = true;
            s
        }

        /// The active displays in the order [`Edge::server_monitor`] numbers
        /// them, as the strips are placed on them.
        pub fn monitors() -> Vec<Rect> {
            monitors()
        }
    }

    impl DragSource for MacDragSource {
        fn start(&mut self, edges: Vec<Edge>, on_files: OnFiles) -> Result<(), String> {
            self.stop();
            if strips_on(&edges, &monitors(), main_height()).is_empty() {
                if edges.is_empty() {
                    return Err("no edge leads to a client".into());
                }
                log!("no monitor on the edges that lead to a client now");
            }
            let strips = Arc::new(Strips {
                edges,
                shared: Arc::new(Shared {
                    on_files,
                    watch: Mutex::new(Watch::default()),
                    strips: OnceLock::new(),
                }),
                windows: Windows::default(),
                look: Mutex::default(),
                rest: Mutex::default(),
                dragged: AtomicIsize::new(0),
                hold: self.hold,
            });
            let _ = strips.shared.strips.set(Arc::downgrade(&strips));
            self.strips = Some(strips.clone());
            // What is told is kept by what the source reports into, which
            // the strips hold on to.
            let stirred = Arc::downgrade(&strips);
            let told = strips.shared.on_files.on_stir(Arc::new(move || {
                if let Some(strips) = stirred.upgrade() {
                    strips.stir();
                }
            }));
            let (made_tx, made) = mpsc::channel();
            on_main(move || {
                if !strips.windows.stopped() {
                    strips.no_drag();
                    strips.place();
                    if told {
                        // One may be going on already.
                        strips.stir();
                    } else {
                        strips.take(true);
                    }
                }
                let _ = made_tx.send(());
            });
            // The windows come once the main thread runs its event loop;
            // say so when it does not.
            let _ = thread::Builder::new()
                .name("drag-main-check".into())
                .spawn(move || {
                    if made.recv_timeout(MAIN_WAIT).is_err() {
                        log!(
                            "file drags: the main thread runs no AppKit event loop yet, \
                             no drop target at the edge"
                        );
                    }
                });
            Ok(())
        }

        fn crossed(&mut self) {
            if let Some(s) = &self.strips {
                s.shared.watch().crossed();
            }
        }

        fn end_drag(&mut self) {
            if self.hold {
                return;
            }
            on_main(|| {
                // SAFETY: on the main thread.
                let at = unsafe { cursor() };
                // SAFETY: as above.
                let cover = match unsafe { open_window(around(at, COVER), None, COVER_LEVEL) } {
                    Ok(w) => Window(w),
                    Err(e) => {
                        log!("the drag that crossed is not ended here: {e}");
                        return;
                    }
                };
                // SAFETY: on the main thread; made above.
                unsafe {
                    let view = msg!(Id; cover.id(), c"contentView");
                    COVERED.with(|c| *c.borrow_mut() = Some((view, Cover::default())));
                    show_window(cover.id());
                }
                end_on(cover, at);
            });
        }

        fn stop(&mut self) {
            let Some(strips) = self.strips.take() else {
                return;
            };
            strips.windows.stop();
            // Taken in the job: the one making them may not have run yet.
            on_main(move || strips.close());
        }
    }

    impl Drop for MacDragSource {
        fn drop(&mut self) {
            self.stop();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_view_class_takes_the_drag_messages() {
            // SAFETY: runtime queries; no window is made.
            unsafe {
                let cls = view_class();
                assert!(!cls.is_null());
                for name in [
                    c"draggingEntered:",
                    c"draggingUpdated:",
                    c"draggingExited:",
                    c"draggingEnded:",
                    c"prepareForDragOperation:",
                    c"performDragOperation:",
                ] {
                    let yes = msg!(u8; cls, c"instancesRespondToSelector:", sel(name) => Sel);
                    assert_ne!(yes, 0, "{name:?}");
                }
            }
        }

        #[test]
        fn the_monitor_list_is_read() {
            // A runner may have no display; the call must not fail either way.
            let list = monitors();
            assert!(list.iter().all(|r| r.width() > 0 && r.height() > 0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: f64 = 1080.0;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    fn cocoa(x: f64, y: f64, w: f64, h: f64) -> CocoaRect {
        CocoaRect { x, y, w, h }
    }

    #[test]
    fn the_cover_stays_until_the_crossed_drag_ended_on_it() {
        let step = |c: &mut Cover, n: u32| (0..n).map(|_| c.next()).collect::<Vec<_>>();
        let mut c = Cover::default();
        assert!(
            step(&mut c, COVER_SETTLE - 1)
                .iter()
                .all(|s| *s == CoverStep::Wait)
        );
        assert_eq!(c.next(), CoverStep::Release);
        // macOS is late: however long, the cover stays, and nothing more is
        // posted that would wait there.
        assert!(step(&mut c, 80).iter().all(|s| *s == CoverStep::Wait));
        c.left();
        assert_eq!(c.next(), CoverStep::Close);

        // It goes after the cursor, and settles again: not without end, and
        // not once the button-up was posted.
        let mut c = Cover::default();
        for _ in 0..COVER_MOVES {
            step(&mut c, COVER_SETTLE - 1);
            assert!(c.follows());
        }
        step(&mut c, COVER_SETTLE - 1);
        assert!(!c.follows());
        assert_eq!(c.next(), CoverStep::Release);
        let mut c = Cover::default();
        step(&mut c, COVER_SETTLE);
        assert!(!c.follows());

        // One that left it before the button-up did not end; and one never
        // seen does not keep the cover there.
        let mut c = Cover::default();
        c.left();
        let steps = step(&mut c, COVER_SETTLE + COVER_TICKS + 1);
        assert_eq!(steps.last(), Some(&CoverStep::Close));
        assert_eq!(
            steps.iter().filter(|s| **s == CoverStep::Release).count(),
            1
        );
        assert_eq!(steps.iter().filter(|s| **s == CoverStep::Close).count(), 1);
    }

    #[test]
    fn a_button_up_after_a_press_that_goes_on_has_a_move_go_in_first() {
        let (a, b) = ((1919.0, 5.0), (1823.0, 5.0));
        let mut p = Pressed::default();
        // No strip had this press: what is below had every move of it.
        assert!(!p.move_first(0, true, a) && !p.move_first(0, false, b));
        // The strip hears of the press after it was let by.
        assert!(!p.move_first(0, true, a));
        GOES_ON.store(true, Ordering::Relaxed);
        assert!(p.move_first(0, false, b));
        // Once, and a click is none, nor the button-up of another button.
        assert!(!p.move_first(0, false, b));
        assert!(!p.move_first(1, true, a));
        GOES_ON.store(true, Ordering::Relaxed);
        assert!(!p.move_first(0, false, b) && !p.move_first(1, false, a));
        // Forgotten at the next press.
        assert!(!p.move_first(0, true, a) && !p.move_first(0, false, b));
    }

    #[test]
    fn a_button_up_posted_after_its_press_was_has_a_move_go_in_first() {
        let (a, b, now) = ((1919.0, 5.0), (1823.0, 5.0), Instant::now());
        let mut p = Passed::default();
        // The press is posted once the strip has the button no more.
        assert!(p.goes(0, true, now) && p.wait() && p.due() == Some(0) && p.freed());
        assert!(!p.move_first(0, true, a));
        // Then its button-up comes to the strip, and is posted by itself.
        assert!(p.goes(0, false, now) && p.wait() && p.due().is_none());
        assert!(p.move_first(0, false, b));
        // A click has none.
        assert!(p.goes(0, true, now) && !p.move_first(0, true, a));
        assert!(p.goes(0, false, now) && !p.move_first(0, false, a));
    }

    #[test]
    fn a_drag_that_was_over_on_the_strip_goes_on_with_a_move() {
        let (a, b) = ((1919.0, 735.0), (1819.0, 735.0));
        let mut p = None;
        // A click: none.
        assert!(!dragged(&mut p, 0, true, a) && !dragged(&mut p, 0, false, a));
        // Pressed at one place and let go of at another.
        assert!(!dragged(&mut p, 0, true, a) && dragged(&mut p, 0, false, b));
        // The next click starts anew.
        assert!(!dragged(&mut p, 0, true, b) && !dragged(&mut p, 0, false, b));
        // The button-up alone, its press never seen.
        assert!(!dragged(&mut p, 0, false, a));
        // Another button's.
        assert!(!dragged(&mut p, 1, true, a) && !dragged(&mut p, 0, false, b));
        assert!(dragged(&mut p, 1, false, b));
    }

    #[test]
    fn the_strip_lies_along_each_side_of_the_main_display() {
        let s = rect(0, 0, 1920, 1080);
        let r = |side| strip(side, s, MAIN, 1.0);
        assert_eq!(r(Side::Left), cocoa(0.0, 0.0, 1.0, 1080.0));
        assert_eq!(r(Side::Right), cocoa(1919.0, 0.0, 1.0, 1080.0));
        // The top in global coordinates is the high end of Cocoa's y.
        assert_eq!(r(Side::Top), cocoa(0.0, 1079.0, 1920.0, 1.0));
        assert_eq!(r(Side::Bottom), cocoa(0.0, 0.0, 1920.0, 1.0));
    }

    #[test]
    fn a_display_above_the_main_one_is_flipped() {
        // Top left at (1920, -1024): above the main display's top, so its
        // Cocoa y starts where the main one ends.
        let s = rect(1920, -1024, 3200, 0);
        assert_eq!(
            strip(Side::Right, s, MAIN, 1.0),
            cocoa(3199.0, 1080.0, 1.0, 1024.0)
        );
        assert_eq!(
            strip(Side::Top, s, MAIN, 1.0),
            cocoa(1920.0, 2103.0, 1280.0, 1.0)
        );
    }

    #[test]
    fn a_display_below_the_main_one_has_a_negative_cocoa_y() {
        let s = rect(0, 1080, 1920, 2160);
        assert_eq!(
            strip(Side::Bottom, s, MAIN, 2.0),
            cocoa(0.0, -1080.0, 1920.0, 2.0)
        );
    }

    #[test]
    fn the_cover_is_centred_on_the_cursor() {
        assert_eq!(around((100.0, 50.0), 64.0), cocoa(68.0, 18.0, 64.0, 64.0));
        let cover = around((960.0, 540.0), 40.0);
        assert!(cover.holds((960.0, 540.0)) && cover.holds((979.0, 521.0)));
        // Put back at the edge meanwhile.
        assert!(!cover.holds((1919.0, 540.0)) && !cover.holds((960.0, 560.0)));
    }

    #[test]
    fn a_numbered_monitor_gives_that_monitor_only() {
        let monitors = [rect(0, 0, 1920, 1080), rect(1920, 0, 3840, 1080)];
        let edge = |i| Edge {
            side: Side::Right,
            server_monitor: Some(i),
        };
        assert_eq!(edge_screens(edge(0), &monitors), vec![monitors[0]]);
        assert_eq!(edge_screens(edge(1), &monitors), vec![monitors[1]]);
        assert!(edge_screens(edge(2), &monitors).is_empty());
    }

    #[test]
    fn the_desktop_border_takes_each_monitor_reaching_it() {
        // Two side by side, the right one shorter: both reach the top, only
        // the right one the right border, only the left one the bottom.
        let monitors = [rect(0, 0, 1920, 1080), rect(1920, 0, 3200, 1024)];
        let edge = |side| Edge {
            side,
            server_monitor: None,
        };
        assert_eq!(
            edge_screens(edge(Side::Right), &monitors),
            vec![monitors[1]]
        );
        assert_eq!(edge_screens(edge(Side::Left), &monitors), vec![monitors[0]]);
        assert_eq!(edge_screens(edge(Side::Top), &monitors), monitors.to_vec());
        assert_eq!(
            edge_screens(edge(Side::Bottom), &monitors),
            vec![monitors[0]]
        );
        assert!(edge_screens(edge(Side::Top), &[]).is_empty());
    }

    #[test]
    fn the_strips_go_where_the_edges_are_once_the_monitors_changed() {
        let edges = [Edge {
            side: Side::Right,
            server_monitor: None,
        }];
        let at = |monitors: &[Rect]| -> Vec<CocoaRect> {
            let strips = strips_on(&edges, monitors, MAIN);
            strips.into_iter().map(|(_, _, r)| r).collect()
        };
        let main = rect(0, 0, 1920, 1080);
        let second = rect(1920, 0, 3200, 1080);
        assert_eq!(at(&[main]), [cocoa(1919.0, 0.0, 1.0, 1080.0)]);
        assert_eq!(at(&[main, second]), [cocoa(3199.0, 0.0, 1.0, 1080.0)]);
        // None for the while without any, and there again after.
        assert!(at(&[]).is_empty());
        assert_eq!(at(&[main]), [cocoa(1919.0, 0.0, 1.0, 1080.0)]);
    }

    #[test]
    fn the_strips_take_the_mouse_only_once_it_moves_with_a_button_down() {
        let at = Instant::now();
        let ms = |n| at + Duration::from_millis(n);
        let up = |x| Sight {
            at: (x, 500.0),
            ..Sight::default()
        };
        let down = |x| Sight {
            down: true,
            ..up(x)
        };
        let mut l = Look::default();
        assert!(l.stir((900.0, 500.0), at));
        assert!(
            !l.stir((900.0, 500.0), ms(10)),
            "one look is to come already"
        );
        // Thrown at the edge, and at rest there by the first look.
        assert!(l.look(down(1919.0), ms(50)) && l.going);
        assert_eq!(l.next_in(true), POLL_DOWN);
        assert!(l.look(down(1919.0), ms(4000)) && l.going);
        assert!(l.look(down(900.0), ms(4010)), "until it is let go");
        assert!(!l.look(up(900.0), ms(4020)), "not for the next click");
        assert!(!l.going);
        // Clicks, long and short and one after the other, by a hand that is
        // not quite still, and none for a while after them: no more looks.
        assert!(l.stir((1917.0, 500.0), ms(5000)));
        for t in 5..100 {
            assert!(!l.look(down(1917.0 + (t % 3) as f64), ms(5000 + 10 * t)));
        }
        assert!(!l.look(up(1919.0), ms(5995)));
        assert_eq!(l.next_in(false), POLL);
        assert!(!l.stir((1919.0, 500.0), ms(6010)));
        assert!(!l.look(down(1919.0), ms(6020)));
        assert!(!l.look(up(1919.0), ms(6060)) && l.going && !l.pressed);
        assert!(!l.look(up(1919.0), ms(7100)) && !l.going);
        // On a client no press is told of: from where it was before.
        let mut l = Look::default();
        assert!(!l.look(up(1919.0), at));
        assert!(!l.look(down(1919.0), ms(50)));
        assert!(l.look(down(1900.0), ms(60)));
    }

    #[test]
    fn macos_is_to_look_again_for_a_while_at_a_drag_at_rest_on_a_strip() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let at = |y| Some((1919.0, y));
        let mut r = Rest::default();
        // Not while it moves along the strip, nor elsewhere.
        for t in 0..100 {
            assert!(!r.asks(at(t as f64), ms(10 * t)));
            assert!(!Rest::default().asks(None, ms(10 * t)));
        }
        // At rest, looked at every 10 ms: so many times, and no more.
        let asked = |r: &mut Rest, from: u64| -> Vec<u64> {
            (0..500)
                .map(|t| 10 * t)
                .filter(|t| r.asks(at(99.0), ms(from + t)))
                .collect()
        };
        let all: Vec<u64> = (1..=12).map(|n| 100 * n).collect();
        let mut r = Rest::default();
        assert_eq!(asked(&mut r, 1000), all);
        // Told of the drag, or the button up; then once more at rest there.
        assert!(!r.asks(None, ms(6000)));
        assert_eq!(asked(&mut r, 7000), all);
        // A look that comes late asks once, and the next is no sooner for it.
        let mut r = Rest::default();
        assert!(!r.asks(at(1.0), ms(0)) && r.asks(at(1.0), ms(450)));
        assert!(!r.asks(at(1.0), ms(540)) && r.asks(at(1.0), ms(550)));
    }

    #[test]
    fn a_strip_is_touched_at_its_border_too() {
        let right = cocoa(1919.0, 0.0, 1.0, 1080.0);
        // The last pixel, as macOS tells of it, and the first row.
        assert!(right.touches((1919.0, 1080.0)) && !right.holds((1919.0, 500.0)));
        assert!(right.touches((1919.99, 0.5)) && !right.touches((1918.9, 500.0)));
    }

    #[test]
    fn the_strips_wait_to_decline_the_drop_of_a_file_drag() {
        let at = Instant::now();
        let ms = |n| at + Duration::from_millis(n);
        let held = Sight {
            down: true,
            drag: true,
            ..Sight::default()
        };
        let dropped = Sight {
            down: false,
            ..held
        };
        let mut l = Look::default();
        l.stir((9.0, 0.0), at);
        assert!(l.look(held, ms(50)));
        assert!(l.look(dropped, ms(100)) && l.going);
        assert!(l.look(dropped, ms(500)));
        assert!(!l.look(dropped, ms(600)));
        // One that crossed before does not have them take it without a button.
        assert!(!l.look(dropped, ms(650)));
    }

    #[test]
    fn a_second_button_on_a_strip_does_not_go_on_during_a_drag() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let (left, right, both) = (1, 2, 3);
        let mut p = Passed::default();
        assert!(!p.drags(1, right, ms(0)), "nothing else held");
        assert!(!p.drags(1, 0, ms(0)), "up again already");
        assert!(p.drags(1, both, ms(0)), "the left one came with a drag");
        assert!(p.drags(0, both, ms(0)), "or the right one");
        assert!(!p.goes(1, false, ms(0)), "nor does its button-up");
        // Both pressed on the strip: the second goes where the first went.
        assert!(!p.drags(0, left, ms(0)) && p.goes(0, true, ms(0)));
        assert!(!p.drags(1, both, ms(100)));
        // The button-up of the first did not come here: a later drag.
        assert!(p.drags(1, both, ms(1500)));
    }

    #[test]
    fn a_click_that_came_to_a_strip_goes_on_to_what_is_below() {
        let at = Instant::now();
        let ms = |n| at + Duration::from_millis(n);
        let down = |x| Sight {
            down: true,
            at: (x, 500.0),
            ..Sight::default()
        };
        let mut l = Look::default();
        l.stir((900.0, 500.0), at);
        assert!(l.look(down(1919.0), ms(50)));
        // Let go and pressed again between two looks: neither was seen.
        assert!(l.let_by((1919.0, 500.0)));
        assert!(!l.look(down(1919.0), ms(60)), "the click is not a drag");
        assert!(l.look(down(1900.0), ms(70)), "until it moves");
        // Nothing to tell strips that let the mouse through already.
        let mut l = Look::default();
        l.stir((1919.0, 500.0), at);
        assert!(!l.let_by((1919.0, 500.0)));

        let mut p = Passed::default();
        assert!(!p.goes(0, false, at), "the button-up of a drag");
        assert!(p.goes(0, true, at) && p.goes(1, true, at));
        assert!(p.goes(0, false, at) && !p.goes(0, false, at));
        assert!(p.goes(1, false, at));
        // A click whose button is up already goes on whole.
        let mut p = Passed::default();
        assert!(p.goes(0, true, at) && p.wait() && p.goes(0, false, at) && !p.wait());
        assert_eq!(p.due(), None);
        assert!(!p.freed());
        // One still held is taken from the strip before.
        assert!(p.goes(0, true, at) && p.wait());
        assert_eq!(p.due(), Some(0));
        assert!(!p.wait(), "what comes meanwhile goes with it");
        assert!(p.freed() && !p.freed());
        // Its button-up comes to the strip after all: nothing to take.
        assert!(p.goes(0, false, at) && p.wait());
        assert_eq!(p.due(), None);
        // One whose button-up went to what is below by itself is not the
        // button to take from the strip later.
        let mut p = Passed::default();
        assert!(p.goes(1, true, at) && p.wait());
        assert_eq!(p.due(), Some(1));
        assert!(p.freed());
        assert!(p.goes(0, true, at) && p.wait() && p.goes(0, false, at));
        assert_eq!((p.due(), p.held), (None, None));
        assert!(p.goes(0, true, at) && p.wait());
        assert_eq!((p.due(), p.held), (Some(0), Some(0)));
        // A press that comes to the strip again is tried again, held or not,
        // and its button-up with it, but not without end.
        let mut p = Passed::default();
        assert!(p.goes(0, true, at) && p.wait() && p.due().is_some() && p.freed());
        assert!(p.again(0, true) && p.wait());
        assert!(
            p.goes(0, false, at) && !p.wait(),
            "let go before the next try"
        );
        assert_eq!(p.due(), None);
        for _ in 1..TRIES {
            assert!(p.again(0, true) && p.wait() && p.again(0, false));
            assert_eq!(p.due(), None);
        }
        assert!(!p.again(0, true) && !p.again(0, false));
        assert!(
            p.goes(0, true, at) && p.again(0, true),
            "the next has its own"
        );
        // One that comes again and again ends; clicks of a hand never do.
        let mut p = Passed::default();
        let n = (0..100).filter(|_| p.goes(0, true, ms(500))).count();
        assert_eq!(n, PASSES as usize);
        assert!(
            !p.goes(0, false, ms(510)),
            "nor the button-up of one that did not"
        );
        for t in 2..50 {
            assert!(p.goes(0, true, ms(1000 * t)) && p.goes(0, false, ms(1000 * t + 80)));
            assert!(p.goes(0, true, ms(1000 * t + 200)) && p.goes(0, false, ms(1000 * t + 280)));
        }
        assert_eq!(
            [1, 2, 3, 4, 5, 6, 25, 26, 27].map(button_event),
            [
                Some(true),
                Some(false),
                Some(true),
                Some(false),
                None,
                None,
                Some(true),
                Some(false),
                None
            ]
        );
    }

    #[test]
    fn a_client_looks_at_the_mouse_while_the_cursor_is_there() {
        let at = Instant::now();
        let here = Sight {
            here: true,
            ..Sight::default()
        };
        let mut l = Look::default();
        assert!(l.stir((0.0, 0.0), at));
        let late = at + Duration::from_secs(60);
        assert!(!l.look(here, late) && l.going);
        assert!(!l.look(Sight::default(), late) && !l.going);
        assert!(l.stir((0.0, 0.0), late), "the cursor came back");
        // The server holds a button near the border, the press on its way.
        let held = Sight { held: true, ..here };
        assert!(!l.look(held, late), "not under the press");
        assert!(l.look(held, late));
        assert!(!l.look(here, late));
    }

    #[test]
    fn a_drag_that_leaves_without_crossing_is_reported_gone_once() {
        let mut w = Watch::default();
        w.entered();
        let g = w.left();
        assert!(w.settle(g));
        assert!(!w.settle(g));
    }

    #[test]
    fn a_drag_that_crossed_is_not_reported_gone() {
        // The capture moves the cursor away first (the strip sees the drag
        // leave), the crossing is known a moment later.
        let mut w = Watch::default();
        w.entered();
        let g = w.left();
        w.crossed();
        assert!(!w.settle(g));
        // Known before the strip saw it leave.
        let mut w = Watch::default();
        w.entered();
        w.crossed();
        let g = w.left();
        assert!(!w.settle(g));
    }

    #[test]
    fn only_a_drag_that_crossed_from_a_client_is_waited_for() {
        let mut w = Watch::default();
        assert!(!w.declines(true));
        w.entered();
        assert!(
            !w.declines(true),
            "let go on the strip: the next click is near"
        );
        w.crossed();
        assert!(w.declines(true));
        assert!(!w.declines(false), "a server ends it on the cover");
        w.left();
        assert!(!w.declines(true));
    }

    #[test]
    fn a_drag_back_on_the_strip_is_not_reported_gone() {
        let mut w = Watch::default();
        w.entered();
        let g = w.left();
        w.entered();
        assert!(!w.settle(g));
        // The next drag after a crossing starts afresh.
        let mut w = Watch::default();
        w.entered();
        w.crossed();
        let _ = w.left();
        w.entered();
        let g = w.left();
        assert!(w.settle(g));
    }

    #[test]
    fn a_stop_closes_the_windows_whenever_they_are_made() {
        let make = |w: &Windows<u8>| {
            if !w.stopped() {
                w.add(1);
            }
        };
        // Stopped while the making waits for the main thread: it runs first.
        let w = Windows::default();
        make(&w);
        w.stop();
        assert_eq!(w.take(), [1]);
        // Stopped on the main thread, ahead of the making.
        let w = Windows::default();
        w.stop();
        assert!(w.take().is_empty());
        make(&w);
        assert!(w.take().is_empty(), "made after the stop");
    }
}
