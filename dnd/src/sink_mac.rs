//! macOS drag sink: starts a native drag of the received files at the
//! cursor, so the program under it gets them when the button goes up.
//!
//! `begin` puts a borderless, non-activating, almost transparent panel over
//! the display the cursor is on and returns once the window server finds it
//! under the cursor; the core then injects the drag's button-down
//! ([`DragSink::press_after_begin`]), which lands on the panel, and its view
//! starts an `NSDraggingSession` from that mouse-down, with one file URL
//! dragging item for each path (the drag image is the file's icon). The
//! panel then shrinks to a small square at the cursor and lets the pointer
//! through. The injected moves carry the drag; the injected button-up drops
//! it where the cursor is. Until AppKit says the session ended, what is
//! pressed next is taken for the drag and lost, wherever it is made, so the
//! core holds a click made right after the drop back until then
//! ([`DragSink::ending`]). `cancel` ends the drag without a drop: the source
//! allows no operation any more, the panel moves under the cursor (no
//! program gets the button-up there) and an Escape ends the session.
//!
//! A panel just ordered in is not there for the pointer until the main
//! thread is back in its event loop and the window server has taken it in
//! (tens of ms on macOS 26): a press posted before that goes to the window
//! below, so `begin` waits for it. The panel covers the display, not only
//! the cursor, as the cursor goes on moving meanwhile, and as the move that
//! brought the cursor onto this screen may not be in yet when `begin` runs:
//! the cursor is then still where it was before. While `begin` waits, the
//! panel goes over the display the cursor is on by then.
//!
//! A copy still coming in (`begin_streamed`) is dragged as file promises
//! (`NSFilePromiseProvider`), one per file, so the drop goes at once: the
//! program the files land in names a folder for each, and the file is
//! written there as it comes (see `promise_mac`), [`WRITERS`] at a time: the
//! program asks for all of them at once. A user who cancels the
//! last file of a drop still being written in Finder calls the copy off
//! (`stop_copies_with`). A copy with a folder in it is not promised: it
//! drops the old way, once all of it is in.
//!
//! A program that hangs as files are let go over it gets them once it goes
//! on, also when macOS ended the drag before, as one nothing took ([`HUNG`]):
//! what was promised is kept for it, and offered by its path once it is in.
//!
//! AppKit windows and drags live on the main thread and its event loop: the
//! work is sent there through the main dispatch queue, and the main thread
//! has to run `source_mac::pump_main` (or another AppKit event loop).
//!
//! The parts that need no macOS calls are outside `imp`, so their tests run
//! on every platform.

use std::collections::BTreeMap;
#[cfg(any(target_os = "macos", test))]
use std::sync::{Condvar, Mutex, MutexGuard};
#[cfg(any(target_os = "macos", test))]
use std::time::{Duration, Instant};

use clip::files::Entry;

/// The size of the window the drag starts from once the drag runs, and
/// before when the display the cursor is on is not known, in points.
const START_WINDOW: f64 = 32.0;
/// The size of the window put under the cursor on cancel, in points.
const COVER_WINDOW: f64 = 64.0;
/// The size of the drag image, in points.
const ICON: f64 = 32.0;

// NSDragOperation.
const DRAG_NONE: usize = 0;
const DRAG_COPY: usize = 1;
const DRAG_GENERIC: usize = 4;

/// A rectangle in Cocoa coordinates: origin at the bottom left, y upward.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CocoaRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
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

/// A rectangle in Quartz coordinates: origin at the top left of the main
/// display, y downward.
#[derive(Debug, Clone, Copy, PartialEq)]
struct QuartzRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

/// Quartz point `(x, y)` in Cocoa coordinates and back, the main display
/// being `main_h` points high.
fn flip_point((x, y): (f64, f64), main_h: f64) -> (f64, f64) {
    (x, main_h - y)
}

/// Quartz rectangle `r` in Cocoa coordinates, the main display being
/// `main_h` points high.
fn cocoa_rect(r: QuartzRect, main_h: f64) -> CocoaRect {
    CocoaRect {
        x: r.x,
        y: main_h - r.y - r.h,
        w: r.w,
        h: r.h,
    }
}

/// Where the window the drag starts from goes, in Cocoa coordinates: over
/// all of `display` (Quartz), the display the cursor is on, else a small
/// square centred on the cursor `at` (Cocoa).
fn start_area(display: Option<QuartzRect>, at: (f64, f64), main_h: f64) -> CocoaRect {
    match display {
        Some(d) if d.w > 0.0 && d.h > 0.0 => cocoa_rect(d, main_h),
        _ => around(at, START_WINDOW),
    }
}

/// What the drag offers the program under the cursor: a copy, or nothing
/// once it is cancelled (so the button-up that follows drops nothing).
fn operations(cancelled: bool) -> usize {
    if cancelled {
        DRAG_NONE
    } else {
        DRAG_COPY | DRAG_GENERIC
    }
}

/// A file a drag promises instead of a path: entry `index` of the copy,
/// `size` bytes, named `name`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Promise {
    index: usize,
    name: String,
    size: u64,
}

/// The files a drag of a copy of `entries` promises, one per entry. An
/// error for a copy with a folder in it: folders are not promised, so its
/// drop waits for the files and hands their paths over instead.
fn promises(entries: &[Entry]) -> Result<Vec<Promise>, String> {
    if entries.is_empty() {
        return Err("no files".into());
    }
    entries
        .iter()
        .enumerate()
        .map(|(index, e)| {
            if e.dir {
                return Err(format!("{} is a folder; folders are not promised", e.name));
            }
            crate::promise_mac::checked_name(&e.name)?;
            Ok(Promise {
                index,
                name: e.name.clone(),
                size: e.size,
            })
        })
        .collect()
}

/// Where a promised file of a drop is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fill {
    /// Not asked for yet.
    Waiting,
    Writing,
    /// Cancelled in Finder while written.
    Cancelled,
    /// Written, or failed.
    Ended,
}

/// The drop target asks for file `i`: true when it waited, and is written
/// now. A file is written once.
fn fill_asked(fills: &mut [Fill], i: usize) -> bool {
    match fills.get_mut(i) {
        Some(f @ Fill::Waiting) => {
            *f = Fill::Writing;
            true
        }
        _ => false,
    }
}

/// File `i` is written, or failed.
fn fill_ended(fills: &mut [Fill], i: usize) {
    if let Some(f @ Fill::Writing) = fills.get_mut(i) {
        *f = Fill::Ended;
    }
}

/// The user cancelled file `i` in Finder. True when that leaves no file of
/// the drop being written: nothing reads the copy any more, so it can stop.
/// Files not asked for yet do not keep it going. A cancel that comes after
/// the file ended changes nothing.
fn fill_cancelled(fills: &mut [Fill], i: usize) -> bool {
    match fills.get_mut(i) {
        Some(f @ Fill::Writing) => *f = Fill::Cancelled,
        _ => return false,
    }
    !fills.contains(&Fill::Writing)
}

#[cfg(target_os = "macos")]
pub use imp::{
    MacDragSink, carrying, drops_next, lands, move_goes_in, restart_with, see_move,
    stop_copies_with,
};

/// What the loop of a drag told of the mouse, for who waits for that. macOS
/// waits for the button-up without end when that comes before the loop saw the
/// mouse where it is: it takes the button-up for a move alone.
#[cfg(any(target_os = "macos", test))]
struct Moves {
    seen: Mutex<Seen>,
    told: Condvar,
}

#[cfg(any(target_os = "macos", test))]
struct Seen {
    /// The loop runs: a move from before goes to the window of the press.
    began: bool,
    /// How many moves it saw, and where the last one was.
    moves: u64,
    at: (f64, f64),
    /// When it saw that one.
    saw: Option<Instant>,
    /// When the first move it did not see yet went in.
    went_in: Option<Instant>,
    /// It saw one late ([`LATE`]) with the mouse over this window, and the
    /// mouse did not come anew to what is under it since ([`Moves::anew`]).
    late: Option<isize>,
    /// The mouse is over the drag's own window.
    over_own: bool,
    /// The wait for its button-up to go in is over ([`imp::see_move`]), and it
    /// was for a program slow to answer.
    let_go: Option<bool>,
    /// When that was.
    let_go_at: Option<Instant>,
    /// How many moves the loop had seen by then.
    by_then: u64,
}

/// From a move to the drag's loop seeing it, when the program under the mouse
/// may have been too slow to answer. macOS waits 250 ms for that one, then
/// tells it that the drag left and came again. A program that hears of this
/// while it still works on the first time forgets the drag: what is dropped
/// on it is lost, and the drag does not end.
#[cfg(any(target_os = "macos", test))]
const LATE: Duration = Duration::from_millis(200);

/// From the loop seeing the mouse to what is there having answered, or macOS
/// waiting for it no more.
#[cfg(any(target_os = "macos", test))]
const REST: Duration = Duration::from_millis(300);

/// From the button-up to the drag's end, when macOS waited for a program that
/// hangs: until it gave up (11 to 16 s on macOS 26), or the program went on
/// with the mouse elsewhere by then. It says both times that nothing took the
/// drop, and hands it to the program all the same once that goes on. A drop
/// that is refused ends the drag in less.
#[cfg(any(target_os = "macos", test))]
const HUNG: Duration = Duration::from_secs(1);

/// From the button-up until a drag that did not end is stuck: longer than
/// macOS waits for a program that hangs ([`HUNG`]).
#[cfg(any(target_os = "macos", test))]
const STUCK: Duration = Duration::from_secs(20);

/// Whether the mouse, last seen at `p`, is at `at`.
#[cfg(any(target_os = "macos", test))]
fn there(p: (f64, f64), at: (f64, f64)) -> bool {
    (p.0 - at.0).abs() < 1.0 && (p.1 - at.1).abs() < 1.0
}

/// Between two moves put in for the drag's own window to come under the mouse
/// or go from it: the window server is told of the window on its own way.
#[cfg(any(target_os = "macos", test))]
const MOVE_AGAIN: Duration = Duration::from_millis(50);

#[cfg(any(target_os = "macos", test))]
impl Moves {
    const fn new() -> Moves {
        Moves {
            seen: Mutex::new(Seen {
                began: false,
                moves: 0,
                at: (0.0, 0.0),
                saw: None,
                went_in: None,
                late: None,
                over_own: false,
                let_go: None,
                let_go_at: None,
                by_then: 0,
            }),
            told: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A drag is to come, whose loop does not run yet.
    fn next(&self) {
        let mut seen = self.lock();
        (seen.began, seen.went_in, seen.saw) = (false, None, None);
        (seen.late, seen.over_own, seen.let_go) = (None, false, None);
        seen.let_go_at = None;
    }

    fn began(&self) {
        let mut seen = self.lock();
        // What is under the mouse is told of the drag without a move too.
        (seen.began, seen.went_in) = (true, Some(Instant::now()));
        drop(seen);
        self.told.notify_all();
    }

    /// A move goes in, for the loop to see.
    fn goes_in(&self) {
        let mut seen = self.lock();
        if seen.began {
            seen.went_in.get_or_insert_with(Instant::now);
        }
    }

    /// The mouse came over the drag's own window, or left it.
    fn over_own(&self, over: bool) {
        let mut seen = self.lock();
        seen.over_own = over;
        // What was under the mouse until now is no other program's: as a drag
        // begins that takes the loop a while.
        if seen.went_in.is_some() {
            seen.went_in = Some(Instant::now());
        }
        drop(seen);
        self.told.notify_all();
    }

    /// The loop saw the mouse `at` there, where `under` tells the window.
    fn saw(&self, at: (f64, f64), under: impl FnOnce() -> isize) {
        let mut seen = self.lock();
        let after = seen.went_in.take().map(|t| t.elapsed());
        let late = after.is_some_and(|t| t >= LATE);
        if late || seen.late.is_some() {
            drop(seen);
            let window = under();
            seen = self.lock();
            // Another window is told of the drag from the start.
            if late || seen.late.is_some_and(|w| w != window) {
                seen.late = late.then_some(window);
            }
        }
        (seen.moves, seen.at, seen.saw) = (seen.moves + 1, at, Some(Instant::now()));
        self.told.notify_all();
    }

    /// The drag is over: who waits is to look again whether one goes on.
    fn over(&self) {
        drop(self.lock());
        self.told.notify_all();
    }

    /// Whether the mouse is at rest `at` there: the loop saw it there and no
    /// move after, and what is there answered so far, with the time to for that
    /// one. The button-up needs no more moves before it then: a program that
    /// hangs since would not answer them, and gets the files once it goes on.
    fn rests(&self, at: (f64, f64)) -> bool {
        let seen = self.lock();
        let answers = seen.began && seen.went_in.is_none() && seen.late.is_none() && !seen.over_own;
        answers && there(seen.at, at) && seen.saw.is_some_and(|t| t.elapsed() >= REST)
    }

    /// The button-up is to go in now. What is there was `slow` to answer: what
    /// comes after the button-up would change where the files go ([`Self::lands`]).
    fn lets_go(&self, slow: bool) {
        let mut seen = self.lock();
        (seen.let_go, seen.by_then) = (Some(slow), seen.moves);
        seen.let_go_at = Some(Instant::now());
    }

    /// The drag ends `now` with nothing that took its drop: whether that may
    /// still come, from a program that hangs ([`HUNG`]).
    fn taken_later(&self, now: Instant) -> bool {
        let at = self.lock().let_go_at;
        at.is_some_and(|t| now.saturating_duration_since(t) >= HUNG)
    }

    /// The drag goes on `now`: whether it was let go, and macOS may still wait
    /// for what it was let go over, rather than it being [`STUCK`].
    fn waited_for(&self, now: Instant) -> bool {
        let at = self.lock().let_go_at;
        at.is_some_and(|t| now.saturating_duration_since(t) < STUCK)
    }

    /// The loop saw no move since its button-up, which is one as well, though
    /// some were made for it: it has the button-up, and waits for what is there
    /// to answer. One that took the button-up for a move alone would see those.
    fn drops_there(&self) -> bool {
        let seen = self.lock();
        seen.let_go.is_some() && seen.moves <= seen.by_then + 1
    }

    /// The button-up of the drag did not go in yet.
    fn drops_next(&self) -> bool {
        self.lock().let_go.is_none()
    }

    /// Waits for the drag to be over, its button-up in, for up to `wait` while
    /// it is `going`. Not at all when what is there answered in time.
    fn lands(&self, wait: Duration, going: impl Fn() -> bool) {
        let slow = self.lock();
        if slow.let_go == Some(true) {
            drop(self.wait_while(slow, wait, &going, |_| true));
        }
    }

    /// Waits while `f` holds and the drag is `going`, for up to `wait`.
    fn wait_while<'a>(
        &self,
        seen: MutexGuard<'a, Seen>,
        wait: Duration,
        going: &impl Fn() -> bool,
        f: impl Fn(&Seen) -> bool,
    ) -> MutexGuard<'a, Seen> {
        self.told
            .wait_timeout_while(seen, wait, |s| f(s) && going())
            .unwrap_or_else(|e| e.into_inner())
            .0
    }

    /// Waits for the drag's loop to run, for up to `begins` while it is
    /// `going`, then has `put` move the mouse to `at` until the loop saw it
    /// there twice in a row, for up to `wait`: the user may have moved on, and
    /// the loop is told of the last move alone. It tells of a move before it
    /// looks what is there, so the second one says that it is done with that.
    /// False when it did not.
    fn after(
        &self,
        at: (f64, f64),
        put: impl Fn(),
        begins: Duration,
        wait: Duration,
        going: impl Fn() -> bool,
    ) -> bool {
        let mut seen = self.wait_while(self.lock(), begins, &going, |s| !s.began);
        let from = Instant::now();
        let mut was_there = false;
        while going() {
            let (before, left) = (seen.moves, wait.saturating_sub(from.elapsed()));
            if left.is_zero() {
                return false;
            }
            drop(seen);
            self.goes_in();
            put();
            seen = self.wait_while(self.lock(), left, &going, |s| s.moves == before);
            if seen.moves != before {
                if was_there && there(seen.at, at) {
                    return true;
                }
                was_there = there(seen.at, at);
            }
        }
        true
    }

    /// Has the mouse come anew to what is under it if the loop saw a move
    /// late ([`LATE`]), as often as that is late again, for up to `wait`:
    /// `cover` puts the drag's own window under it (true) or takes it away,
    /// `put` moves the mouse to where it is. A program that forgot the drag
    /// so gets it again, before the button goes up. The same when the mouse is
    /// still over that window from the press that began the drag, where the
    /// drop would be lost. How often that was; `None` when it was so to the
    /// end.
    fn anew(
        &self,
        put: impl Fn(),
        cover: impl Fn(bool),
        wait: Duration,
        going: impl Fn() -> bool,
    ) -> Option<u32> {
        let from = Instant::now();
        let left = || wait.saturating_sub(from.elapsed());
        let mut times = 0;
        let mut seen = self.lock();
        while (seen.late.is_some() || seen.over_own) && going() {
            let late = seen.late.take().is_some();
            for over in [true, false] {
                if over && !late {
                    continue;
                }
                drop(seen);
                cover(over);
                seen = self.lock();
                while seen.over_own != over && going() {
                    if left().is_zero() {
                        drop(seen);
                        // Not to be in the way of the drop.
                        cover(false);
                        return None;
                    }
                    drop(seen);
                    self.goes_in();
                    put();
                    seen = self.wait_while(self.lock(), MOVE_AGAIN, &going, |s| s.over_own != over);
                }
            }
            // The first move that is seen now is on what was under the
            // window, and the second one says that it was told.
            for _ in 0..2 {
                let before = seen.moves;
                drop(seen);
                self.goes_in();
                put();
                seen = self.wait_while(self.lock(), left(), &going, |s| s.moves == before);
            }
            times += 1;
            if left().is_zero() {
                return None;
            }
        }
        Some(times)
    }
}

/// Most files of a drop written at once. Each has two files open and a
/// thread, and macOS lets a program have 256 files open unless told
/// otherwise: with all of a few hundred written at once, those past that
/// failed. The files come one after the other, so more would only wait.
const WRITERS: usize = 8;

/// The files of a drop asked for and not written yet, for up to [`WRITERS`]
/// threads to write.
struct Queue<T> {
    waiting: BTreeMap<usize, T>,
    writers: usize,
}

impl<T> Default for Queue<T> {
    fn default() -> Queue<T> {
        Queue {
            waiting: BTreeMap::new(),
            writers: 0,
        }
    }
}

impl<T> Queue<T> {
    /// File `i` is to be written: true when that takes one more thread,
    /// which then calls [`Queue::next`] until there is none.
    fn add(&mut self, i: usize, file: T) -> bool {
        self.waiting.insert(i, file);
        let more = self.writers < WRITERS;
        self.writers += usize::from(more);
        more
    }

    /// The next file for a thread that is done with its last: the one that
    /// comes first in the copy. `None`: the thread is to end.
    fn next(&mut self) -> Option<(usize, T)> {
        let next = self.waiting.pop_first();
        self.writers -= usize::from(next.is_none());
        next
    }

    /// The thread [`Queue::add`] asked for could not be started: the files
    /// left with no thread to write them.
    fn no_writer(&mut self) -> BTreeMap<usize, T> {
        self.writers -= 1;
        if self.writers > 0 {
            return BTreeMap::new();
        }
        std::mem::take(&mut self.waiting)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::{Cell, RefCell};
    use std::ffi::{CStr, OsStr, c_char, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::ptr::null_mut;
    use std::sync::Arc;
    use std::sync::Once;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, MutexGuard, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        COVER_WINDOW, CocoaRect, Fill, ICON, Moves, Promise, QuartzRect, Queue, START_WINDOW,
        around, fill_asked, fill_cancelled, fill_ended, flip_point, operations, promises,
        start_area,
    };
    use crate::Log;
    use crate::sink::{CANCEL_WAIT, DragSink, KEPT_AFTER_DROP, Landing};
    use crate::stream::{Feed, State};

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

    /// CFRunLoopObserverContext.
    #[repr(C)]
    struct ObserverContext {
        version: isize,
        info: *mut c_void,
        retain: *const c_void,
        release: unsafe extern "C" fn(*const c_void),
        describe: *const c_void,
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
        fn objc_getProtocol(name: *const c_char) -> *mut c_void;
        fn class_addProtocol(class: Class, protocol: *mut c_void) -> u8;
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    // Linked for the classes used by name (NSWindow, NSDraggingItem, ...).
    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        static NSPasteboardTypeFileURL: Id;
        static NSPasteboardNameDrag: Id;
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {
        static NSCocoaErrorDomain: Id;
        static NSLocalizedDescriptionKey: Id;
    }

    // libclosure, in libSystem.
    unsafe extern "C" {
        fn _Block_copy(block: *const c_void) -> *mut c_void;
        fn _Block_release(block: *const c_void);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreateKeyboardEvent(source: *mut c_void, key: u16, down: bool) -> *mut c_void;
        fn CGEventPost(tap: u32, event: *mut c_void);
        fn CGEventCreate(source: *mut c_void) -> *mut c_void;
        fn CGEventGetLocation(event: *mut c_void) -> NSPoint;
        fn CGEventCreateMouseEvent(
            source: *mut c_void,
            ty: u32,
            at: NSPoint,
            button: u32,
        ) -> *mut c_void;
        fn CGEventSourceButtonState(state: i32, button: u32) -> u8;
        fn CGEventSourceKeyState(state: i32, key: u16) -> u8;
        fn CGMainDisplayID() -> u32;
        fn CGDisplayBounds(display: u32) -> NSRect;
        fn CGGetDisplaysWithPoint(
            point: NSPoint,
            max: u32,
            displays: *mut u32,
            count: *mut u32,
        ) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
        fn CFRunLoopGetCurrent() -> *const c_void;
        fn CFRunLoopCopyCurrentMode(run_loop: *const c_void) -> *const c_void;
        fn CFRunLoopStop(run_loop: *const c_void);
        fn CFRunLoopWakeUp(run_loop: *const c_void);
        fn CFRunLoopAddObserver(
            run_loop: *const c_void,
            observer: *const c_void,
            mode: *const c_void,
        );
        fn CFRunLoopObserverCreate(
            allocator: *const c_void,
            activities: usize,
            repeats: u8,
            order: isize,
            call: unsafe extern "C" fn(*const c_void, usize, *mut c_void),
            context: *const ObserverContext,
        ) -> *const c_void;
        fn CFRunLoopObserverInvalidate(observer: *const c_void);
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

    // NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel:
    // a press on the panel does not make Floe the active program.
    const BORDERLESS: usize = 0;
    const NONACTIVATING: usize = 1 << 7;
    const BUFFERED: usize = 2;
    /// NSPopUpMenuWindowLevel: above the other windows.
    const POPUP_LEVEL: isize = 101;
    // NSWindowCollectionBehavior: on every Space, beside full screen windows.
    const ALL_SPACES: usize = 1 << 0;
    const IGNORES_CYCLE: usize = 1 << 6;
    const FULL_SCREEN_AUXILIARY: usize = 1 << 8;
    /// NSApplicationActivationPolicyAccessory: no Dock icon, no menu bar.
    const ACCESSORY: isize = 1;
    /// NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical.
    const NO_NAP: u64 = 0x00EF_FFFF | 0xFF_0000_0000;
    /// kVK_Escape.
    const KEY_ESCAPE: u16 = 53;
    /// kCGSessionEventTap: past the tap of a server, which takes every key
    /// while the cursor is on a client, where the files may have gone on to.
    const SESSION_EVENT_TAP: u32 = 1;
    /// The class of the view the drag starts from.
    const VIEW_CLASS: &CStr = c"FloeDragSourceView";
    /// The class of the object promised files are asked from.
    const DELEGATE_CLASS: &CStr = c"FloeFilePromiseDelegate";
    /// How long after a drop its promised files can still be asked for: the
    /// program they land in asks right at the drop.
    const ASK_WAIT: Duration = Duration::from_secs(30);
    /// Most drags whose promised files can be asked for at once.
    const PROMISED_MAX: usize = 4;
    /// NSUTF8StringEncoding.
    const UTF8: usize = 4;
    /// NSUserCancelledError: the program the file was for shows no error.
    const USER_CANCELLED: isize = 3072;
    /// NSFileWriteUnknownError.
    const WRITE_UNKNOWN: isize = 512;
    /// The type of a promised file whose name says no other.
    const ANY_DATA: &str = "public.data";
    /// The mode CoreFoundation runs the thread's loop in while it waits for an
    /// answer of the pasteboard server, for up to 60 s.
    const PASTEBOARD_MODE: &CStr = c"__kCFPasteboardPrivateMode";
    // CFRunLoopActivity.
    const LOOP_ENTRY: usize = 1 << 0;
    const LOOP_BEFORE_WAITING: usize = 1 << 5;
    const LOOP_EXIT: usize = 1 << 7;
    /// The name of a promised file the drag does not know (any more).
    const UNKNOWN_NAME: &str = "file";
    /// How long `begin` waits for the main thread to start the drag when
    /// that thread has never run anything sent to it: no event loop runs
    /// there.
    const BEGIN_WAIT: Duration = Duration::from_secs(1);
    /// How long it waits when the main thread did run what was sent to it
    /// before: its loop runs, held up meanwhile by a call into the window
    /// server, which can take seconds to answer while a drag goes on.
    const BUSY_BEGIN_WAIT: Duration = Duration::from_secs(10);
    /// Longest `begin` waits for the window server to find the drag's window
    /// under the cursor, before it lets the press go anyway; within
    /// [`BEGIN_WAIT`].
    const SHOW_WAIT: Duration = Duration::from_millis(300);
    /// How long after macOS ended the drag of a program that hangs its files
    /// are offered by their paths ([`offer_paths`]), for one that went on just
    /// then to ask for what was promised first; and how long until it is looked
    /// again whether all of them are in.
    const OFFER_AFTER: Duration = Duration::from_millis(250);
    const OFFER_AGAIN: Duration = Duration::from_secs(1);
    /// How often it looks meanwhile.
    const SHOW_POLL: Duration = Duration::from_millis(2);
    /// How long the window the drag starts from waits for the press after
    /// `begin`, for one that never goes in, and after the button went up: over
    /// the whole display, it takes every click there until then. In between,
    /// with the press in and the button held, a busy Mac may hand it over much
    /// later: [`PRESS_WAIT_MAX`].
    const PRESS_WAIT: Duration = Duration::from_secs(2);
    /// A wait on the main thread that ends this much later than it was due
    /// found that thread held up: what came for it meanwhile, as the press,
    /// may still be queued behind the wait's end.
    const LATE: Duration = Duration::from_millis(250);
    /// How long after such a late end the press is looked for again, once
    /// the queued events had their turn.
    const PRESS_AGAIN: Duration = Duration::from_millis(200);
    /// The longest the window waits for the press in all, late ends
    /// included.
    const PRESS_WAIT_MAX: Duration = Duration::from_secs(10);
    /// How long after a drop or cancel the window goes even when the session
    /// did not say it ended.
    const CLEANUP_AFTER: Duration = Duration::from_secs(5);
    /// How often again, while what is under the cursor does not answer to the
    /// drop: macOS waits for it, and it gets the files once it goes on.
    const CLEANUPS_MOST: u32 = 6;
    /// How long after one try to end a session that goes on the next one is,
    /// and how many there are ([`end_last`]).
    const END_AGAIN: Duration = Duration::from_millis(150);
    const END_TRIES: u32 = 9;
    /// How long after a button-up, and how often, the mouse is moved for the
    /// loop to see it ([`move_until_over`]).
    const MOVE_AGAIN: Duration = Duration::from_millis(50);
    const MOVES_MOST: u32 = 80;
    /// How long until it is asked again whether Floe can start again.
    const RESTART_AGAIN: Duration = Duration::from_secs(1);
    /// kVK_CapsLock, which is down while it is on.
    const CAPS_LOCK: u16 = 57;
    const MOUSE_MOVED: u32 = 5;
    // CGEventType, kCGMouseButtonLeft, kCGEventSourceStateHIDSystemState.
    const LEFT_MOUSE_UP: u32 = 2;
    const LEFT_MOUSE_DRAGGED: u32 = 6;
    const LEFT_BUTTON: u32 = 0;
    const HID_STATE: i32 = 1;

    /// BOOL in a method type encoding.
    #[cfg(target_arch = "aarch64")]
    const BOOL_ENC: &CStr = c"B@:@";
    #[cfg(not(target_arch = "aarch64"))]
    const BOOL_ENC: &CStr = c"c@:@";

    /// Where the log lines go: set by the last sink made.
    static LOG: Mutex<Option<Log>> = Mutex::new(None);

    fn log(msg: impl AsRef<str>) {
        if let Some(log) = *lock(&LOG) {
            log(format_args!("{}", msg.as_ref()));
        }
    }

    fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What a drag carries.
    enum Items {
        /// Files that are at these paths by the drop.
        Paths(Vec<PathBuf>),
        /// Files of a copy still coming, promised: each is written where the
        /// drop lands as it comes.
        Promises(Arc<Feed>, Vec<Promise>),
    }

    /// The drag going on, on the main thread.
    struct Current {
        window: Id,
        view: Id,
        /// Where `window` is put while it waits for the press.
        area: CocoaRect,
        /// What to drag, until the press starts the session.
        waiting: Option<Items>,
        /// When the window goes if no press came on it ([`wait_for_press`]).
        press_by: Option<Instant>,
        cancelled: bool,
        /// Hung up on once it is over, for who called it off
        /// ([`DragSink::cancelling`]).
        refusals: Vec<mpsc::Sender<()>>,
        /// Set once it is called off, `begin` returned or not
        /// ([`DragSink::watch`]).
        off: Arc<AtomicBool>,
        /// Tells this drag from a later one for the delayed cleanup.
        generation: u64,
        /// Its session drags promised files (see [`PROMISED`]).
        promised: bool,
        /// Where to tell how it ended.
        landing: Option<Landing>,
        /// Let go of with the drag, once its session ended and its window
        /// is gone.
        _going: Going,
    }

    /// True from before a drag has its press until it is over.
    static CARRYING: AtomicBool = AtomicBool::new(false);

    /// True while files are dragged here. A button-up then has to follow a
    /// move with the button held: AppKit drops a drag that saw none where
    /// the cursor is by the time it looks, not where the button went up.
    pub fn carrying() -> bool {
        CARRYING.load(Ordering::Acquire)
    }

    static MOVES: Moves = Moves::new();
    /// Set while the button-up waits in [`see_move`].
    static LETTING_GO: AtomicBool = AtomicBool::new(false);

    /// Has the drag going on here see the mouse at `at`, in the coordinates of
    /// events, which `put` moves it to, before its button goes up: for up to
    /// `wait` once its loop runs ([`Moves::after`]). True at once when no files
    /// are dragged.
    pub fn see_move(at: (f64, f64), put: impl Fn(), wait: Duration) -> bool {
        // SAFETY: a plain query.
        let at = flip_point(at, unsafe { main_height() });
        if MOVES.rests(at) {
            MOVES.lets_go(false);
            return true;
        }
        LETTING_GO.store(true, Ordering::Release);
        let seen = MOVES.after(at, &put, PRESS_WAIT_MAX, wait, carrying);
        let anew = MOVES.anew(put, |over| cover(at, over), wait, carrying);
        MOVES.lets_go(!seen || anew != Some(0));
        match anew {
            Some(0) => {}
            Some(n) => log(format!(
                "file drag: what is under the cursor was slow to answer, or the drag's own window in front of it: came to it anew {n} time(s)"
            )),
            None => log("file drag: what is under the cursor does not answer"),
        }
        LETTING_GO.store(false, Ordering::Release);
        seen
    }

    /// The next button-up is the one that drops the files dragged here.
    pub fn drops_next() -> bool {
        carrying() && MOVES.drops_next()
    }

    /// The button-up that [`see_move`] waited for is in: waits for the drag to
    /// be over, for up to `wait`, when what is under the cursor was slow to
    /// answer. Where the cursor goes until then the files would go as well.
    pub fn lands(wait: Duration) {
        MOVES.lands(wait, carrying);
    }

    /// A move of the mouse is let by that the drag going on here is to see.
    pub fn move_goes_in() {
        if carrying() {
            MOVES.goes_in();
        }
    }

    /// Puts the window of the drag going on under the mouse at `at`, or has
    /// the mouse go by it again.
    fn cover(at: (f64, f64), over: bool) {
        on_main(move || {
            let Some(window) = CURRENT.with(|c| c.borrow().as_ref().map(|c| c.window)) else {
                return;
            };
            // SAFETY: on the main thread; the window of the drag going on.
            unsafe {
                if over {
                    let small: NSRect = around(at, START_WINDOW).into();
                    msg!((); window, c"setFrame:display:", small => NSRect, 1u8 => u8);
                }
                msg!((); window, c"setIgnoresMouseEvents:", u8::from(!over) => u8);
            }
        });
    }

    /// A drag came over the drag's own window, or left it ([`Moves::anew`]).
    /// Nothing is dropped there.
    unsafe extern "C" fn over_own(_this: Id, _sel: Sel, _info: Id) -> usize {
        MOVES.over_own(true);
        0
    }

    unsafe extern "C" fn left_own(_this: Id, _sel: Sel, _info: Id) {
        MOVES.over_own(false);
    }

    type Stir = Box<dyn Fn() + Send>;
    /// Has the mouse move to where it is ([`MacDragSink::stirring`]).
    static STIR: Mutex<Option<Stir>> = Mutex::new(None);

    /// The drag's loop runs. A move right now tells whether what is under the
    /// mouse answers in time: with the next one only, one that came late would
    /// not be told from a mouse at rest.
    unsafe extern "C" fn session_began(_this: Id, _sel: Sel, _session: Id, _at: NSPoint) {
        MOVES.began();
        if let Some(stir) = &*lock(&STIR) {
            stir();
        }
    }

    /// The drag's loop saw the mouse move.
    unsafe extern "C" fn session_moved(_this: Id, _sel: Sel, _session: Id, at: NSPoint) {
        // SAFETY: on the main thread, as AppKit calls it.
        MOVES.saw((at.x, at.y), || unsafe { window_at(at) });
    }

    /// A drag going on, for [`carrying`] and the core, which waits for it to
    /// be over ([`DragSink::ending`]).
    struct Going {
        _core: mpsc::Sender<()>,
    }

    impl Going {
        fn new(core: mpsc::Sender<()>) -> Going {
            MOVES.next();
            CARRYING.store(true, Ordering::Release);
            Going { _core: core }
        }
    }

    impl Drop for Going {
        /// Before the core hears of it and lets the next buttons in.
        fn drop(&mut self) {
            CARRYING.store(false, Ordering::Release);
            MOVES.over();
        }
    }

    /// The files a drag promised, what its delegate answers from.
    struct Promised {
        feed: Arc<Feed>,
        files: Vec<Promise>,
        fills: Mutex<Vec<Fill>>,
        queue: Mutex<Queue<Asked>>,
    }

    /// A promised file asked for: written as `name` in `dir`, which `done`
    /// is told of.
    struct Asked {
        dir: PathBuf,
        name: String,
        done: Completion,
    }

    /// The drag of `generation` promised `promised`, asked for through
    /// `delegate`, an object retained here.
    struct Kept {
        generation: u64,
        delegate: usize,
        promised: Arc<Promised>,
        /// The changes of the pasteboard of drags as this one began.
        change: isize,
        /// Where to tell whether the drop was taken, when the drag ended
        /// before that was known ([`keep_on`]).
        landing: Option<Landing>,
    }

    /// The drags whose promised files can be asked for, oldest first.
    static PROMISED: Mutex<Vec<Kept>> = Mutex::new(Vec::new());

    type Stop = Arc<dyn Fn(u64) + Send + Sync>;

    /// Calls off the copy being received (see [`stop_copies_with`]).
    static STOP_COPY: Mutex<Option<Stop>> = Mutex::new(None);

    /// Has a copy whose dropped files were all cancelled in Finder called
    /// off by `stop`, which calls off the copy of the id it is given.
    /// Without it, such a copy goes on coming in for nothing.
    pub fn stop_copies_with(stop: impl Fn(u64) + Send + Sync + 'static) {
        *lock(&STOP_COPY) = Some(Arc::new(stop));
    }

    thread_local! {
        static CURRENT: RefCell<Option<Current>> = const { RefCell::new(None) };
        static GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        /// macOS started a session and has yet to tell that it ended, its
        /// window taken away or not. It starts no other one until then.
        static RUNNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    type Job = Box<dyn FnOnce() + Send>;

    /// Set once the main thread ran something sent to it: an event loop
    /// runs there.
    static MAIN_RAN: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" fn run_job(ctx: *mut c_void) {
        MAIN_RAN.store(true, Ordering::Release);
        // SAFETY: made by `Box::into_raw` in `on_main` or `on_main_after`,
        // run once.
        let job = unsafe { Box::from_raw(ctx as *mut Job) };
        job();
    }

    /// Runs `f` on the main thread: now when called there, else through the
    /// main dispatch queue.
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
                // and threads slowed: the injector must not be.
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

    unsafe extern "C" fn source_operations(
        _this: Id,
        _sel: Sel,
        _session: Id,
        _ctx: isize,
    ) -> usize {
        let cancelled = CURRENT.with(|c| c.borrow().as_ref().is_none_or(|c| c.cancelled));
        operations(cancelled)
    }

    unsafe extern "C" fn session_ended(
        this: Id,
        _sel: Sel,
        _session: Id,
        _at: NSPoint,
        operation: usize,
    ) {
        if RUNNING.replace(false) && current().is_none() {
            log("file drag: the one that did not end is over");
        }
        let current = CURRENT.with(|c| {
            let mut c = c.borrow_mut();
            if c.as_ref().is_some_and(|c| c.view == this) {
                c.take()
            } else {
                None
            }
        });
        if let Some(cur) = current {
            let dropped = !cur.cancelled && operation != 0;
            let later = !cur.cancelled && !dropped && MOVES.taken_later(Instant::now());
            // Before its window is closed, which can take a busy Mac long.
            drop(cur.refusals);
            if cur.cancelled {
                log("file drag cancelled");
            } else if later {
                log("file drag: what it was let go over hangs; it gets the files once it goes on");
            } else if operation == 0 {
                log("file drag ended without a drop");
            } else {
                log("file drag dropped");
            }
            if later {
                keep_on(cur.generation, cur.landing);
            } else {
                if cur.promised {
                    forget_later(cur.generation, dropped);
                }
                if let Some(l) = cur.landing {
                    l.landed(dropped);
                }
            }
            // SAFETY: on the main thread; the window of the drag that ended.
            unsafe { close(cur.window) };
        }
    }

    /// The press (or a first move with it) on the panel: starts the drag
    /// from it.
    unsafe extern "C" fn mouse_down(this: Id, _sel: Sel, event: Id) {
        let taken = CURRENT.with(|c| {
            let mut c = c.borrow_mut();
            let goes =
                |c: &&mut Current| c.view == this && !c.cancelled && !c.off.load(Ordering::Acquire);
            let cur = c.as_mut().filter(goes)?;
            cur.waiting.take().map(|i| (i, cur.window, cur.generation))
        });
        let Some((items, window, generation)) = taken else {
            return;
        };
        // SAFETY: on the main thread, inside the event.
        match unsafe { start_session(this, window, &items, generation, event) } {
            Ok(promised) => CURRENT.with(|c| {
                if let Some(cur) = c
                    .borrow_mut()
                    .as_mut()
                    .filter(|c| c.generation == generation)
                {
                    cur.promised = promised;
                }
            }),
            Err(e) => {
                log(format!("file drag not started: {e}"));
                // SAFETY: as above.
                unsafe { end_unstarted() };
            }
        }
    }

    /// Lets go of the files drag `generation` promised: at once when it
    /// dropped nothing, else after [`ASK_WAIT`].
    fn forget_later(generation: u64, dropped: bool) {
        if dropped {
            on_main_after(ASK_WAIT, move || forget(generation));
        } else {
            forget(generation);
        }
    }

    /// Drag `generation` ended, and a program that hangs may still take its
    /// drop: keeps the files it promised for [`KEPT_AFTER_DROP`], and tells
    /// `landing` once they are asked for, or let go of. Those of a drop of
    /// paths stay as if it was taken.
    fn keep_on(generation: u64, landing: Option<Landing>) {
        let mut landing = landing;
        if let Some(l) = &mut landing {
            l.ended();
        }
        if let Some(k) = (lock(&PROMISED).iter_mut()).find(|k| k.generation == generation) {
            k.landing = landing.take();
        }
        on_main_after(OFFER_AFTER, move || offer_paths(generation));
        on_main_after(KEPT_AFTER_DROP, move || forget(generation));
    }

    /// Has the pasteboard of drags hold the paths of the files drag
    /// `generation` promised, once they are all in: macOS asks for nothing
    /// promised after the drag ended, and a program that goes on later reads
    /// there what was let go over it. Not when another drag began, of any
    /// program, nor when they are not [`to_offer`].
    fn offer_paths(generation: u64) {
        let _pool = Pool::new();
        let Some((p, change)) = to_offer(generation) else {
            return;
        };
        // SAFETY: on the main thread, with a pool.
        unsafe {
            let board = msg!(Id; class(c"NSPasteboard"), c"pasteboardWithName:",
                NSPasteboardNameDrag => Id);
            if msg!(isize; board, c"changeCount") != change {
                return;
            }
            match p.feed.state() {
                State::Coming => on_main_after(OFFER_AGAIN, move || offer_paths(generation)),
                State::Failed(_) => {}
                State::Done => {
                    let urls = msg!(Id; class(c"NSMutableArray"), c"array");
                    for e in p.files.iter().filter_map(|f| p.feed.entries().get(f.index)) {
                        let s = path_string(&p.feed.path(e));
                        if !s.is_null() {
                            let url = msg!(Id; class(c"NSURL"), c"fileURLWithPath:", s => Id);
                            msg!((); urls, c"addObject:", url => Id);
                        }
                    }
                    msg!(isize; board, c"clearContents");
                    msg!(u8; board, c"writeObjects:", urls => Id);
                }
            }
        }
    }

    /// What drag `generation` promised, and the changes of the pasteboard as
    /// it began, unless it was asked for by now. Nor when an earlier drop may
    /// still be taken: its program would read the later one's files there.
    fn to_offer(generation: u64) -> Option<(Arc<Promised>, isize)> {
        let kept = lock(&PROMISED);
        let first = (kept.iter().filter(|k| k.landing.is_some())).min_by_key(|k| k.generation)?;
        (first.generation == generation).then(|| (first.promised.clone(), first.change))
    }

    /// The files promised through `delegate` are asked for: a drop that
    /// [`keep_on`] waited for is taken.
    fn taken_late(delegate: Id) {
        let late = (lock(&PROMISED).iter_mut())
            .find(|k| k.delegate == delegate as usize)
            .and_then(|k| Some((k.generation, k.landing.take()?)));
        if let Some((generation, landing)) = late {
            landing.landed(true);
            forget_later(generation, true);
        }
    }

    /// Lets go of the files drag `generation` promised, and of their
    /// delegate: asking for them fails from now on. Files being written go
    /// on.
    fn forget(generation: u64) {
        let gone = {
            let mut kept = lock(&PROMISED);
            kept.iter()
                .position(|k| k.generation == generation)
                .map(|i| kept.remove(i))
        };
        if let Some(k) = gone {
            release(k);
        }
    }

    /// Keeps the files a drag promised, and their delegate, while they can
    /// be asked for; lets go of the oldest beyond [`PROMISED_MAX`].
    fn remember(k: Kept) {
        let old = {
            let mut kept = lock(&PROMISED);
            kept.push(k);
            (kept.len() > PROMISED_MAX).then(|| kept.remove(0))
        };
        if let Some(k) = old {
            release(k);
        }
    }

    fn release(k: Kept) {
        if let Some(l) = k.landing {
            l.landed(false);
        }
        let _pool = Pool::new();
        // SAFETY: retained by `start_session` and let go once, as it left
        // `PROMISED`.
        unsafe { msg!((); k.delegate as Id, c"release") };
    }

    /// The files promised through `delegate`.
    fn promised_by(delegate: Id) -> Option<Arc<Promised>> {
        lock(&PROMISED)
            .iter()
            .find(|k| k.delegate == delegate as usize)
            .map(|k| k.promised.clone())
    }

    /// An `NSString` of `s`, autoreleased.
    ///
    /// # Safety
    /// Calls into Foundation; keep a pool alive around it.
    unsafe fn ns_string(s: &str) -> Id {
        unsafe {
            let o = msg!(Id; class(c"NSString"), c"alloc");
            let o = msg!(Id; o, c"initWithBytes:length:encoding:",
                s.as_ptr() as *const c_void => *const c_void, s.len() => usize, UTF8 => usize);
            if o.is_null() {
                return o;
            }
            msg!(Id; o, c"autorelease")
        }
    }

    /// The uniform type of a file named `name`, from its extension.
    ///
    /// # Safety
    /// Calls into Foundation; keep a pool alive around it.
    unsafe fn file_type(name: &str) -> Id {
        let ext = Path::new(name).extension().and_then(OsStr::to_str);
        unsafe {
            // UniformTypeIdentifiers, which AppKit loads on macOS 11 and
            // later.
            let types = class(c"UTType");
            if let Some(ext) = ext
                && !types.is_null()
            {
                let e = ns_string(ext);
                let t = if e.is_null() {
                    null_mut()
                } else {
                    msg!(Id; types, c"typeWithFilenameExtension:", e => Id)
                };
                if !t.is_null() {
                    let id = msg!(Id; t, c"identifier");
                    if !id.is_null() {
                        return id;
                    }
                }
            }
            ns_string(ANY_DATA)
        }
    }

    /// Where a file URL points.
    ///
    /// # Safety
    /// Calls into Foundation; keep a pool alive around it.
    unsafe fn url_path(url: Id) -> Option<PathBuf> {
        if url.is_null() {
            return None;
        }
        let p = unsafe { msg!(*const c_char; url, c"fileSystemRepresentation") };
        if p.is_null() {
            return None;
        }
        // SAFETY: a C string that lives as long as the URL.
        let bytes = unsafe { CStr::from_ptr(p) }.to_bytes();
        Some(PathBuf::from(OsStr::from_bytes(bytes)))
    }

    /// Which file of its drag a promise provider is for.
    ///
    /// # Safety
    /// Calls into Foundation; `provider` made by `start_session`.
    unsafe fn slot(provider: Id) -> Option<usize> {
        unsafe {
            let n = msg!(Id; provider, c"userInfo");
            if n.is_null() {
                return None;
            }
            Some(msg!(usize; n, c"unsignedLongValue"))
        }
    }

    /// The `NSError` a promised file that was not written ends with.
    ///
    /// # Safety
    /// Calls into Foundation; keep a pool alive around it.
    unsafe fn ns_error(why: &str) -> Id {
        unsafe {
            let (code, info) = if why == crate::promise_mac::CANCELLED {
                (USER_CANCELLED, null_mut())
            } else {
                let s = ns_string(why);
                let info = if s.is_null() {
                    null_mut()
                } else {
                    msg!(Id; class(c"NSDictionary"), c"dictionaryWithObject:forKey:",
                        s => Id, NSLocalizedDescriptionKey => Id)
                };
                (WRITE_UNKNOWN, info)
            };
            msg!(Id; class(c"NSError"), c"errorWithDomain:code:userInfo:",
                NSCocoaErrorDomain => Id, code => isize, info => Id)
        }
    }

    /// The start of a block literal (the clang Blocks ABI) of a
    /// `void (^)(NSError *)`.
    #[repr(C)]
    struct ErrorBlock {
        isa: *const c_void,
        flags: i32,
        reserved: i32,
        invoke: unsafe extern "C" fn(*mut ErrorBlock, Id),
    }

    /// The completion handler of a promised file, copied off the stack:
    /// called once, then let go. One dropped uncalled says the file was not
    /// written, so the program the file was for does not wait for ever.
    struct Completion {
        block: *mut ErrorBlock,
        called: bool,
    }

    // SAFETY: a block copied to the heap may be called and released on any
    // thread.
    unsafe impl Send for Completion {}

    impl Completion {
        /// # Safety
        /// `block` is a `void (^)(NSError *)`.
        unsafe fn copy(block: *const ErrorBlock) -> Completion {
            Completion {
                // SAFETY: as the caller says.
                block: unsafe { _Block_copy(block.cast()) }.cast(),
                called: false,
            }
        }

        /// Tells how the file went: `Err` with why it was not written.
        fn call(&mut self, r: Result<(), String>) {
            if self.called || self.block.is_null() {
                return;
            }
            self.called = true;
            let _pool = Pool::new();
            // SAFETY: a copied block of that type, called once.
            unsafe {
                let error = match r {
                    Ok(()) => null_mut(),
                    Err(e) => ns_error(&e),
                };
                ((*self.block).invoke)(self.block, error);
            }
        }
    }

    impl Drop for Completion {
        fn drop(&mut self) {
            self.call(Err("the file was not written".into()));
            if !self.block.is_null() {
                // SAFETY: copied by `Completion::copy`.
                unsafe { _Block_release(self.block.cast()) };
            }
        }
    }

    /// What the drop target asks of a promise provider: its drag's files,
    /// which of them, and the folder and name to write it as.
    ///
    /// # Safety
    /// Calls into Foundation, inside a delegate call.
    unsafe fn asked(
        delegate: Id,
        provider: Id,
        url: Id,
    ) -> Result<(Arc<Promised>, usize, PathBuf, String), String> {
        let p = promised_by(delegate).ok_or("the drag of this file is over")?;
        let i = unsafe { slot(provider) }
            .filter(|&i| i < p.files.len())
            .ok_or("not a file of this drag")?;
        let to = unsafe { url_path(url) }.ok_or("no path to write the file to")?;
        let dir = to
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .ok_or_else(|| format!("no folder in {}", to.display()))?
            .to_path_buf();
        let name = to
            .file_name()
            .and_then(OsStr::to_str)
            .map_or_else(|| p.files[i].name.clone(), str::to_owned);
        if !fill_asked(&mut lock(&p.fills), i) {
            return Err(format!("{} is written already", p.files[i].name));
        }
        Ok((p, i, dir, name))
    }

    /// Lets a wait for the pasteboard server that this call came in the middle
    /// of look again whether its answer is there, once it is to go on.
    ///
    /// The drop asks for the name of a promised file through that server, and
    /// macOS answers on the main thread even while that waits for an answer to
    /// a question of its own (as about the input method, which it asks right
    /// after a drag). To give the name it then runs the same mode once more,
    /// and that inner run takes the signal meant for the wait around it, which
    /// sleeps on for the rest of its 60 s with its answer there: no drag
    /// starts until then. A wait that is stopped looks for the answer, and
    /// goes on when there is none yet.
    ///
    /// It is stopped as it is about to sleep, where it would not look: a stop
    /// asked for in here is seen only after the next thing that wakes it, and
    /// the inner run takes its wake-up too. A macOS that names the mode
    /// otherwise waits as it did: nothing else is ever stopped.
    fn wake_wait_around() {
        // SAFETY: plain calls about the loop of this thread; the mode, a
        // string like any NSString, and the observer are released here. The
        // loop keeps the observer, and that its depth, until it is done.
        unsafe {
            let run_loop = CFRunLoopGetCurrent();
            let mode = CFRunLoopCopyCurrentMode(run_loop);
            if mode.is_null() {
                return;
            }
            let _pool = Pool::new();
            let waits = ns_string(&PASTEBOARD_MODE.to_string_lossy());
            if msg!(u8; mode as Id, c"isEqualToString:", waits => Id) != 0 {
                let context = ObserverContext {
                    version: 0,
                    info: Box::into_raw(Box::new(Cell::new(0u32))) as *mut c_void,
                    retain: null_mut(),
                    release: free_depth,
                    describe: null_mut(),
                };
                let activities = LOOP_ENTRY | LOOP_BEFORE_WAITING | LOOP_EXIT;
                let observer =
                    CFRunLoopObserverCreate(null_mut(), activities, 1, 0, wait_goes_on, &context);
                if !observer.is_null() {
                    CFRunLoopAddObserver(run_loop, observer, mode);
                    CFRelease(observer);
                }
            }
            CFRelease(mode);
        }
    }

    unsafe extern "C" fn free_depth(depth: *const c_void) {
        // SAFETY: made by `wake_wait_around`, released once by the observer.
        drop(unsafe { Box::from_raw(depth as *mut Cell<u32>) });
    }

    /// What the loop does after [`wake_wait_around`]: stops the wait that was
    /// around it as that is about to sleep. `depth`: the runs inside it.
    unsafe extern "C" fn wait_goes_on(
        observer: *const c_void,
        activity: usize,
        depth: *mut c_void,
    ) {
        // SAFETY: the observer's own, which it keeps while it is called.
        let depth = unsafe { &*(depth as *const Cell<u32>) };
        match (activity, depth.get()) {
            (LOOP_ENTRY, n) => depth.set(n + 1),
            (LOOP_EXIT, n) if n > 0 => depth.set(n - 1),
            (LOOP_BEFORE_WAITING, n) if n > 0 => {}
            // SAFETY: on the thread of the loop, which holds the observer.
            _ => unsafe {
                if activity == LOOP_BEFORE_WAITING {
                    let run_loop = CFRunLoopGetCurrent();
                    CFRunLoopStop(run_loop);
                    CFRunLoopWakeUp(run_loop);
                }
                CFRunLoopObserverInvalidate(observer);
            },
        }
    }

    /// `filePromiseProvider:fileNameForType:`.
    unsafe extern "C" fn promise_name(this: Id, _sel: Sel, provider: Id, _type: Id) -> Id {
        wake_wait_around();
        let name = promised_by(this).and_then(|p| {
            // SAFETY: a provider made by `start_session`.
            let i = unsafe { slot(provider) }?;
            p.files.get(i).map(|f| f.name.clone())
        });
        // SAFETY: inside the delegate call, under AppKit's pool.
        unsafe { ns_string(name.as_deref().unwrap_or(UNKNOWN_NAME)) }
    }

    /// `filePromiseProvider:writePromiseToURL:completionHandler:`: writes
    /// the file as it comes, on a thread of the drop's ([`Queue`]).
    unsafe extern "C" fn write_promise(
        this: Id,
        _sel: Sel,
        provider: Id,
        url: Id,
        handler: *const ErrorBlock,
    ) {
        // SAFETY: the handler AppKit passes, copied to outlive this call.
        let mut done = unsafe { Completion::copy(handler) };
        // SAFETY: inside the delegate call.
        match unsafe { asked(this, provider, url) } {
            Err(e) => {
                log(format!("file drop: {e}"));
                done.call(Err(e));
            }
            Ok((p, i, dir, name)) => {
                taken_late(this);
                if !lock(&p.queue).add(i, Asked { dir, name, done }) {
                    return;
                }
                let writer = {
                    let p = p.clone();
                    move || {
                        loop {
                            let next = lock(&p.queue).next();
                            let Some((i, a)) = next else { break };
                            write(&p, i, &a.dir, &a.name, a.done);
                        }
                    }
                };
                let spawned = thread::Builder::new().name("promise".into()).spawn(writer);
                if let Err(e) = spawned {
                    let e = format!("no thread to write a file: {e}");
                    let left = lock(&p.queue).no_writer();
                    for (i, mut a) in left {
                        log(format!("file drop: {}: {e}", a.name));
                        fill_ended(&mut lock(&p.fills), i);
                        a.done.call(Err(e.clone()));
                    }
                }
            }
        }
    }

    /// Writes promised file `i` of `p` as `name` in `dir` while it comes,
    /// then tells the drop target through `done`.
    fn write(p: &Arc<Promised>, i: usize, dir: &Path, name: &str, mut done: Completion) {
        let f = &p.files[i];
        let feed = &p.feed;
        log(format!(
            "file drop: {} goes into {} as it comes",
            f.name,
            dir.display()
        ));
        let on_cancel = {
            let p = p.clone();
            move || cancelled(&p, i)
        };
        let r = feed
            .reader(f.index)
            .map_err(|e| e.to_string())
            .and_then(|source| {
                let meta = feed.entries().get(f.index).map(|e| e.meta);
                let what = (f.size, &meta.unwrap_or_default());
                crate::promise_mac::fill(dir, name, what, source, || feed.wait(), on_cancel)
            });
        fill_ended(&mut lock(&p.fills), i);
        match &r {
            Ok(to) => log(format!("file drop: {} written", to.display())),
            Err(e) => log(format!("file drop: {} not written: {e}", f.name)),
        }
        done.call(r.map(|_| ()));
    }

    /// The user cancelled promised file `i` of `p` in Finder: the copy is
    /// called off when no other file of the drop is written.
    fn cancelled(p: &Promised, i: usize) {
        let last = fill_cancelled(&mut lock(&p.fills), i);
        if !last || p.feed.state() != State::Coming {
            return;
        }
        let stop = lock(&STOP_COPY).clone();
        let id = p.feed.id();
        match stop {
            Some(stop) => {
                log(format!(
                    "file drop: copy {id:016x} cancelled in Finder; calling it off"
                ));
                stop(id);
            }
            None => log(format!(
                "file drop: copy {id:016x} cancelled in Finder; it cannot be called off here"
            )),
        }
    }

    /// The class of the object promised files are asked from, made once.
    ///
    /// # Safety
    /// Calls into the Objective-C runtime.
    unsafe fn delegate_class() -> Class {
        static MADE: Once = Once::new();
        unsafe {
            MADE.call_once(|| {
                let cls = objc_allocateClassPair(class(c"NSObject"), DELEGATE_CLASS.as_ptr(), 0);
                if cls.is_null() {
                    return;
                }
                let name: unsafe extern "C" fn(Id, Sel, Id, Id) -> Id = promise_name;
                let write: unsafe extern "C" fn(Id, Sel, Id, Id, *const ErrorBlock) = write_promise;
                class_addMethod(
                    cls,
                    sel(c"filePromiseProvider:fileNameForType:"),
                    name as *const c_void,
                    c"@@:@@".as_ptr(),
                );
                class_addMethod(
                    cls,
                    sel(c"filePromiseProvider:writePromiseToURL:completionHandler:"),
                    write as *const c_void,
                    c"v@:@@@?".as_ptr(),
                );
                let protocol = objc_getProtocol(c"NSFilePromiseProviderDelegate".as_ptr());
                if !protocol.is_null() {
                    class_addProtocol(cls, protocol);
                }
                objc_registerClassPair(cls);
            });
            class(DELEGATE_CLASS)
        }
    }

    /// The panel takes the press although Floe is not the active program.
    unsafe extern "C" fn accepts_first_mouse(_this: Id, _sel: Sel, _event: Id) -> u8 {
        1
    }

    /// The view class the drag starts from, made once.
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
                let ops: unsafe extern "C" fn(Id, Sel, Id, isize) -> usize = source_operations;
                let ended: unsafe extern "C" fn(Id, Sel, Id, NSPoint, usize) = session_ended;
                let began: unsafe extern "C" fn(Id, Sel, Id, NSPoint) = session_began;
                let moved: unsafe extern "C" fn(Id, Sel, Id, NSPoint) = session_moved;
                let down: unsafe extern "C" fn(Id, Sel, Id) = mouse_down;
                let first: unsafe extern "C" fn(Id, Sel, Id) -> u8 = accepts_first_mouse;
                for name in [c"mouseDown:", c"mouseDragged:"] {
                    class_addMethod(cls, sel(name), down as *const c_void, c"v@:@".as_ptr());
                }
                class_addMethod(
                    cls,
                    sel(c"acceptsFirstMouse:"),
                    first as *const c_void,
                    BOOL_ENC.as_ptr(),
                );
                class_addMethod(
                    cls,
                    sel(c"draggingSession:sourceOperationMaskForDraggingContext:"),
                    ops as *const c_void,
                    c"Q@:@q".as_ptr(),
                );
                class_addMethod(
                    cls,
                    sel(c"draggingSession:endedAtPoint:operation:"),
                    ended as *const c_void,
                    c"v@:@{CGPoint=dd}Q".as_ptr(),
                );
                class_addMethod(
                    cls,
                    sel(c"draggingSession:willBeginAtPoint:"),
                    began as *const c_void,
                    c"v@:@{CGPoint=dd}".as_ptr(),
                );
                class_addMethod(
                    cls,
                    sel(c"draggingSession:movedToPoint:"),
                    moved as *const c_void,
                    c"v@:@{CGPoint=dd}".as_ptr(),
                );
                let over: unsafe extern "C" fn(Id, Sel, Id) -> usize = over_own;
                let left: unsafe extern "C" fn(Id, Sel, Id) = left_own;
                class_addMethod(
                    cls,
                    sel(c"draggingEntered:"),
                    over as *const c_void,
                    c"Q@:@".as_ptr(),
                );
                class_addMethod(
                    cls,
                    sel(c"draggingExited:"),
                    left as *const c_void,
                    c"v@:@".as_ptr(),
                );
                objc_registerClassPair(cls);
            });
            class(VIEW_CLASS)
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

    /// The height of the main display in points: Cocoa's y goes up from its
    /// bottom.
    ///
    /// # Safety
    /// Calls into Quartz.
    unsafe fn main_height() -> f64 {
        unsafe { CGDisplayBounds(CGMainDisplayID()).size.height }
    }

    /// The display at Quartz point `p`, in Quartz coordinates.
    ///
    /// # Safety
    /// Calls into Quartz.
    unsafe fn display_at(p: NSPoint) -> Option<QuartzRect> {
        let mut display = 0u32;
        let mut count = 0u32;
        // SAFETY: room for the one display asked for.
        if unsafe { CGGetDisplaysWithPoint(p, 1, &mut display, &mut count) } != 0 || count == 0 {
            return None;
        }
        let b = unsafe { CGDisplayBounds(display) };
        Some(QuartzRect {
            x: b.origin.x,
            y: b.origin.y,
            w: b.size.width,
            h: b.size.height,
        })
    }

    /// Where the window the drag starts from goes: over the display the
    /// cursor is on.
    ///
    /// # Safety
    /// Calls into Quartz and AppKit.
    unsafe fn start_frame() -> CocoaRect {
        unsafe {
            let main_h = main_height();
            let at = cursor();
            let (x, y) = flip_point(at, main_h);
            start_area(display_at(NSPoint { x, y }), at, main_h)
        }
    }

    /// True when the window server finds `window` under the cursor, so a
    /// press there goes to it.
    ///
    /// # Safety
    /// Main thread only; `window` made by `start`.
    unsafe fn under_cursor(window: Id) -> bool {
        unsafe {
            let (x, y) = cursor();
            window_at(NSPoint { x, y }) == msg!(isize; window, c"windowNumber")
        }
    }

    /// The number of the window a press `at` there goes to, of any program.
    ///
    /// # Safety
    /// Main thread only.
    unsafe fn window_at(at: NSPoint) -> isize {
        unsafe {
            msg!(isize; class(c"NSWindow"),
                c"windowNumberAtPoint:belowWindowWithWindowNumber:",
                at => NSPoint, 0isize => isize)
        }
    }

    /// Takes a drag window away.
    ///
    /// # Safety
    /// Main thread only; `window` made by `start`, not used after.
    unsafe fn close(window: Id) {
        let _pool = Pool::new();
        unsafe {
            msg!((); window, c"orderOut:", null_mut::<c_void>() => Id);
            msg!((); window, c"close");
            msg!((); window, c"release");
        }
    }

    /// An `NSString` of a path, autoreleased.
    ///
    /// # Safety
    /// Calls into Foundation; keep a pool alive around it.
    unsafe fn path_string(path: &std::path::Path) -> Id {
        let bytes = path.as_os_str().as_bytes();
        unsafe {
            let fm = msg!(Id; class(c"NSFileManager"), c"defaultManager");
            msg!(Id; fm, c"stringWithFileSystemRepresentation:length:",
                bytes.as_ptr() as *const c_char => *const c_char, bytes.len() => usize)
        }
    }

    /// Puts the panel the drag starts from over the display the cursor is
    /// on; the press on it starts the drag of `items`. Returns the drag's
    /// generation; `going` is let go of when it is over. Once `off` is set
    /// no press starts it.
    ///
    /// # Safety
    /// Main thread only.
    unsafe fn start(
        items: Items,
        going: mpsc::Sender<()>,
        off: Arc<AtomicBool>,
    ) -> Result<u64, String> {
        let _pool = Pool::new();
        unsafe {
            app();
            end_current();
            let view_cls = view_class();
            if view_cls.is_null() {
                return Err("cannot make the drag view class".into());
            }
            let area = start_frame();
            let frame: NSRect = area.into();
            let window = msg!(Id; class(c"NSPanel"), c"alloc");
            let window = msg!(Id; window, c"initWithContentRect:styleMask:backing:defer:",
                frame => NSRect, BORDERLESS | NONACTIVATING => usize, BUFFERED => usize,
                0u8 => u8);
            if window.is_null() {
                return Err("cannot make the drag window".into());
            }
            msg!((); window, c"setReleasedWhenClosed:", 0u8 => u8);
            msg!((); window, c"setOpaque:", 0u8 => u8);
            msg!((); window, c"setHasShadow:", 0u8 => u8);
            // Nearly transparent: a window with nothing drawn lets the press
            // through to the window below.
            let color = msg!(Id; class(c"NSColor"), c"colorWithCalibratedWhite:alpha:",
                0.0f64 => f64, 0.01f64 => f64);
            msg!((); window, c"setBackgroundColor:", color => Id);
            msg!((); window, c"setLevel:", POPUP_LEVEL => isize);
            msg!((); window, c"setCollectionBehavior:",
                ALL_SPACES | IGNORES_CYCLE | FULL_SCREEN_AUXILIARY => usize);
            let bounds = NSRect {
                origin: NSPoint { x: 0.0, y: 0.0 },
                size: frame.size,
            };
            let view = msg!(Id; view_cls, c"alloc");
            let view = msg!(Id; view, c"initWithFrame:", bounds => NSRect);
            if view.is_null() {
                close(window);
                return Err("cannot make the drag view".into());
            }
            // What the drag carries, for it to come over this ([`over_own`]).
            let types = msg!(Id; class(c"NSFilePromiseReceiver"), c"readableDraggedTypes");
            let types = msg!(Id; types, c"arrayByAddingObject:", NSPasteboardTypeFileURL => Id);
            msg!((); view, c"registerForDraggedTypes:", types => Id);
            msg!((); window, c"setContentView:", view => Id);
            // The window keeps the view.
            msg!((); view, c"release");
            msg!((); window, c"orderFrontRegardless");
            // Drawn now: until its background is drawn the window is not
            // there for the pointer.
            msg!((); window, c"display");
            let generation = GENERATION.with(|g| {
                g.set(g.get() + 1);
                g.get()
            });
            CURRENT.with(|c| {
                *c.borrow_mut() = Some(Current {
                    window,
                    view,
                    area,
                    waiting: Some(items),
                    press_by: None,
                    cancelled: false,
                    refusals: Vec::new(),
                    off,
                    generation,
                    promised: false,
                    landing: None,
                    _going: Going::new(going),
                })
            });
            Ok(generation)
        }
    }

    /// Tells `begin` through `tx` that drag `generation` can have its press
    /// once the window server finds its window under the cursor, or once
    /// [`SHOW_WAIT`] passed `since` the window was put there. Looks again on
    /// the main thread's event loop meanwhile: the window is not there for the
    /// pointer before. Ends the drag when `begin` gave up waiting.
    fn tell_when_shown(generation: u64, since: Instant, tx: mpsc::Sender<Result<(), String>>) {
        let window = CURRENT.with(|c| {
            c.borrow()
                .as_ref()
                .filter(|c| c.generation == generation)
                .map(|c| (c.window, c.area, c.off.load(Ordering::Acquire)))
        });
        let Some((window, area, off)) = window else {
            let _ = tx.send(Err("the drag ended before its window was there".into()));
            return;
        };
        if off {
            // SAFETY: on the main thread.
            unsafe { end_current() };
            let _ = tx.send(Err("called off".into()));
            return;
        }
        // SAFETY: on the main thread; the window of the current drag.
        let shown = unsafe { under_cursor(window) };
        if !shown && since.elapsed() < SHOW_WAIT {
            // SAFETY: as above.
            unsafe { follow_cursor(window, area, generation) };
            on_main_after(SHOW_POLL, move || tell_when_shown(generation, since, tx));
            return;
        }
        if !shown {
            log(format!(
                "file drag: its window is not under the cursor after {} ms; pressing anyway",
                SHOW_WAIT.as_millis()
            ));
        }
        wait_for_press(generation, PRESS_WAIT);
        if tx.send(Ok(())).is_err() {
            // SAFETY: on the main thread.
            unsafe {
                cancel_current();
                end_current();
            }
        }
    }

    /// Puts `window` of drag `generation`, now over `area`, over the display
    /// the cursor is on, when that is another: the cursor may not have been
    /// on it yet when the window was put up.
    ///
    /// # Safety
    /// Main thread only; `window` made by `start`.
    unsafe fn follow_cursor(window: Id, area: CocoaRect, generation: u64) {
        let _pool = Pool::new();
        let now = unsafe { start_frame() };
        if now == area {
            return;
        }
        let frame: NSRect = now.into();
        unsafe { msg!((); window, c"setFrame:display:", frame => NSRect, 1u8 => u8) };
        CURRENT.with(|c| {
            if let Some(c) = c
                .borrow_mut()
                .as_mut()
                .filter(|c| c.generation == generation)
            {
                c.area = now;
            }
        });
    }

    /// Has the panel of drag `generation` wait for its press for `wait` from
    /// now on, however long it was to wait before, and go when none came.
    /// Main thread only.
    fn wait_for_press(generation: u64, wait: Duration) {
        let now = Instant::now();
        look_for_press(generation, wait, now + wait, now);
    }

    /// Takes the panel of drag `generation`, which waits since `start`, away
    /// after `delay`, at `due`, when no press came on it and no other wait
    /// began since. When the main thread gets to it [`LATE`] or more after
    /// `due`, it was held up and the press may be queued behind: looked for
    /// again after [`PRESS_AGAIN`], up to [`PRESS_WAIT_MAX`] after `start`.
    fn look_for_press(generation: u64, delay: Duration, due: Instant, start: Instant) {
        CURRENT.with(|c| {
            if let Some(c) = c
                .borrow_mut()
                .as_mut()
                .filter(|c| c.generation == generation)
            {
                c.press_by = Some(due);
            }
        });
        on_main_after(delay, move || {
            let unpressed = CURRENT.with(|c| {
                c.borrow().as_ref().is_some_and(|c| {
                    c.generation == generation && c.waiting.is_some() && c.press_by == Some(due)
                })
            });
            if !unpressed {
                return;
            }
            let late = due.elapsed();
            if late >= LATE && start.elapsed() < PRESS_WAIT_MAX {
                log(format!(
                    "file drag: the main thread was held up {} ms; looking for the press again",
                    late.as_millis()
                ));
                look_for_press(generation, PRESS_AGAIN, Instant::now() + PRESS_AGAIN, start);
                return;
            }
            log("file drag: no press came on the drag window, taken away");
            // SAFETY: on the main thread.
            unsafe { end_unstarted() };
        });
    }

    /// Adds a dragging item of pasteboard writer `writer` to `items`, its
    /// image the icon of `path` at `frame`.
    ///
    /// # Safety
    /// Calls into AppKit; keep a pool alive around it.
    unsafe fn add_item(items: Id, writer: Id, path: &Path, frame: NSRect) {
        unsafe {
            let item = msg!(Id; class(c"NSDraggingItem"), c"alloc");
            let item = msg!(Id; item, c"initWithPasteboardWriter:", writer => Id);
            if item.is_null() {
                return;
            }
            // The file is still on its way: its icon comes from its name.
            let s = path_string(path);
            let image = if s.is_null() {
                null_mut()
            } else {
                let workspace = msg!(Id; class(c"NSWorkspace"), c"sharedWorkspace");
                msg!(Id; workspace, c"iconForFile:", s => Id)
            };
            msg!((); item, c"setDraggingFrame:contents:", frame => NSRect, image => Id);
            msg!((); items, c"addObject:", item => Id);
            msg!((); item, c"release");
        }
    }

    /// Adds a file promise to `items` for each of `files` of the copy of
    /// `feed`, asked for through a new delegate, which is returned
    /// retained.
    ///
    /// # Safety
    /// Calls into AppKit; keep a pool alive around it.
    unsafe fn add_promises(
        items: Id,
        feed: &Feed,
        files: &[Promise],
        frame: NSRect,
    ) -> Result<Id, String> {
        unsafe {
            let cls = delegate_class();
            if cls.is_null() {
                return Err("cannot make the file promise delegate class".into());
            }
            let delegate = msg!(Id; cls, c"new");
            if delegate.is_null() {
                return Err("cannot make the file promise delegate".into());
            }
            let providers = class(c"NSFilePromiseProvider");
            for (slot, f) in files.iter().enumerate() {
                let Some(entry) = feed.entries().get(f.index) else {
                    continue;
                };
                let provider = msg!(Id; providers, c"alloc");
                let provider = msg!(Id; provider, c"initWithFileType:delegate:",
                    file_type(&f.name) => Id, delegate => Id);
                if provider.is_null() {
                    continue;
                }
                let n = msg!(Id; class(c"NSNumber"), c"numberWithUnsignedLong:", slot => usize);
                msg!((); provider, c"setUserInfo:", n => Id);
                add_item(items, provider, &feed.path(entry), frame);
                msg!((); provider, c"release");
            }
            Ok(delegate)
        }
    }

    /// Starts the dragging session of `what` from `view` (in `window`) with
    /// the press `event`. True when it drags promised files, kept as drag
    /// `generation`'s.
    ///
    /// # Safety
    /// Main thread only, inside the event.
    unsafe fn start_session(
        view: Id,
        window: Id,
        what: &Items,
        generation: u64,
        event: Id,
    ) -> Result<bool, String> {
        let _pool = Pool::new();
        unsafe {
            let at = msg!(NSPoint; event, c"locationInWindow");
            let icon_frame: NSRect = around((at.x, at.y), ICON).into();
            let items = msg!(Id; class(c"NSMutableArray"), c"array");
            let mut promised = false;
            match what {
                Items::Paths(paths) => {
                    for path in paths {
                        let s = path_string(path);
                        if s.is_null() {
                            continue;
                        }
                        let url = msg!(Id; class(c"NSURL"), c"fileURLWithPath:", s => Id);
                        add_item(items, url, path, icon_frame);
                    }
                }
                Items::Promises(feed, files) => {
                    let delegate = add_promises(items, feed, files, icon_frame)?;
                    remember(Kept {
                        generation,
                        delegate: delegate as usize,
                        promised: Arc::new(Promised {
                            feed: feed.clone(),
                            files: files.clone(),
                            fills: Mutex::new(vec![Fill::Waiting; files.len()]),
                            queue: Mutex::default(),
                        }),
                        change: 0,
                        landing: None,
                    });
                    promised = true;
                }
            }
            let count = msg!(usize; items, c"count");
            let session = if count == 0 {
                null_mut()
            } else {
                msg!(Id; view, c"beginDraggingSessionWithItems:event:source:",
                    items => Id, event => Id, view => Id)
            };
            if session.is_null() {
                if promised {
                    forget(generation);
                }
                return Err(if count == 0 {
                    "nothing to drag".into()
                } else {
                    "macOS did not start the drag".into()
                });
            }
            RUNNING.set(true);
            if promised {
                let board = msg!(Id; session, c"draggingPasteboard");
                let change = msg!(isize; board, c"changeCount");
                let mut kept = lock(&PROMISED);
                if let Some(k) = kept.iter_mut().find(|k| k.generation == generation) {
                    k.change = change;
                }
            }
            msg!((); session, c"setAnimatesToStartingPositionsOnCancelOrFail:", 0u8 => u8);
            // The drop goes to the window under the cursor, not this one.
            msg!((); window, c"setIgnoresMouseEvents:", 1u8 => u8);
            let small: NSRect = around(cursor(), START_WINDOW).into();
            msg!((); window, c"setFrame:display:", small => NSRect, 0u8 => u8);
            if promised {
                log(format!(
                    "file drag started with {count} promised file(s); they are written where they land as they come"
                ));
            } else {
                log(format!("file drag started with {count} item(s)"));
            }
            Ok(promised)
        }
    }

    /// Takes away the window of a drag that is still there (its session
    /// never said it ended).
    ///
    /// # Safety
    /// Main thread only.
    unsafe fn end_current() {
        if let Some(cur) = CURRENT.with(|c| c.borrow_mut().take()) {
            if cur.promised {
                // It may have dropped.
                forget_later(cur.generation, true);
            }
            // SAFETY: on the main thread; made by `start`.
            unsafe { close(cur.window) };
        }
    }

    /// [`end_current`] of a drag whose session never started: nothing took
    /// it, whatever the button does now.
    ///
    /// # Safety
    /// Main thread only.
    unsafe fn end_unstarted() {
        let landing = CURRENT.with(|c| c.borrow_mut().as_mut()?.landing.take());
        // SAFETY: on the main thread.
        unsafe { end_current() };
        if let Some(l) = landing {
            l.landed(false);
        }
    }

    /// The generation of the drag going on. Main thread only.
    fn current() -> Option<u64> {
        CURRENT.with(|c| c.borrow().as_ref().map(|c| c.generation))
    }

    /// Takes the window of drag `generation` away later, when its session
    /// did not say it ended by then.
    fn cleanup_later(generation: u64, left: u32) {
        on_main_after(CLEANUP_AFTER, move || {
            let stale = CURRENT.with(|c| {
                c.borrow()
                    .as_ref()
                    .is_some_and(|c| c.generation == generation)
            });
            if stale && LETTING_GO.load(Ordering::Acquire) {
                // Its button is not up yet.
                cleanup_later(generation, left);
            } else if stale && left > 0 && MOVES.drops_there() {
                cleanup_later(generation, left - 1);
            } else if stale {
                log("file drag: the session did not end");
                end_last(0, || {
                    // SAFETY: on the main thread.
                    unsafe { end_current() };
                    ask_restart();
                });
            }
        });
    }

    /// Moves the mouse to where it is until drag `generation`, whose button
    /// went up, is over: a loop that took the button-up for a move, as one does
    /// that saw none before, looks at the button again only with the next
    /// move, and the user's hand may rest. `left`: how often at most.
    fn move_until_over(generation: u64, left: u32) {
        if left == 0 || current() != Some(generation) {
            return;
        }
        // Not before the button went up, which sees to the moves itself.
        let left = if LETTING_GO.load(Ordering::Acquire) {
            left
        } else {
            if RUNNING.get() {
                post_moves(&[MOUSE_MOVED]);
            }
            left - 1
        };
        on_main_after(MOVE_AGAIN, move || move_until_over(generation, left));
    }

    /// Ends the session macOS has yet to tell the end of, if there is one, and
    /// calls `then`; it drops nothing any more. By a move, by a button-up
    /// where the cursor is unless the user holds that button, and by an
    /// Escape, in turn until it ended; `tries` were made. Its window has to be
    /// there still: without it nothing ends the session.
    fn end_last(tries: u32, then: impl FnOnce() + Send + 'static) {
        if !RUNNING.get() {
            return then();
        }
        if tries == END_TRIES {
            log("file drag: the last one still goes on");
            return then();
        }
        CURRENT.with(|c| {
            if let Some(c) = c.borrow_mut().as_mut() {
                c.cancelled = true;
            }
        });
        // SAFETY: a plain query.
        let held = unsafe { CGEventSourceButtonState(HID_STATE, LEFT_BUTTON) != 0 };
        match tries % 3 {
            0 => post_moves(&[MOUSE_MOVED]),
            1 if !held => post_moves(&[LEFT_MOUSE_DRAGGED, LEFT_MOUSE_UP]),
            1 => {}
            // SAFETY: plain calls.
            _ => unsafe { post_escape() },
        }
        on_main_after(END_AGAIN, move || end_last(tries + 1, then));
    }

    /// Calls `then` once the last drag is over, or [`HUNG`] after its button
    /// went up, with whether macOS still waits for the program it was let go
    /// over: another drag would take the files from that one.
    fn after_last(then: impl FnOnce(bool) + Send + 'static) {
        let cancelled = CURRENT.with(|c| c.borrow().as_ref().is_some_and(|c| c.cancelled));
        let now = Instant::now();
        let waits = RUNNING.get() && !cancelled && MOVES.waited_for(now);
        if waits && !MOVES.taken_later(now) {
            on_main_after(END_AGAIN, move || after_last(then));
        } else {
            then(waits);
        }
    }

    /// Posts mouse events of these types where the cursor is.
    fn post_moves(types: &[u32]) {
        // SAFETY: plain calls; the events are let go of here and in `post`.
        unsafe {
            let probe = CGEventCreate(null_mut());
            if probe.is_null() {
                return;
            }
            let at = CGEventGetLocation(probe);
            CFRelease(probe as *const c_void);
            for &ty in types {
                post(CGEventCreateMouseEvent(null_mut(), ty, at, LEFT_BUTTON));
            }
        }
    }

    type Restart = Arc<dyn Fn() -> bool + Send + Sync>;

    /// Starts Floe again (see [`restart_with`]).
    static RESTART: Mutex<Option<Restart>> = Mutex::new(None);

    /// Has `restart` start Floe again when a drag does not end whatever is
    /// done: macOS starts no other one in this process then. It is called
    /// while no button or key is down, until it says that it did or will not.
    pub fn restart_with(restart: impl Fn() -> bool + Send + Sync + 'static) {
        *lock(&RESTART) = Some(Arc::new(restart));
    }

    /// Asks for that while a session goes on that nothing ended.
    fn ask_restart() {
        if !RUNNING.get() {
            return;
        }
        let restart = lock(&RESTART).clone();
        if restart.is_some_and(|restart| !nothing_held() || !restart()) {
            on_main_after(RESTART_AGAIN, ask_restart);
        }
    }

    /// Whether no button or key is down, as their devices tell.
    fn nothing_held() -> bool {
        // SAFETY: plain queries.
        unsafe {
            (0..5).all(|b| CGEventSourceButtonState(HID_STATE, b) == 0)
                && (0..128).all(|k| k == CAPS_LOCK || CGEventSourceKeyState(HID_STATE, k) == 0)
        }
    }

    /// Ends the drag without a drop: no operation is allowed any more, the
    /// window goes under the cursor so the button-up lands on it, and an
    /// Escape ends the session.
    ///
    /// # Safety
    /// Main thread only.
    unsafe fn cancel_current() -> Option<u64> {
        let _pool = Pool::new();
        let (window, generation, waiting) = CURRENT.with(|c| {
            let mut c = c.borrow_mut();
            let cur = c.as_mut()?;
            if cur.cancelled {
                return None;
            }
            cur.cancelled = true;
            Some((cur.window, cur.generation, cur.waiting.is_some()))
        })?;
        if waiting {
            // No session yet: the panel goes, nothing to end.
            // SAFETY: on the main thread.
            unsafe { end_current() };
            return None;
        }
        unsafe {
            let frame: NSRect = around(cursor(), COVER_WINDOW).into();
            msg!((); window, c"setFrame:display:", frame => NSRect, 0u8 => u8);
            msg!((); window, c"setIgnoresMouseEvents:", 0u8 => u8);
            post_escape();
        }
        Some(generation)
    }

    /// Presses Escape and lets go of it.
    ///
    /// # Safety
    /// Calls into Quartz.
    unsafe fn post_escape() {
        for down in [true, false] {
            // SAFETY: made here, let go of in `post`.
            unsafe { post(CGEventCreateKeyboardEvent(null_mut(), KEY_ESCAPE, down)) };
        }
    }

    /// Posts `event`, unless it is null, and lets go of it.
    ///
    /// # Safety
    /// `event` is the caller's.
    unsafe fn post(event: *mut c_void) {
        if !event.is_null() {
            // SAFETY: as the caller says.
            unsafe {
                CGEventPost(SESSION_EVENT_TAP, event);
                CFRelease(event as *const c_void);
            }
        }
    }

    /// The macOS drag sink: one `NSDraggingSession` at a time, made and
    /// ended on the main thread.
    pub struct MacDragSink {
        /// Hung up on once the drag begun last is over.
        ending: Option<mpsc::Receiver<()>>,
        /// Set once the drag begun next is called off
        /// ([`DragSink::watch`]).
        off: Arc<AtomicBool>,
    }

    impl MacDragSink {
        pub fn new(log: Log) -> MacDragSink {
            *lock(&LOG) = Some(log);
            // Run once the main thread's loop does (`MAIN_RAN`), so that the
            // first drag already tells a busy loop from none.
            on_main(|| {});
            MacDragSink {
                ending: None,
                off: Arc::default(),
            }
        }

        /// The same, with `stir` to have the mouse move to where it is, as a
        /// drag begins.
        pub fn stirring(log: Log, stir: impl Fn() + Send + 'static) -> MacDragSink {
            *lock(&STIR) = Some(Box::new(stir));
            MacDragSink::new(log)
        }

        /// Puts the panel the drag of `items` starts from under the cursor,
        /// on the main thread.
        fn begin_with(&mut self, items: Items) -> Result<(), String> {
            let (tx, rx) = mpsc::channel();
            let (going, ending) = mpsc::channel();
            self.ending = Some(ending);
            // Set when `begin` gave up waiting, so a late start does not
            // leave a drag nobody follows.
            let abandoned = Arc::new(AtomicBool::new(false));
            {
                let (abandoned, off) = (abandoned.clone(), self.off.clone());
                let begins = move |last_waits: bool| {
                    if abandoned.load(Ordering::Acquire) {
                        return;
                    }
                    if off.load(Ordering::Acquire) {
                        let _ = tx.send(Err("called off".into()));
                        return;
                    }
                    if last_waits {
                        let why = "the last one waits for a program that hangs";
                        let _ = tx.send(Err(why.into()));
                        return;
                    }
                    // The core has the last drag as over: one that goes on is
                    // stuck.
                    end_last(0, move || {
                        ask_restart();
                        // SAFETY: on the main thread.
                        match unsafe { start(items, going, off) } {
                            Ok(generation) => tell_when_shown(generation, Instant::now(), tx),
                            Err(e) => {
                                let _ = tx.send(Err(e));
                            }
                        }
                    });
                };
                on_main(move || after_last(begins));
            }
            let r = rx.recv_timeout(BEGIN_WAIT).or_else(|e| {
                if !MAIN_RAN.load(Ordering::Acquire) {
                    return Err(e);
                }
                log(format!(
                    "file drag: the main thread did not start the drag in {} ms; waiting for it",
                    BEGIN_WAIT.as_millis()
                ));
                rx.recv_timeout(BUSY_BEGIN_WAIT.saturating_sub(BEGIN_WAIT))
            });
            match r {
                Ok(r) => r,
                Err(_) => {
                    abandoned.store(true, Ordering::Release);
                    Err(if MAIN_RAN.load(Ordering::Acquire) {
                        format!(
                            "the main thread did not start the drag in {} s",
                            BUSY_BEGIN_WAIT.as_secs()
                        )
                    } else {
                        "the main thread runs no AppKit event loop".into()
                    })
                }
            }
        }
    }

    impl DragSink for MacDragSink {
        fn press_after_begin(&self) -> bool {
            true
        }

        fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
            self.begin_with(Items::Paths(paths))
        }

        fn streams(&self) -> bool {
            true
        }

        /// Drags the files of `feed` as file promises; `paths` are where
        /// they come in, which the promises do not hand over.
        fn begin_streamed(&mut self, _paths: Vec<PathBuf>, feed: Arc<Feed>) -> Result<(), String> {
            let files = promises(feed.entries())?;
            self.begin_with(Items::Promises(feed, files))
        }

        fn cancel(&mut self) {
            if let Some(refused) = self.cancelling() {
                // The button-up comes right after: the drop must be refused
                // by then.
                let _ = refused.recv_timeout(CANCEL_WAIT);
            }
        }

        /// The view starts the drag from a left press alone, and nothing
        /// says that AppKit ends one when another button goes up.
        fn left_only(&self) -> bool {
            true
        }

        /// Hung up on once the session is over: a button-up before the system
        /// got to the Escape drops, on a target that took the files already.
        fn cancelling(&mut self) -> Option<mpsc::Receiver<()>> {
            let (tx, rx) = mpsc::channel();
            on_main(move || {
                // SAFETY: on the main thread.
                if let Some(generation) = unsafe { cancel_current() } {
                    cleanup_later(generation, 0);
                }
                CURRENT.with(|c| {
                    if let Some(c) = c.borrow_mut().as_mut().filter(|c| c.cancelled) {
                        c.refusals.push(tx);
                    }
                });
            });
            Some(rx)
        }

        fn watch(&mut self, off: Arc<AtomicBool>) {
            self.off = off;
        }

        fn ending(&mut self) -> Option<mpsc::Receiver<()>> {
            self.ending.take()
        }

        fn landing(&mut self, landing: Landing) {
            // After the job that began the drag.
            on_main(move || {
                CURRENT.with(|c| {
                    if let Some(c) = c.borrow_mut().as_mut() {
                        c.landing = Some(landing);
                    }
                });
            });
        }

        /// The press is in: it only takes a busy Mac a while to hand it over.
        fn pressed(&mut self, _button: u8) {
            on_main(|| {
                if let Some(generation) = current() {
                    wait_for_press(generation, PRESS_WAIT_MAX);
                }
            });
        }

        fn dropped(&mut self) {
            on_main(|| {
                if let Some(generation) = current() {
                    wait_for_press(generation, PRESS_WAIT);
                    move_until_over(generation, MOVES_MOST);
                    cleanup_later(generation, CLEANUPS_MOST);
                }
            });
        }
    }

    impl Drop for MacDragSink {
        fn drop(&mut self) {
            on_main(|| {
                // SAFETY: on the main thread.
                unsafe {
                    cancel_current();
                    end_current();
                }
            });
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_view_class_is_a_drag_source() {
            // SAFETY: runtime queries; no window is made.
            unsafe {
                let cls = view_class();
                assert!(!cls.is_null());
                for name in [
                    c"draggingSession:sourceOperationMaskForDraggingContext:",
                    c"draggingSession:endedAtPoint:operation:",
                    c"draggingSession:willBeginAtPoint:",
                    c"draggingSession:movedToPoint:",
                    c"draggingEntered:",
                    c"draggingExited:",
                    c"registerForDraggedTypes:",
                    c"beginDraggingSessionWithItems:event:source:",
                    c"mouseDown:",
                    c"mouseDragged:",
                    c"acceptsFirstMouse:",
                ] {
                    let yes = msg!(u8; cls, c"instancesRespondToSelector:", sel(name) => Sel);
                    assert_ne!(yes, 0, "{name:?}");
                }
            }
        }

        #[test]
        fn a_path_becomes_a_string_and_back() {
            let _pool = Pool::new();
            let path = std::path::Path::new("/tmp/floe incoming/0a/a file.txt");
            // SAFETY: Foundation calls with a pool.
            unsafe {
                let s = path_string(path);
                assert!(!s.is_null());
                let url = msg!(Id; class(c"NSURL"), c"fileURLWithPath:", s => Id);
                let fs = msg!(*const c_char; url, c"fileSystemRepresentation");
                assert_eq!(CStr::from_ptr(fs).to_bytes(), path.as_os_str().as_bytes());
            }
        }

        #[test]
        fn no_main_loop_means_begin_fails_in_time() {
            // Tests run off the main thread, and nothing runs the main
            // queue: `begin` must give up instead of hanging.
            let mut sink = MacDragSink::new(|args| eprintln!("{args}"));
            let at = std::time::Instant::now();
            let r = sink.begin(vec![PathBuf::from("/tmp/x")]);
            assert!(r.is_err());
            assert!(at.elapsed() < BEGIN_WAIT * 3);
        }

        fn file(name: &str, dir: bool) -> clip::files::Entry {
            clip::files::Entry {
                name: name.into(),
                size: 10,
                dir,
                src: None,
                meta: Default::default(),
            }
        }

        #[test]
        fn a_copy_with_a_folder_is_not_promised_and_files_are() {
            let mut sink = MacDragSink::new(|args| eprintln!("{args}"));
            assert!(sink.streams());
            let dir = std::env::temp_dir().join("floe-promise-sink-test");
            let feed = Feed::new(
                1,
                dir.clone(),
                Arc::from(vec![file("d", true), file("d/a", false)]),
            );
            let r = sink.begin_streamed(vec![dir.join("d")], feed);
            assert!(r.as_ref().is_err_and(|e| e.contains("folder")), "{r:?}");
            // Files go on to the main thread, which runs no loop here.
            let feed = Feed::new(2, dir.clone(), Arc::from(vec![file("a.txt", false)]));
            let r = sink.begin_streamed(vec![dir.join("a.txt")], feed);
            assert!(r.as_ref().is_err_and(|e| e.contains("event loop")), "{r:?}");
        }

        #[test]
        fn the_delegate_class_answers_for_promised_files() {
            // SAFETY: runtime queries; no object is made.
            unsafe {
                let cls = delegate_class();
                assert!(!cls.is_null());
                for name in [
                    c"filePromiseProvider:fileNameForType:",
                    c"filePromiseProvider:writePromiseToURL:completionHandler:",
                ] {
                    let yes = msg!(u8; cls, c"instancesRespondToSelector:", sel(name) => Sel);
                    assert_ne!(yes, 0, "{name:?}");
                }
                assert!(!class(c"NSFilePromiseProvider").is_null());
            }
        }

        /// A program that goes on after macOS ended the drag asks for its
        /// files then, and the drag is told as over before.
        #[test]
        fn what_a_hanging_program_may_still_ask_for_is_kept() {
            let feed = || Feed::new(7, std::env::temp_dir(), Arc::from(vec![file("a", false)]));
            let promised = |generation| {
                // SAFETY: an object of its own, let go of with the drag.
                let delegate = unsafe { msg!(Id; delegate_class(), c"new") };
                remember(Kept {
                    generation,
                    delegate: delegate as usize,
                    promised: Arc::new(Promised {
                        feed: feed(),
                        files: Vec::new(),
                        fills: Mutex::default(),
                        queue: Mutex::default(),
                    }),
                    change: 0,
                    landing: None,
                });
                delegate
            };
            let told = Arc::new(AtomicBool::new(false));
            let over = told.clone();
            let landing = Landing::of_no_copy(move || over.store(true, Ordering::Release));
            let (hangs, refuses) = (promised(u64::MAX), promised(u64::MAX - 1));
            keep_on(u64::MAX, Some(landing));
            forget_later(u64::MAX - 1, false);
            assert!(told.load(Ordering::Acquire), "the drag is over");
            assert!(promised_by(refuses).is_none());
            assert!(promised_by(hangs).is_some());
            let waits = || {
                let kept = lock(&PROMISED);
                kept.iter()
                    .any(|k| k.generation == u64::MAX && k.landing.is_some())
            };
            assert!(waits(), "not known yet whether it was taken");
            let earlier = promised(u64::MAX - 2);
            keep_on(u64::MAX - 2, Some(Landing::of_no_copy(|| {})));
            assert!(to_offer(u64::MAX - 2).is_some());
            assert!(to_offer(u64::MAX).is_none(), "the earlier would read it");
            taken_late(earlier);
            assert!(to_offer(u64::MAX).is_some());
            taken_late(hangs);
            assert!(!waits() && promised_by(hangs).is_some());
            assert!(to_offer(u64::MAX).is_none(), "asked for");
            forget(u64::MAX);
            forget(u64::MAX - 2);
        }

        /// The UTF-8 of an `NSString`.
        unsafe fn text(s: Id) -> String {
            unsafe {
                let p = msg!(*const c_char; s, c"UTF8String");
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }

        #[test]
        fn a_file_type_comes_from_the_extension() {
            let _pool = Pool::new();
            // SAFETY: Foundation calls with a pool.
            unsafe {
                assert_eq!(text(file_type("README")), ANY_DATA);
                if !class(c"UTType").is_null() {
                    assert_eq!(text(file_type("a b.txt")), "public.plain-text");
                }
                assert!(!file_type("x.zzz-floe").is_null());
            }
        }

        #[test]
        fn a_cancel_tells_no_error_and_a_failure_tells_why() {
            let _pool = Pool::new();
            // SAFETY: Foundation calls with a pool.
            unsafe {
                let e = ns_error(crate::promise_mac::CANCELLED);
                assert_eq!(msg!(isize; e, c"code"), USER_CANCELLED);
                let e = ns_error("no room left");
                assert_eq!(msg!(isize; e, c"code"), WRITE_UNKNOWN);
                let why = msg!(Id; e, c"localizedDescription");
                assert_eq!(text(why), "no room left");
            }
        }

        #[test]
        fn a_file_url_gives_its_path() {
            let _pool = Pool::new();
            let path = Path::new("/tmp/floe drop/a b.txt");
            // SAFETY: Foundation calls with a pool.
            unsafe {
                let url = msg!(Id; class(c"NSURL"), c"fileURLWithPath:", path_string(path) => Id);
                assert_eq!(url_path(url).as_deref(), Some(path));
                assert_eq!(url_path(null_mut()), None);
            }
        }

        /// A wait for the pasteboard server, as macOS waits for it: a run of the
        /// loop that ends with `signal`, until `came`.
        struct Wait {
            signal: *const c_void,
            came: Cell<bool>,
            mode: *const c_void,
            /// When the answer comes: in the run inside, or this long after.
            late: Option<Duration>,
        }

        #[repr(C)]
        struct SourceContext {
            version: isize,
            info: *mut c_void,
            calls: [*const c_void; 7],
            perform: unsafe extern "C" fn(*mut c_void),
        }

        #[repr(C)]
        struct TimerContext {
            version: isize,
            info: *mut c_void,
            calls: [*const c_void; 3],
        }

        unsafe extern "C" {
            fn CFRunLoopSourceCreate(
                allocator: *const c_void,
                order: isize,
                context: *const SourceContext,
            ) -> *const c_void;
            fn CFRunLoopAddSource(
                run_loop: *const c_void,
                source: *const c_void,
                mode: *const c_void,
            );
            fn CFRunLoopSourceSignal(source: *const c_void);
            fn CFRunLoopSourceInvalidate(source: *const c_void);
            fn CFRunLoopTimerCreate(
                allocator: *const c_void,
                at: f64,
                every: f64,
                flags: usize,
                order: isize,
                call: unsafe extern "C" fn(*const c_void, *mut c_void),
                context: *const TimerContext,
            ) -> *const c_void;
            fn CFRunLoopAddTimer(
                run_loop: *const c_void,
                timer: *const c_void,
                mode: *const c_void,
            );
            fn CFAbsoluteTimeGetCurrent() -> f64;
            fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, after_source: u8) -> i32;
        }

        unsafe extern "C" fn nothing(_info: *mut c_void) {}

        unsafe extern "C" fn kept(_info: *const c_void) {}

        unsafe extern "C" fn answer(_timer: *const c_void, wait: *mut c_void) {
            unsafe {
                let wait = &*(wait as *const Wait);
                wait.came.set(true);
                CFRunLoopSourceSignal(wait.signal);
            }
        }

        /// Calls `call` with `wait` on this thread's loop in `after`.
        unsafe fn on_timer(
            wait: *mut c_void,
            after: Duration,
            call: unsafe extern "C" fn(*const c_void, *mut c_void),
        ) {
            let context = TimerContext {
                version: 0,
                info: wait,
                calls: [null_mut(); 3],
            };
            unsafe {
                let at = CFAbsoluteTimeGetCurrent() + after.as_secs_f64();
                let timer = CFRunLoopTimerCreate(null_mut(), at, 0.0, 0, 0, call, &context);
                let mode = (*(wait as *const Wait)).mode;
                CFRunLoopAddTimer(CFRunLoopGetCurrent(), timer, mode);
                CFRelease(timer);
            }
        }

        /// The drop asks for the name of a file, for which macOS runs the
        /// loop once more, inside the wait.
        unsafe extern "C" fn drop_asks(_timer: *const c_void, wait: *mut c_void) {
            unsafe {
                promise_name(null_mut(), sel(c"x"), null_mut(), null_mut());
                let w = &*(wait as *const Wait);
                match w.late {
                    None => answer(null_mut(), wait),
                    Some(late) => on_timer(wait, late, answer),
                }
                CFRunLoopRunInMode(w.mode, 0.1, 1);
            }
        }

        unsafe extern "C" fn drop_asks_first(
            _observer: *const c_void,
            _activity: usize,
            wait: *mut c_void,
        ) {
            unsafe { drop_asks(null_mut(), wait) };
        }

        /// How long a wait in `mode` lasts, `most` if nothing ends it, that a
        /// drop asks in the middle of: before it sleeps (`first`), or once it
        /// did. The next wait there is not stopped.
        fn wait_with_a_drop(
            mode: &CStr,
            first: bool,
            late: Option<Duration>,
            most: Duration,
        ) -> Duration {
            let _pool = Pool::new();
            // SAFETY: made, used and released on this thread, whose loop runs
            // here only.
            unsafe {
                let source = SourceContext {
                    version: 0,
                    info: null_mut(),
                    calls: [null_mut(); 7],
                    perform: nothing,
                };
                let wait = Wait {
                    signal: CFRunLoopSourceCreate(null_mut(), 0, &source),
                    came: Cell::new(false),
                    mode: ns_string(mode.to_str().unwrap()) as *const c_void,
                    late,
                };
                let info = &raw const wait as *mut c_void;
                let run_loop = CFRunLoopGetCurrent();
                CFRunLoopAddSource(run_loop, wait.signal, wait.mode);
                if first {
                    const BEFORE_TIMERS: usize = 1 << 1;
                    let context = ObserverContext {
                        version: 0,
                        info,
                        retain: null_mut(),
                        release: kept,
                        describe: null_mut(),
                    };
                    let asks = CFRunLoopObserverCreate(
                        null_mut(),
                        BEFORE_TIMERS,
                        0,
                        0,
                        drop_asks_first,
                        &context,
                    );
                    CFRunLoopAddObserver(run_loop, asks, wait.mode);
                    CFRelease(asks);
                } else {
                    on_timer(info, Duration::from_millis(50), drop_asks);
                }
                let t = Instant::now();
                let end = t + most;
                while !wait.came.get() && Instant::now() < end {
                    let left = end.saturating_duration_since(Instant::now());
                    CFRunLoopRunInMode(wait.mode, left.as_secs_f64(), 1);
                }
                let took = t.elapsed();
                assert!(wait.came.get(), "after {took:?}");
                const TIMED_OUT: i32 = 3;
                assert_eq!(CFRunLoopRunInMode(wait.mode, 0.2, 1), TIMED_OUT);
                // Left there, it is equal to that of the next wait, which the
                // loop then does not take.
                CFRunLoopSourceInvalidate(wait.signal);
                CFRelease(wait.signal);
                took
            }
        }

        /// What a wait for the pasteboard server lasts at most here: far more
        /// than one that is seen to end, on a slow Mac too.
        const MOST: Duration = Duration::from_secs(30);

        #[test]
        fn a_wait_for_the_pasteboard_server_sees_its_answer_though_a_drop_asked_in_it() {
            for first in [false, true] {
                let took = wait_with_a_drop(PASTEBOARD_MODE, first, None, MOST);
                assert!(took < MOST / 2, "{first} {took:?}");
            }
        }

        #[test]
        fn a_wait_for_the_pasteboard_server_goes_on_when_a_drop_asked_before_its_answer() {
            let late = Duration::from_millis(600);
            for first in [false, true] {
                let took = wait_with_a_drop(PASTEBOARD_MODE, first, Some(late), MOST);
                assert!(took >= late, "{first} {took:?}");
                assert!(took < MOST / 2, "{first} {took:?}");
            }
        }

        #[test]
        fn a_drop_that_asks_outside_such_a_wait_stops_no_loop() {
            let most = Duration::from_secs(1);
            for first in [false, true] {
                let took = wait_with_a_drop(c"FloeTestMode", first, None, most);
                assert!(took >= most, "{first} {took:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    #[test]
    fn the_window_is_centred_on_the_cursor() {
        assert_eq!(
            around((100.0, 50.0), 4.0),
            CocoaRect {
                x: 98.0,
                y: 48.0,
                w: 4.0,
                h: 4.0
            }
        );
        assert_eq!(
            around((-10.0, 0.0), 64.0),
            CocoaRect {
                x: -42.0,
                y: -32.0,
                w: 64.0,
                h: 64.0
            }
        );
    }

    #[test]
    fn a_button_up_waits_for_the_drag_to_see_the_mouse_there() {
        const LONG: Duration = Duration::from_secs(20);
        const SHORT: Duration = Duration::from_millis(20);
        let at = (300.0, 200.0);
        let moves = Moves::new();
        let none = || unreachable!("no drag goes on");
        assert!(moves.after(at, none, LONG, LONG, || false));
        // It sees none: the button goes up all the same.
        moves.began();
        moves.saw(at, || 1);
        let never = moves.after(at, || (), LONG, SHORT, || true);
        assert!(!never, "that was before");
        // The user's own moves come in between: moved there again.
        let puts = AtomicU32::new(0);
        let put = || match puts.fetch_add(1, Ordering::Relaxed) {
            0 | 1 => moves.saw((240.0, 200.0), || 1),
            3 => moves.saw((260.0, 200.0), || 1),
            _ => moves.saw((300.4, 200.0), || 1),
        };
        assert!(moves.after(at, put, LONG, LONG, || true));
        // There once is not enough: what is there may not be told yet.
        assert_eq!(puts.load(Ordering::Relaxed), 6);
        // The drag ends meanwhile.
        let going = AtomicBool::new(true);
        thread::scope(|s| {
            let put = || {
                s.spawn(|| {
                    thread::sleep(SHORT);
                    going.store(false, Ordering::Release);
                    moves.over();
                });
            };
            assert!(moves.after(at, put, LONG, LONG, || going.load(Ordering::Acquire)));
        });
    }

    /// Before its loop runs a move goes to the window the press went to.
    #[test]
    fn the_mouse_is_moved_for_a_drag_only_once_its_loop_runs() {
        const LONG: Duration = Duration::from_secs(20);
        let at = (300.0, 200.0);
        let moves = Moves::new();
        moves.began();
        moves.next();
        let began = AtomicBool::new(false);
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(30));
                began.store(true, Ordering::Release);
                moves.began();
            });
            let put = || {
                assert!(began.load(Ordering::Acquire), "too early");
                moves.saw(at, || 1);
            };
            assert!(moves.after(at, put, LONG, LONG, || true));
        });
    }

    #[test]
    fn a_button_up_waits_for_nothing_once_the_mouse_is_at_rest() {
        let at = (300.0, 200.0);
        let rest = || moves_at_rest(at);
        assert!(rest().rests((300.4, 200.0)));
        assert!(!rest().rests((340.0, 200.0)), "the last move was not seen");
        let m = rest();
        m.saw(at, || 1);
        assert!(!m.rests(at), "what is there may not have answered yet");
        let m = rest();
        m.goes_in();
        assert!(!m.rests(at), "a move is on its way");
        let m = rest();
        m.goes_in();
        thread::sleep(LATE);
        m.saw(at, || 1);
        thread::sleep(REST);
        assert!(!m.rests(at), "what is there may have forgotten the drag");
        m.saw(at, || 1);
        thread::sleep(REST);
        assert!(!m.rests(at), "the same program");
        m.saw(at, || 2);
        thread::sleep(REST);
        assert!(m.rests(at), "another one hears of the drag from the start");
        let m = rest();
        m.over_own(true);
        assert!(!m.rests(at), "nothing is dropped there");
        let m = Moves::new();
        m.next();
        m.began();
        m.over_own(true);
        thread::sleep(LATE);
        m.over_own(false);
        m.saw(at, || 1);
        thread::sleep(REST);
        assert!(m.rests(at), "the drag's own window took that long");
        m.next();
        assert!(!m.rests(at), "that was the drag before");
    }

    /// A drag whose loop saw the mouse `at` there in time, a while ago.
    fn moves_at_rest(at: (f64, f64)) -> Moves {
        let moves = Moves::new();
        moves.next();
        moves.began();
        moves.saw(at, || 1);
        thread::sleep(REST);
        moves
    }

    #[test]
    fn a_drag_let_go_lately_is_not_stuck() {
        let moves = Moves::new();
        moves.next();
        let now = Instant::now();
        assert!(!moves.waited_for(now), "its button is not up");
        moves.lets_go(false);
        assert!(moves.waited_for(now + HUNG * 16), "macOS waits that long");
        assert!(!moves.waited_for(Instant::now() + STUCK));
        moves.next();
        assert!(!moves.waited_for(now), "another drag");
    }

    #[test]
    fn a_drag_that_ends_long_after_its_button_went_up_may_still_be_taken() {
        let moves = Moves::new();
        moves.next();
        let now = Instant::now();
        assert!(!moves.taken_later(now + HUNG * 9), "its button is not up");
        moves.lets_go(false);
        assert!(!moves.taken_later(Instant::now()), "refused at once");
        assert!(moves.taken_later(Instant::now() + HUNG));
        moves.next();
        assert!(!moves.taken_later(now + HUNG * 9), "another drag");
    }

    /// Where the mouse goes before a slow program took the files, they go.
    #[test]
    fn what_follows_a_drop_waits_for_it_on_a_slow_program_only() {
        const LONG: Duration = Duration::from_secs(20);
        let moves = Moves::new();
        moves.next();
        assert!(moves.drops_next());
        assert!(!moves.drops_there(), "not let go of yet");
        moves.lets_go(false);
        assert!(!moves.drops_next(), "a click while the drop is under way");
        assert!(moves.drops_there(), "what is there has yet to answer");
        moves.saw((300.0, 200.0), || 1);
        assert!(moves.drops_there(), "that was the button-up");
        moves.saw((300.0, 200.0), || 1);
        assert!(!moves.drops_there(), "it was taken for a move alone");
        let from = Instant::now();
        moves.lands(LONG, || true);
        assert!(from.elapsed() < LONG);
        moves.lets_go(true);
        moves.lands(Duration::from_millis(20), || true);
        assert!(from.elapsed() >= Duration::from_millis(20));
        let going = AtomicBool::new(true);
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(20));
                going.store(false, Ordering::Release);
                moves.over();
            });
            moves.lands(LONG, || going.load(Ordering::Acquire));
        });
        assert!(!going.load(Ordering::Acquire) && from.elapsed() < LONG);
        moves.next();
        assert!(moves.drops_next(), "another drag");
    }

    /// What is under the mouse may have forgotten the drag when a move was
    /// seen late: the mouse goes over the drag's own window and off it.
    #[test]
    fn the_mouse_comes_anew_to_what_was_slow_to_answer() {
        const LONG: Duration = Duration::from_secs(20);
        let at = (300.0, 200.0);
        let moves = Moves::new();
        let covered = AtomicBool::new(false);
        let cover = |over| covered.store(over, Ordering::Relaxed);
        let puts = AtomicU32::new(0);
        // The window server takes two moves to know of the window.
        let put = || {
            if puts.fetch_add(1, Ordering::Relaxed) % 3 == 2 {
                moves.over_own(covered.load(Ordering::Relaxed));
            }
            moves.saw(at, || 1);
        };
        moves.next();
        moves.began();
        put();
        // In time: nothing is done.
        puts.store(0, Ordering::Relaxed);
        let none = |_: bool| unreachable!("it was not late");
        assert_eq!(moves.anew(put, none, LONG, || true), Some(0));
        assert_eq!(puts.load(Ordering::Relaxed), 0);
        // Late, as of a move of the user's own: once is enough.
        moves.goes_in();
        thread::sleep(LATE);
        moves.saw(at, || 1);
        assert_eq!(moves.anew(put, cover, LONG, || true), Some(1));
        assert!(!covered.load(Ordering::Relaxed) && !moves.lock().over_own);
        assert_eq!(moves.anew(put, none, LONG, || true), Some(0));
        // The answer to the coming anew is late too: again.
        let slow = AtomicBool::new(true);
        let was = AtomicBool::new(false);
        let put = || {
            let over = covered.load(Ordering::Relaxed);
            let left = was.swap(over, Ordering::Relaxed) && !over;
            moves.over_own(over);
            if left && slow.swap(false, Ordering::Relaxed) {
                thread::sleep(LATE);
            }
            moves.saw(at, || 1);
        };
        moves.lock().late = Some(1);
        assert_eq!(moves.anew(put, cover, LONG, || true), Some(2));
        // The window of the press is still there: only out of the way.
        let gone = |over: bool| {
            assert!(!over);
            cover(over);
        };
        moves.over_own(true);
        assert_eq!(moves.anew(put, gone, LONG, || true), Some(1));
        assert!(!moves.lock().over_own);
        // No answer at all: the button goes up all the same, with the window
        // out of the way.
        moves.lock().late = Some(1);
        let wait = Duration::from_millis(20);
        assert_eq!(moves.anew(|| (), cover, wait, || true), None);
        assert!(!covered.load(Ordering::Relaxed));
        // The drag ended.
        assert!(moves.anew(|| (), cover, LONG, || false).is_some());
        // The next one starts afresh.
        moves.next();
        assert!(moves.lock().late.is_none());
    }

    /// The loop tells of a move before it looks what is there: that the
    /// mouse is over the drag's own window once more comes after the move.
    #[test]
    fn the_mouse_is_off_the_own_window_only_once_the_loop_looked() {
        const LONG: Duration = Duration::from_secs(20);
        let moves = Moves::new();
        moves.next();
        moves.began();
        moves.over_own(true);
        let (to_loop, puts) = mpsc::channel::<()>();
        thread::scope(|s| {
            let moves = &moves;
            let own_loop = s.spawn(move || {
                let mut found = [false, true, false].into_iter();
                for () in puts {
                    moves.saw((300.0, 200.0), || 1);
                    thread::sleep(Duration::from_millis(10));
                    moves.over_own(found.next().unwrap_or(false));
                }
            });
            let put = || to_loop.send(()).unwrap();
            // Once or twice, by whether a slow loop was told of more moves.
            assert!(moves.anew(put, |_| (), LONG, || true).is_some());
            drop(to_loop);
            own_loop.join().unwrap();
            assert!(!moves.lock().over_own, "it was not done looking");
        });
    }

    #[test]
    fn quartz_places_turn_into_cocoa_ones() {
        assert_eq!(flip_point((100.0, 50.0), 1080.0), (100.0, 1030.0));
        assert_eq!(flip_point((0.0, 1080.0), 1080.0), (0.0, 0.0));
        // And back.
        assert_eq!(flip_point((100.0, 1030.0), 1080.0), (100.0, 50.0));
        let main = QuartzRect {
            x: 0.0,
            y: 0.0,
            w: 1920.0,
            h: 1080.0,
        };
        assert_eq!(
            cocoa_rect(main, 1080.0),
            CocoaRect {
                x: 0.0,
                y: 0.0,
                w: 1920.0,
                h: 1080.0
            }
        );
        // Right of the main display, tops lined up, and lower.
        let right = QuartzRect {
            x: 1920.0,
            y: 0.0,
            w: 1280.0,
            h: 1024.0,
        };
        assert_eq!(
            cocoa_rect(right, 1080.0),
            CocoaRect {
                x: 1920.0,
                y: 56.0,
                w: 1280.0,
                h: 1024.0
            }
        );
        // Above it.
        let above = QuartzRect {
            x: 0.0,
            y: -900.0,
            w: 1440.0,
            h: 900.0,
        };
        assert_eq!(cocoa_rect(above, 1080.0).y, 1080.0);
    }

    #[test]
    fn the_drag_starts_over_the_whole_display_of_the_cursor() {
        let right = QuartzRect {
            x: 1920.0,
            y: 0.0,
            w: 1280.0,
            h: 1024.0,
        };
        assert_eq!(
            start_area(Some(right), (2000.0, 500.0), 1080.0),
            CocoaRect {
                x: 1920.0,
                y: 56.0,
                w: 1280.0,
                h: 1024.0
            }
        );
        // No display known, or an empty one: a square at the cursor.
        let empty = QuartzRect { w: 0.0, ..right };
        for display in [None, Some(empty)] {
            assert_eq!(
                start_area(display, (100.0, 50.0), 1080.0),
                around((100.0, 50.0), START_WINDOW)
            );
        }
    }

    #[test]
    fn a_cancelled_drag_offers_nothing() {
        assert_eq!(operations(true), DRAG_NONE);
        assert_eq!(operations(false) & DRAG_COPY, DRAG_COPY);
        assert_ne!(operations(false), DRAG_NONE);
    }

    fn entry(name: &str, size: u64, dir: bool) -> Entry {
        Entry {
            name: name.into(),
            size,
            dir,
            src: None,
            meta: Default::default(),
        }
    }

    #[test]
    fn a_drop_of_many_files_writes_a_few_at_a_time_in_order() {
        use std::sync::{Arc, Mutex};
        const FILES: usize = 300;
        let queue = Arc::new(Mutex::new(Queue::default()));
        // Being written, the most at once, and the order they began in.
        let seen = Arc::new(Mutex::new((0, 0, Vec::new())));
        let mut writers = Vec::new();
        // Asked for from the last to the first, all at once.
        let begin = Arc::new(std::sync::RwLock::new(()));
        let asking = begin.write().unwrap();
        for i in (0..FILES).rev() {
            if !queue.lock().unwrap().add(i, format!("{i}")) {
                continue;
            }
            let (queue, seen, begin) = (queue.clone(), seen.clone(), begin.clone());
            writers.push(std::thread::spawn(move || {
                drop(begin.read().unwrap());
                loop {
                    let mut s = seen.lock().unwrap();
                    let next = queue.lock().unwrap().next();
                    let Some((i, name)) = next else { break };
                    assert_eq!(name, format!("{i}"));
                    s.0 += 1;
                    s.1 = s.1.max(s.0);
                    s.2.push(i);
                    drop(s);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    seen.lock().unwrap().0 -= 1;
                }
            }));
        }
        drop(asking);
        assert_eq!(writers.len(), WRITERS);
        for w in writers {
            w.join().unwrap();
        }
        let (now, most, order) = std::mem::take(&mut *seen.lock().unwrap());
        assert_eq!((now, most <= WRITERS), (0, true), "{most} at once");
        assert_eq!(order, (0..FILES).collect::<Vec<_>>());
        // One asked for after they ended gets a thread again.
        assert!(queue.lock().unwrap().add(0, String::new()));
    }

    #[test]
    fn files_no_thread_can_be_started_for_are_given_back() {
        let mut q = Queue::default();
        assert!(q.add(1, "b") && q.add(0, "a"));
        // Another thread is there for them.
        assert!(q.no_writer().is_empty());
        let left = q.no_writer();
        assert_eq!(left.into_iter().collect::<Vec<_>>(), [(0, "a"), (1, "b")]);
        assert_eq!(q.writers, 0);
    }

    #[test]
    fn files_are_promised_one_each_in_order() {
        let got = promises(&[entry("a.txt", 3, false), entry("big.iso", 9 << 30, false)]);
        assert_eq!(
            got,
            Ok(vec![
                Promise {
                    index: 0,
                    name: "a.txt".into(),
                    size: 3
                },
                Promise {
                    index: 1,
                    name: "big.iso".into(),
                    size: 9 << 30
                },
            ])
        );
    }

    #[test]
    fn a_folder_or_a_bad_name_is_not_promised() {
        let folder = promises(&[
            entry("a.txt", 3, false),
            entry("d", 0, true),
            entry("d/b", 1, false),
        ]);
        assert!(
            folder.as_ref().is_err_and(|e| e.contains("folder")),
            "{folder:?}"
        );
        assert!(promises(&[]).is_err());
        for bad in ["..", "x/y", ""] {
            assert!(promises(&[entry(bad, 1, false)]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_file_is_written_once() {
        let mut f = [Fill::Waiting, Fill::Waiting];
        assert!(fill_asked(&mut f, 1));
        assert!(!fill_asked(&mut f, 1));
        assert!(!fill_asked(&mut f, 2));
        assert_eq!(f, [Fill::Waiting, Fill::Writing]);
        fill_ended(&mut f, 1);
        assert!(!fill_asked(&mut f, 1));
        assert_eq!(f, [Fill::Waiting, Fill::Ended]);
    }

    #[test]
    fn the_copy_stops_with_the_last_file_written_cancelled() {
        let mut f = [Fill::Writing, Fill::Writing, Fill::Waiting];
        // Another is still written: the copy goes on.
        assert!(!fill_cancelled(&mut f, 0));
        assert_eq!(f[0], Fill::Cancelled);
        // Twice, or after it ended: nothing more.
        assert!(!fill_cancelled(&mut f, 0));
        // The last one written: one not asked for does not keep it going.
        assert!(fill_cancelled(&mut f, 1));
        assert_eq!(f, [Fill::Cancelled, Fill::Cancelled, Fill::Waiting]);
        // A cancelled file that then fails stays cancelled.
        fill_ended(&mut f, 1);
        assert_eq!(f[1], Fill::Cancelled);
    }

    #[test]
    fn a_cancel_after_the_file_ended_stops_nothing() {
        let mut f = [Fill::Writing];
        fill_ended(&mut f, 0);
        assert!(!fill_cancelled(&mut f, 0));
        assert_eq!(f, [Fill::Ended]);
        assert!(!fill_cancelled(&mut f, 5));
    }
}
