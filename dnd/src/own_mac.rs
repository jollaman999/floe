//! What a mouse of this Mac itself does while a drag that crossed to the
//! server comes to its end here.
//!
//! For macOS the button of that drag stays down until its button-up, which
//! waits for a strip to be told of the drag ([`crate::source::DragSource::crossing`]).
//! A press of the same button meanwhile reaches no program, and the button-up
//! after that ends the drag: on the window the cursor came to since, which gets
//! files that went to the server. So event taps keep what the mouse does with
//! its buttons, and put it in again once the drag is over, in the order and
//! where it was made; its moves go, and the cursor stays on the strip.
//!
//! On a busy Mac a tap comes up only once macOS is through with the events
//! before it. So the one for the buttons is there from when a drag of files is
//! seen that the server makes, and lets all by until it crosses. The one for the
//! moves would hold up those of the drag, and comes with the crossing. There is
//! none at any other time. Without them all is as macOS has it.
//! They are of the kind that may change events: that takes the permission the
//! client has anyway, where one that only listens may need Input Monitoring.

use std::time::{Duration, Instant};

use crate::source::DECLINE_WAIT;

/// How long the button-up of the drag may take to come by, once nothing else
/// is waited for; the drag to be over after that; and what is put in again to
/// come by.
const COMES_BY: Duration = Duration::from_millis(500);

/// What the mouse made meanwhile, until it is put in again.
#[derive(Debug)]
struct Kept<T> {
    /// The mouse's events are kept.
    on: bool,
    /// The events of the buttons: which, and whether it went down.
    waits: Vec<(i64, bool, T)>,
    /// How many are put in again and did not come by yet.
    under_way: usize,
    /// The button-up of the drag went by, and the drag was over after that.
    up: bool,
    over: bool,
    /// When it came to this.
    since: Option<Instant>,
}

impl<T> Kept<T> {
    const fn new() -> Kept<T> {
        Kept {
            on: false,
            waits: Vec::new(),
            under_way: 0,
            up: false,
            over: false,
            since: None,
        }
    }

    /// The drag crossed.
    fn begin(&mut self, now: Instant) {
        *self = Kept {
            on: true,
            since: Some(now),
            ..Kept::new()
        };
    }

    /// The button-up of the drag goes by.
    fn up(&mut self, now: Instant) {
        if self.on && !self.up {
            self.up = true;
            self.since = Some(now);
        }
    }

    /// One put in again comes by.
    fn came_by(&mut self, now: Instant) {
        self.under_way = self.under_way.saturating_sub(1);
        self.since = Some(now);
    }

    /// What is to be put in again at `now`, whether the drag is `over` here or
    /// not. What the mouse made while some is under way comes after that: a
    /// button-up by itself would be in front of its press, which stayed down.
    fn due(&mut self, over: bool, now: Instant) -> Vec<T> {
        if !self.on {
            return Vec::new();
        }
        let waited = self.since.map_or(Duration::ZERO, |t| now - t);
        if !self.up {
            // It went by before the tap was there, or comes no more.
            if waited
                >= if over {
                    COMES_BY
                } else {
                    DECLINE_WAIT + COMES_BY
                }
            {
                self.up(now);
            }
            return Vec::new();
        }
        if self.under_way > 0 {
            if waited < COMES_BY {
                return Vec::new();
            }
            self.missed();
            self.under_way = 0;
        }
        self.over |= over || waited >= COMES_BY;
        if !self.over {
            return Vec::new();
        }
        let due: Vec<T> = self.waits.drain(..).map(|(.., e)| e).collect();
        self.under_way = due.len();
        self.since = Some(now);
        self.on = !due.is_empty();
        due
    }

    /// Events may have gone past the tap: a press whose button-up is not here is
    /// let go of, or it might stay down for good.
    fn missed(&mut self) -> usize {
        let n = self.waits.len();
        let mut ups: Vec<i64> = Vec::new();
        let mut whole: Vec<_> = (self.waits.drain(..).rev())
            .filter(|(button, down, _)| {
                if !down {
                    ups.push(*button);
                    return true;
                }
                let up = ups.iter().position(|b| b == button);
                up.map(|i| ups.swap_remove(i)).is_some()
            })
            .collect();
        whole.reverse();
        self.waits = whole;
        n - self.waits.len()
    }
}

#[cfg(target_os = "macos")]
pub(crate) use imp::OwnMouse;

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::fmt::Arguments;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::Kept;

    type Ref = *mut c_void;
    type Callback = unsafe extern "C" fn(Ref, u32, Ref, *mut c_void) -> Ref;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: u64,
            callback: Callback,
            user_info: *mut c_void,
        ) -> Ref;
        fn CGEventTapEnable(tap: Ref, enable: bool);
        fn CGEventCreateCopy(event: Ref) -> Ref;
        fn CGEventPost(tap: u32, event: Ref);
        fn CGEventGetIntegerValueField(event: Ref, field: u32) -> i64;
        fn CGEventSetIntegerValueField(event: Ref, field: u32, value: i64);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFRunLoopDefaultMode: *const c_void;
        fn CFMachPortCreateRunLoopSource(allocator: *const c_void, port: Ref, order: isize) -> Ref;
        fn CFMachPortInvalidate(port: Ref);
        fn CFRunLoopGetCurrent() -> *const c_void;
        fn CFRunLoopAddSource(run_loop: *const c_void, source: *const c_void, mode: *const c_void);
        fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
        fn CFRelease(cf: *const c_void);
    }

    /// kCGHIDEventTap: in front of where macOS drops the press.
    const HID_EVENT_TAP: u32 = 0;
    /// kCGHeadInsertEventTap, kCGEventTapOptionDefault.
    const HEAD_INSERT: u32 = 0;
    const MAY_CHANGE: u32 = 0;
    /// kCGMouseEventButtonNumber, kCGEventSourceUnixProcessID and
    /// kCGEventSourceUserData.
    const BUTTON_NUMBER: u32 = 3;
    const POSTED_BY: u32 = 41;
    const USER_DATA: u32 = 42;
    /// The CGEventTypes of the buttons going down and up, and of the moves.
    const DOWNS: [u32; 3] = [1, 3, 25];
    const UPS: [u32; 3] = [2, 4, 26];
    const MOVES: [u32; 4] = [5, 6, 7, 27];
    /// kCGEventTapDisabledByTimeout and kCGEventTapDisabledByUserInput.
    const TAP_OFF: [u32; 2] = [0xFFFF_FFFE, 0xFFFF_FFFF];
    /// kCFRunLoopRunHandledSource.
    const HANDLED_SOURCE: i32 = 4;
    /// The tap for the buttons goes only once none went down or up for so long:
    /// one on its way through a tap that goes comes behind the next, or never.
    const QUIET: Duration = Duration::from_millis(150);
    /// How often a tap is looked after: during the drag, and while it ends.
    const LOOK: Duration = Duration::from_millis(50);
    const LOOK_SOON: Duration = Duration::from_millis(5);

    /// A copy of an event.
    struct Event(Ref);
    // SAFETY: a Core Foundation object not bound to a thread, used by one at a
    // time.
    unsafe impl Send for Event {}

    impl Drop for Event {
        fn drop(&mut self) {
            // SAFETY: made by `CGEventCreateCopy`, let go of once.
            unsafe { CFRelease(self.0) };
        }
    }

    type Over = Box<dyn Fn() -> bool + Send>;

    struct Inner {
        kept: Mutex<(Kept<Event>, Option<Over>)>,
        /// [`Kept::on`], for the taps to let an event by without a lock.
        on: AtomicBool,
        /// The tap for the moves is there, and all from before it are through.
        moves: AtomicBool,
        /// On those put in again.
        mark: i64,
        /// How many were, since it began.
        n: AtomicU32,
        /// When a button last went down or up, in ms since `from`.
        from: Instant,
        pressed: AtomicU64,
        /// The drag is over, or there is none any more.
        stop: AtomicBool,
        /// There is no tap for the buttons (any more). Written with `kept`
        /// locked.
        gone: AtomicBool,
        log: fn(Arguments<'_>),
    }

    impl Inner {
        fn kept(&self) -> MutexGuard<'_, (Kept<Event>, Option<Over>)> {
            self.kept.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn on(&self) -> bool {
            self.on.load(Ordering::SeqCst)
        }

        fn now(&self) -> u64 {
            self.from.elapsed().as_millis() as u64
        }

        /// A button went down or up just now, and the next may be on its way.
        fn clicks(&self) -> bool {
            self.now() - self.pressed.load(Ordering::Relaxed) < QUIET.as_millis() as u64
        }

        /// No tap keeps the buttons from now on, nor then the moves.
        fn ends(&self) {
            let _kept = self.kept();
            self.gone.store(true, Ordering::SeqCst);
            self.on.store(false, Ordering::SeqCst);
        }

        /// Puts in again what is due: false when nothing is kept any more.
        fn put_in(&self) -> bool {
            if !self.on() {
                return false;
            }
            let mut kept = self.kept();
            let (kept, over) = &mut *kept;
            let is_over = over.as_ref().is_none_or(|over| over());
            for e in kept.due(is_over, Instant::now()) {
                self.n.fetch_add(1, Ordering::Relaxed);
                // SAFETY: the event is this one's.
                unsafe {
                    CGEventSetIntegerValueField(e.0, USER_DATA, self.mark);
                    CGEventPost(HID_EVENT_TAP, e.0);
                }
            }
            self.on.store(kept.on, Ordering::SeqCst);
            let n = self.n.load(Ordering::Relaxed);
            if !kept.on && n > 0 {
                (self.log)(format_args!(
                    "{n} event(s) of a button here waited for the drag that crossed to end"
                ));
            }
            kept.on
        }

        /// Whether macOS gets the `event` of type `ty`. The drag waits for this:
        /// no lock is taken that is held for long, and none before it crossed.
        ///
        /// # Safety
        /// The event a tap was called with.
        unsafe fn goes(&self, ty: u32, event: Ref) -> bool {
            let (down, up) = (DOWNS.contains(&ty), UPS.contains(&ty));
            if down || up {
                self.pressed.store(self.now(), Ordering::Relaxed);
            }
            if !self.on() {
                return true;
            }
            // SAFETY: as the caller says.
            let field = |f| unsafe { CGEventGetIntegerValueField(event, f) };
            let ours = field(POSTED_BY) == i64::from(std::process::id());
            let again = field(USER_DATA) == self.mark;
            if !(down || up) {
                return ours || again;
            }
            let kept = &mut self.kept().0;
            if again {
                kept.came_by(Instant::now());
            } else if ours {
                if up {
                    kept.up(Instant::now());
                }
            } else {
                // SAFETY: a copy of this one's own.
                let copy = unsafe { CGEventCreateCopy(event) };
                if !copy.is_null() {
                    let button = field(BUTTON_NUMBER);
                    kept.waits.push((button, down, Event(copy)));
                    return false;
                }
            }
            true
        }

        /// macOS had turned the tap `port` off, and it is turned on again here:
        /// events went past it.
        fn on_again(&self, port: Ref) {
            let n = self.kept().0.missed();
            // SAFETY: the tap's own port, on its thread.
            unsafe { CGEventTapEnable(port, true) };
            if n > 0 {
                (self.log)(format_args!(
                    "macOS turned the event tap off: {n} press(es) made here as files crossed are lost"
                ));
            }
        }

        /// Runs a tap for the events of `types` on this thread, as long as
        /// `goes_on`; false when there is none.
        fn run(&self, types: &[u32], goes_on: impl Fn() -> bool) -> bool {
            let mask = types.iter().fold(0u64, |m, t| m | 1 << t);
            // SAFETY: the callback has the signature asked for, and is called on
            // this thread only, in `CFRunLoopRunInMode`, while `tap` lives. All
            // that is made is let go of here.
            unsafe {
                let tap = Tap {
                    inner: self,
                    off: Cell::new(false),
                };
                let user = (&raw const tap).cast_mut().cast();
                let port =
                    CGEventTapCreate(HID_EVENT_TAP, HEAD_INSERT, MAY_CHANGE, mask, came, user);
                if port.is_null() {
                    return false;
                }
                let source = CFMachPortCreateRunLoopSource(null(), port, 0);
                if !source.is_null() {
                    CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopDefaultMode);
                    while goes_on() {
                        let look = if self.on() { LOOK_SOON } else { LOOK };
                        CFRunLoopRunInMode(kCFRunLoopDefaultMode, look.as_secs_f64(), 1);
                        if tap.off.take() {
                            self.on_again(port);
                        }
                    }
                }
                // One that macOS gave the tap already goes nowhere when the port
                // is gone: a button whose button-up that is stays down.
                CGEventTapEnable(port, false);
                while !source.is_null()
                    && CFRunLoopRunInMode(kCFRunLoopDefaultMode, LOOK_SOON.as_secs_f64(), 1)
                        == HANDLED_SOURCE
                {}
                // Takes the source out of the run loop, too.
                CFMachPortInvalidate(port);
                if !source.is_null() {
                    CFRelease(source);
                }
                CFRelease(port);
                !source.is_null()
            }
        }
    }

    /// What a tap is called with.
    struct Tap<'a> {
        inner: &'a Inner,
        /// macOS turned it off.
        off: Cell<bool>,
    }

    unsafe extern "C" fn came(_proxy: Ref, ty: u32, event: Ref, user: *mut c_void) -> Ref {
        // SAFETY: what `run` gave, which outlives the tap.
        let tap = unsafe { &*user.cast::<Tap>() };
        if TAP_OFF.contains(&ty) {
            tap.off.set(true);
            return event;
        }
        // SAFETY: the event the tap was called with.
        if unsafe { tap.inner.goes(ty, event) } {
            event
        } else {
            null_mut()
        }
    }

    /// The tap for the buttons, until this is let go of and nothing is kept.
    pub(crate) struct OwnMouse(Arc<Inner>);

    impl OwnMouse {
        /// A drag of files goes on that the server makes. What is put in again
        /// is marked `mark`.
        pub(crate) fn listen(mark: i64, log: fn(Arguments<'_>)) -> OwnMouse {
            let inner = Arc::new(Inner {
                kept: Mutex::new((Kept::new(), None)),
                on: AtomicBool::new(false),
                moves: AtomicBool::new(false),
                mark,
                n: AtomicU32::new(0),
                from: Instant::now(),
                pressed: AtomicU64::new(0),
                stop: AtomicBool::new(false),
                gone: AtomicBool::new(false),
                log,
            });
            let this = inner.clone();
            let spawned = thread::Builder::new()
                .name("drag-own-buttons".into())
                .spawn(move || {
                    let types = [DOWNS, UPS].concat();
                    // For one crossing at most.
                    let waits = || this.kept().0.since.is_none();
                    let goes_on = || {
                        this.put_in()
                            || waits() && !this.stop.load(Ordering::Relaxed)
                            || this.clicks()
                    };
                    if !this.run(&types, goes_on) {
                        log(format_args!(
                            "no event tap: a click made here as files cross may be lost"
                        ));
                    }
                    this.ends();
                });
            if spawned.is_err() {
                inner.ends();
            }
            OwnMouse(inner)
        }

        /// The drag crossed: what the mouse does is kept until its button-up
        /// went in, and it is `over` here. Nothing is without a tap.
        pub(crate) fn keep(&self, over: impl Fn() -> bool + Send + 'static) {
            {
                let mut kept = self.0.kept();
                if self.0.gone.load(Ordering::SeqCst) {
                    return;
                }
                kept.0.begin(Instant::now());
                kept.1 = Some(Box::new(over));
                self.0.on.store(true, Ordering::SeqCst);
            }
            let this = self.0.clone();
            let _ = thread::Builder::new()
                .name("drag-own-moves".into())
                .spawn(move || {
                    this.run(&MOVES, || {
                        this.moves.store(true, Ordering::SeqCst);
                        this.on()
                    });
                    this.moves.store(false, Ordering::SeqCst);
                });
        }

        /// What the mouse does is kept.
        pub(crate) fn keeps(&self) -> bool {
            self.0.on()
        }

        /// Its moves are as well: those from before are through, and none comes
        /// any more.
        pub(crate) fn keeps_moves(&self) -> bool {
            self.0.moves.load(Ordering::SeqCst)
        }

        /// There is no tap (any more), for another drag neither.
        pub(crate) fn gone(&self) -> bool {
            self.0.gone.load(Ordering::SeqCst)
        }
    }

    impl Drop for OwnMouse {
        fn drop(&mut self) {
            self.0.stop.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Crossed at the time given.
    fn kept(at: Instant) -> Kept<&'static str> {
        let mut k = Kept::new();
        k.begin(at);
        k
    }

    /// The left button went down, or up.
    fn left(k: &mut Kept<&'static str>, down: bool, e: &'static str) {
        k.waits.push((0, down, e));
    }

    #[test]
    fn a_click_made_as_a_drag_ends_goes_in_once_after_it() {
        let t = Instant::now();
        let mut k = kept(t);
        left(&mut k, true, "down");
        left(&mut k, false, "up");
        assert!(k.due(false, t + 100 * MS).is_empty(), "its button-up waits");
        k.up(t + 120 * MS);
        assert!(k.due(false, t + 120 * MS).is_empty(), "it goes on yet");
        assert_eq!(k.due(true, t + 130 * MS), ["down", "up"]);
        assert!(k.on && k.due(true, t + 130 * MS).is_empty());
        k.came_by(t + 131 * MS);
        assert!(k.due(true, t + 131 * MS).is_empty() && k.on);
        k.came_by(t + 131 * MS);
        assert!(k.due(true, t + 131 * MS).is_empty() && !k.on);
        // None was made.
        let mut k = kept(t);
        k.up(t);
        assert!(k.due(true, t).is_empty() && !k.on);
    }

    #[test]
    fn a_button_up_made_while_its_press_is_under_way_comes_after_that() {
        let t = Instant::now();
        let mut k = kept(t);
        left(&mut k, true, "down");
        k.up(t);
        assert_eq!(k.due(true, t), ["down"]);
        left(&mut k, false, "up");
        assert!(k.due(true, t + MS).is_empty(), "it would be in front of it");
        k.came_by(t + 2 * MS);
        assert_eq!(k.due(true, t + 2 * MS), ["up"]);
        k.came_by(t + 3 * MS);
        assert!(k.due(true, t + 3 * MS).is_empty() && !k.on);
    }

    #[test]
    fn a_press_whose_button_up_may_have_been_missed_goes_in_no_more() {
        let t = Instant::now();
        let mut k = kept(t);
        left(&mut k, true, "down 1");
        left(&mut k, false, "up 1");
        k.waits.push((1, true, "right down"));
        left(&mut k, true, "down 2");
        k.waits.push((1, false, "right up"));
        k.missed();
        k.up(t);
        assert_eq!(k.due(true, t), ["down 1", "up 1", "right down", "right up"]);
    }

    #[test]
    fn the_mouse_is_kept_no_longer_than_what_it_waits_for_may_take() {
        let t = Instant::now();
        // The button-up was put in before the tap was there.
        let mut k = kept(t);
        left(&mut k, false, "up");
        assert!(k.due(true, t + COMES_BY).is_empty());
        assert_eq!(k.due(true, t + COMES_BY), ["up"]);
        // And that does not come by.
        assert!(k.due(true, t + 2 * COMES_BY).is_empty() && !k.on);
        // It never comes, nor is the drag over.
        let mut k = kept(t);
        let end = t + DECLINE_WAIT + COMES_BY;
        assert!(k.due(false, end - MS).is_empty() && !k.up);
        assert!(k.due(false, end).is_empty() && k.up);
        assert!(k.due(false, end + COMES_BY).is_empty() && !k.on);
    }
}
