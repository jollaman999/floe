//! macOS input capture: a Quartz event tap at the HID level, on a thread of
//! its own that runs the tap in a run loop.
//!
//! While local, mouse moves pass and are only watched for the client side
//! edge. On entering, the cursor is put in the middle of the monitor it
//! entered from and detached from the mouse
//! (`CGAssociateMouseAndMouseCursorPosition`), so it stays there while the
//! mouse keeps reporting moves; each move is taken from the event's delta
//! fields and swallowed, as are buttons, wheel and keys. Leaving attaches the
//! cursor again at the edge it left from. A thread of its own does this with
//! the cursor ([`Aside`]), so that the tap answers at once.
//!
//! A file drag that comes over from a client is dropped here by the server
//! sink (`dnd::sink_mac`): the capture hands it `Out::SinkStart` and
//! `Out::SinkUp` once the cursor is where the event left it, and so Escape
//! pressed here and the cursor leaving again, which call its drag off. The
//! buttons the sink puts in ([`put_sink_button`]) are posted after this tap,
//! which so does not see them; the release of the real button is swallowed
//! here by the engine and handed to the sink.
//!
//! The tap needs the Accessibility permission (Privacy & Security), given to
//! the program or to the terminal it runs in.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dnd::source_mac::{Click, Pressed, RELEASE_MARK};
use proto::status::Status;
use proto::{BUTTON_LEFT, BUTTON_RIGHT, Msg};

use crate::edge::Rect;
use crate::engine::{Engine, Out};
use crate::layout::{self, Entry, Root};
use crate::mac_logic::{
    Accum, Aside, Holds, Input, Jump, KEY_CAPS_LOCK, LetBy, Off, Put, Quiet, Seen, SinkCall, Stamp,
    Ups, WheelUnits, button_number, button_of, desktop, engine_key, let_go, modifier_down,
    modifiers_down, monitor_at, moves_sink, source_size,
};
use crate::pointer;
use crate::{Capture, CaptureParams, Event, MotionOut, ServerError, SinkSlot};

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type ReconfigurationCallback = unsafe extern "C" fn(CGDirectDisplayID, u32, *mut c_void);
type CGEventRef = *mut c_void;
type CGEventTapProxy = *mut c_void;
type CGDirectDisplayID = u32;

/// `CFRunLoopSourceContext`, all but what a source has to have left null.
#[repr(C)]
struct RunLoopSourceContext {
    unused: [usize; 9],
    perform: unsafe extern "C" fn(*mut c_void),
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

/// Opaque structures only used by address.
#[repr(C)]
struct Opaque {
    _private: [u8; 0],
}

type TapCallback =
    unsafe extern "C" fn(CGEventTapProxy, u32, CGEventRef, *mut c_void) -> CGEventRef;

#[cfg_attr(target_os = "macos", link(name = "CoreGraphics", kind = "framework"))]
unsafe extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: TapCallback,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventTapIsEnabled(tap: CFMachPortRef) -> bool;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventSetLocation(event: CGEventRef, location: CGPoint);
    fn CGEventGetTimestamp(event: CGEventRef) -> u64;
    fn CGEventSourceCreate(state: i32) -> *mut c_void;
    fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: *mut c_void, seconds: f64);
    fn CGEventCreate(source: *mut c_void) -> CGEventRef;
    fn CGEventCreateMouseEvent(
        source: *mut c_void,
        ty: u32,
        position: CGPoint,
        button: u32,
    ) -> CGEventRef;
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CGEventSetType(event: CGEventRef, ty: u32);
    fn CGEventTapPostEvent(proxy: CGEventTapProxy, event: CGEventRef);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventGetDoubleValueField(event: CGEventRef, field: u32) -> f64;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGWarpMouseCursorPosition(point: CGPoint) -> i32;
    fn CGAssociateMouseAndMouseCursorPosition(connected: i32) -> i32;
    fn CGGetActiveDisplayList(max: u32, displays: *mut CGDirectDisplayID, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    fn CGDisplayRegisterReconfigurationCallback(
        callback: ReconfigurationCallback,
        user_info: *mut c_void,
    ) -> i32;
    fn CGDisplayRemoveReconfigurationCallback(
        callback: ReconfigurationCallback,
        user_info: *mut c_void,
    ) -> i32;
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGDisplayHideCursor(display: CGDirectDisplayID) -> i32;
    fn CGDisplayShowCursor(display: CGDirectDisplayID) -> i32;
}

#[cfg_attr(target_os = "macos", link(name = "CoreFoundation", kind = "framework"))]
unsafe extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    static kCFRunLoopDefaultMode: CFStringRef;
    static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: Opaque;
    static kCFTypeDictionaryValueCallBacks: Opaque;
    fn CFMachPortCreateRunLoopSource(
        allocator: CFTypeRef,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFMachPortInvalidate(port: CFMachPortRef);
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRunInMode(mode: CFStringRef, seconds: f64, return_after_source: u8) -> i32;
    fn CFRunLoopStop(rl: CFRunLoopRef);
    fn CFRunLoopWakeUp(rl: CFRunLoopRef);
    fn CFRunLoopSourceCreate(
        allocator: CFTypeRef,
        order: isize,
        context: *mut RunLoopSourceContext,
    ) -> CFRunLoopSourceRef;
    fn CFRunLoopSourceSignal(source: CFRunLoopSourceRef);
    fn CFRunLoopSourceInvalidate(source: CFRunLoopSourceRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: isize,
        key_callbacks: *const Opaque,
        value_callbacks: *const Opaque,
    ) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
}

#[cfg_attr(
    target_os = "macos",
    link(name = "ApplicationServices", kind = "framework")
)]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> u8;
}

unsafe extern "C" {
    fn clock_gettime_nsec_np(clock: u32) -> u64;
    fn mach_absolute_time() -> u64;
}

/// CGEventSourceStateID.
const COMBINED_SESSION_STATE: i32 = 0;
const HID_SYSTEM_STATE: i32 = 1;
/// clockid_t.
const CLOCK_UPTIME_RAW: u32 = 8;

// CGEventTapLocation, CGEventTapPlacement, CGEventTapOptions.
const HID_EVENT_TAP: u32 = 0;
/// kCGSessionEventTap: after the capture's tap, so the events posted there
/// do not come back to it.
const SESSION_EVENT_TAP: u32 = 1;
const HEAD_INSERT_EVENT_TAP: u32 = 0;
const TAP_OPTION_DEFAULT: u32 = 0;

// CGEventType.
const LEFT_MOUSE_DOWN: u32 = 1;
const LEFT_MOUSE_UP: u32 = 2;
const RIGHT_MOUSE_DOWN: u32 = 3;
const RIGHT_MOUSE_UP: u32 = 4;
const MOUSE_MOVED: u32 = 5;
const LEFT_MOUSE_DRAGGED: u32 = 6;
const RIGHT_MOUSE_DRAGGED: u32 = 7;
const KEY_DOWN: u32 = 10;
const KEY_UP: u32 = 11;
const FLAGS_CHANGED: u32 = 12;
const SCROLL_WHEEL: u32 = 22;
const OTHER_MOUSE_DOWN: u32 = 25;
const OTHER_MOUSE_UP: u32 = 26;
const OTHER_MOUSE_DRAGGED: u32 = 27;
const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

// CGEventField.
const MOUSE_CLICK_STATE: u32 = 1;
const MOUSE_BUTTON_NUMBER: u32 = 3;
const MOUSE_DELTA_X: u32 = 4;
const MOUSE_DELTA_Y: u32 = 5;
const KEYBOARD_KEYCODE: u32 = 9;
const SCROLL_FIXED_DELTA_AXIS_1: u32 = 93;
const SCROLL_FIXED_DELTA_AXIS_2: u32 = 94;
const KEYBOARD_AUTOREPEAT: u32 = 8;
const SOURCE_PROCESS: u32 = 41;
const SOURCE_USER_DATA: u32 = 42;

const EVENTS: [u32; 14] = [
    LEFT_MOUSE_DOWN,
    LEFT_MOUSE_UP,
    RIGHT_MOUSE_DOWN,
    RIGHT_MOUSE_UP,
    MOUSE_MOVED,
    LEFT_MOUSE_DRAGGED,
    RIGHT_MOUSE_DRAGGED,
    KEY_DOWN,
    KEY_UP,
    FLAGS_CHANGED,
    SCROLL_WHEEL,
    OTHER_MOUSE_DOWN,
    OTHER_MOUSE_UP,
    OTHER_MOUSE_DRAGGED,
];

/// Seconds of a run that only something coming is to end.
const FOR_GOOD: f64 = 1.0e10;
/// Set in the flags of a display while it is about to be changed: it is the
/// old one yet.
const BEGIN_CONFIGURATION: u32 = 1;
/// What `CFRunLoopRunInMode` returns with nothing to run for, once stopped,
/// and after it handled a source.
const RUN_FINISHED: i32 = 1;
const RUN_STOPPED: i32 = 2;
const RUN_HANDLED_SOURCE: i32 = 4;
/// How many events that wait already the capture takes at most before it goes
/// on to what it was woken for.
const EVENTS_FIRST: usize = 32;
/// How often, and for how long once the tap is on again, the capture looks what
/// went up meanwhile ([`Ctx::up_unseen`]).
const LOOK_EVERY: Duration = Duration::from_millis(100);
const LOOK_FOR: Duration = Duration::from_secs(1);
/// How often the capture wakes with no input.
const HOUSEKEEPING_EVERY: Duration = Duration::from_secs(1);
/// How long at most a click or a turn of the wheel waits for the cursor to be
/// back from a client.
const BACK_WAIT: Duration = Duration::from_millis(300);

/// What to do when the event tap cannot be made.
const ACCESS_HINT: &str = "allow Floe (or the terminal it runs in) under System Settings > \
     Privacy & Security > Accessibility and Input Monitoring, then start it again";

/// What the status says while the needed permission is missing.
const ACCESS_WAIT: &str = "waiting for Accessibility: allow Floe (or the terminal it runs in) \
     under System Settings > Privacy & Security > Accessibility, and Input Monitoring too; it \
     goes on by itself";
/// How often the permission is looked at again while it is missing.
const ACCESS_POLL: Duration = Duration::from_secs(2);

/// Waits for the Accessibility permission the event tap needs (see
/// [`Status::wait_for_permission`]): macOS offers it to the user once, the
/// status says where to turn it on. False when a quit came first.
pub(crate) fn init_process(status: &Status) -> bool {
    let failure = proto::status::Failure::NeedsAccessInput;
    status.wait_for_permission(failure, ACCESS_WAIT, ACCESS_POLL, |prompt| {
        let granted = access_granted(prompt);
        if granted && !prompt {
            log!("Accessibility allowed, going on");
        } else if !granted && prompt {
            log!("{ACCESS_WAIT}");
        }
        granted
    })
}

/// Whether this process may watch and post input; when not and `prompt`,
/// macOS shows its dialog that leads to the setting.
pub(crate) fn access_granted(prompt: bool) -> bool {
    if !prompt {
        // SAFETY: no options: only looks, without the dialog.
        return unsafe { AXIsProcessTrustedWithOptions(null()) } != 0;
    }
    // SAFETY: a dictionary of CF constants, released after the call.
    unsafe {
        let keys = [kAXTrustedCheckOptionPrompt];
        let values = [kCFBooleanTrue];
        let options = CFDictionaryCreate(
            null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        );
        let trusted = AXIsProcessTrustedWithOptions(options) != 0;
        if !options.is_null() {
            CFRelease(options);
        }
        trusted
    }
}

struct MacCapture {
    stop: Arc<AtomicBool>,
    run_loop: Arc<RunLoop>,
    thread: JoinHandle<()>,
}

impl Capture for MacCapture {
    fn stop(self: Box<Self>) {
        self.stop.store(true, Ordering::Release);
        self.run_loop.stop();
        let _ = self.thread.join();
    }
}

pub(crate) fn start_capture(p: CaptureParams) -> Result<Box<dyn Capture>, ServerError> {
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let thread = {
        let stop = stop.clone();
        thread::Builder::new()
            .name("capture".into())
            .spawn(move || capture_thread(p, stop, ready_tx))?
    };
    match ready_rx.recv() {
        Ok(Ok(run_loop)) => Ok(Box::new(MacCapture {
            stop,
            run_loop,
            thread,
        })),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(ServerError::Capture(e))
        }
        Err(_) => {
            let _ = thread.join();
            Err(ServerError::Capture("capture thread exited".into()))
        }
    }
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
    /// The tap of this capture thread, to turn it on again when macOS turns
    /// it off.
    static TAP: RefCell<Option<Tap>> = const { RefCell::new(None) };
    /// Whether this (the cursor's) thread hid the cursor and has to show it
    /// again.
    static HIDDEN: Cell<bool> = const { Cell::new(false) };
    /// What this capture thread has done with the cursor.
    static CURSOR: RefCell<Option<Aside<CursorJob>>> = const { RefCell::new(None) };
}

/// The displays are others, or may be: the capture is to look at them.
static DISPLAYS_CHANGED: AtomicBool = AtomicBool::new(false);
/// The capture to wake for that.
static CAPTURE: Mutex<Option<Arc<RunLoop>>> = Mutex::new(None);

/// macOS calls this on the thread that handles the program's events, for each
/// display before and after a change.
unsafe extern "C" fn displays_change(_display: CGDirectDisplayID, flags: u32, _user: *mut c_void) {
    if flags & BEGIN_CONFIGURATION == 0 {
        DISPLAYS_CHANGED.store(true, Ordering::Release);
        if let Some(capture) = crate::lock(&CAPTURE).as_ref() {
            capture.stop();
        }
    }
}

/// What the tap's own calls are to do: they wait for the window server, as the
/// thread that runs the tap may not.
enum TapJob {
    TurnOn,
    /// Looks whether the tap is on, and where the `monitors` are.
    Look {
        monitors: bool,
    },
}

/// What [`TapJob::Look`] found.
struct Looked {
    off: bool,
    monitors: Option<Vec<Rect>>,
}

/// The tap of this thread as it is looked at and turned on again.
struct Tap {
    off: Arc<Off>,
    jobs: Aside<TapJob>,
    looked: Arc<Mutex<Option<Looked>>>,
    /// A look is not over yet.
    looking: bool,
    /// Since it began the tap is not known to be on or off.
    unknown: bool,
    run_loop: Arc<RunLoop>,
    /// It went off, and [`tap_was_off`] has not seen to that.
    was_off: bool,
    /// When that last did.
    seen_to: Option<Instant>,
}

impl Tap {
    fn new(tap: CFMachPortRef, run_loop: Arc<RunLoop>) -> std::io::Result<Tap> {
        let off = Arc::new(Off::default());
        let this = off.clone();
        let port = Port(tap);
        let wake = run_loop.clone();
        let looked = Arc::new(Mutex::new(None));
        let found = looked.clone();
        let run = move |job| {
            let tap = port.get();
            match job {
                // SAFETY: the tap is there until `finish` returned.
                TapJob::TurnOn => this.turn_on(|| unsafe { CGEventTapEnable(tap, true) }),
                TapJob::Look { monitors: m } => {
                    let now = Looked {
                        // SAFETY: as above.
                        off: unsafe { !CGEventTapIsEnabled(tap) },
                        monitors: m.then(monitors),
                    };
                    *crate::lock(&found) = Some(now);
                }
            }
            wake.stop();
        };
        Ok(Tap {
            off,
            jobs: Aside::new("tap", run, stamp)?,
            looked,
            looking: false,
            unknown: false,
            run_loop,
            was_off: false,
            seen_to: None,
        })
    }

    /// The tap is off: has it turned on again, and does not wait for that.
    fn found_off(&mut self) {
        self.was_off = true;
        self.unknown = false;
        if self.off.found() {
            self.jobs.give(TapJob::TurnOn, Put::Not);
        }
    }

    /// Has the tap looked at, and the `monitors`. False when a look is not
    /// over yet.
    fn look(&mut self, monitors: bool) -> bool {
        if self.looking {
            return false;
        }
        self.looking = true;
        self.unknown = true;
        self.jobs.give(TapJob::Look { monitors }, Put::Not);
        true
    }

    /// What the look found, once it is over.
    fn looked(&mut self) -> Option<Looked> {
        let found = crate::lock(&self.looked).take()?;
        self.looking = false;
        Some(found)
    }
}

/// An event tap, to hand to another thread.
struct Port(CFMachPortRef);
// SAFETY: a tap may be turned on from any thread.
unsafe impl Send for Port {}

impl Port {
    /// A method, so a closure takes the whole `Port`.
    fn get(&self) -> CFMachPortRef {
        self.0
    }
}

/// Sees to what went by the tap once it is on again: `on` when an event came
/// through it, else when the call that turned it on returned.
fn tap_on_again(on: bool) {
    let seen_to = TAP.with(|t| {
        let mut t = t.borrow_mut();
        let Some(t) = t.as_mut() else {
            return false;
        };
        if on {
            t.unknown = false;
        }
        let Some(t) = Some(t).filter(|t| t.was_off && (on || t.off.over())) else {
            return false;
        };
        t.was_off = false;
        t.seen_to = Some(Instant::now());
        // The run going on is to be followed by the short ones of `run_for`.
        t.run_loop.stop();
        true
    });
    if seen_to {
        tap_was_off();
    }
}

/// For how long the capture's run loop is to run: until the next housekeeping,
/// or for less while it is to look what went up as the tap was off.
fn run_for() -> Duration {
    let seen_to = TAP.with(|t| t.borrow().as_ref().and_then(|t| t.seen_to));
    if seen_to.is_some_and(|t| t.elapsed() < LOOK_FOR)
        && with_ctx(|c| c.holds.in_doubt(false)) == Some(true)
    {
        LOOK_EVERY
    } else {
        HOUSEKEEPING_EVERY
    }
}

/// What the cursor's thread is given to do.
enum CursorJob {
    Put(CursorAction),
    Show(bool),
    Calls(Vec<SinkCall>),
}

/// Has the cursor's thread carry out `action`, and `calls` once the cursor is
/// where that puts it. Neither is waited for.
fn have_done(action: Option<CursorAction>, calls: Vec<SinkCall>, sink: &SinkSlot) {
    CURSOR.with(|c| {
        let c = c.borrow();
        let Some(c) = c.as_ref() else {
            hand_on(sink, calls);
            return;
        };
        if let Some(action) = action {
            let (put, show) = match action {
                CursorAction::Hold(_) => (Put::Held, false),
                CursorAction::Release(to) => (Put::Back(to), true),
            };
            c.give(CursorJob::Put(action), put);
            c.give(CursorJob::Show(show), Put::Not);
        }
        if calls.is_empty() {
        } else if c.busy() {
            c.give(CursorJob::Calls(calls), Put::Not);
        } else {
            hand_on(sink, calls);
        }
    });
}

/// The time by both clocks that of an event may be on.
fn stamp() -> Stamp {
    // SAFETY: plain queries.
    unsafe {
        [
            clock_gettime_nsec_np(CLOCK_UPTIME_RAW),
            mach_absolute_time(),
        ]
    }
}

/// What to do with an event made before the cursor was back from a client, so
/// with the place in the middle of the monitor it was held at: true to swallow
/// it. A move let by would take the cursor back there.
///
/// # Safety
/// `event` is the event the tap was called with.
unsafe fn before_back(ty: u32, event: CGEventRef) -> bool {
    CURSOR.with(|c| {
        let c = c.borrow();
        let made = unsafe { CGEventGetTimestamp(event) };
        let Some((c, to)) = c.as_ref().and_then(|c| Some((c, c.late(made)?))) else {
            return false;
        };
        match ty {
            // The mouse did not move the cursor yet.
            MOUSE_MOVED | LEFT_MOUSE_DRAGGED | RIGHT_MOUSE_DRAGGED | OTHER_MOUSE_DRAGGED => {
                with_ctx(|x| {
                    let p = unsafe { CGEventGetLocation(event) };
                    x.jump.own((p.x, p.y), (0.0, 0.0));
                });
                true
            }
            LEFT_MOUSE_DOWN | LEFT_MOUSE_UP | RIGHT_MOUSE_DOWN | RIGHT_MOUSE_UP
            | OTHER_MOUSE_DOWN | OTHER_MOUSE_UP | SCROLL_WHEEL => {
                c.wait_back(BACK_WAIT);
                unsafe { CGEventSetLocation(event, point(to)) };
                false
            }
            _ => false,
        }
    })
}

/// Whether the event is one the drag source put in: to end a drag that
/// crossed to a client, or a move to where the cursor is, for macOS to look
/// again what is there. The engine is not told of it: it had the mouse's own
/// button-up, and a press after that one may be held on the client by now.
///
/// # Safety
/// `event` is an event.
unsafe fn put_in_for_drag(ty: u32, event: CGEventRef) -> bool {
    matches!(ty, MOUSE_MOVED | LEFT_MOUSE_DRAGGED | LEFT_MOUSE_UP)
        && unsafe { CGEventGetIntegerValueField(event, SOURCE_USER_DATA) } == RELEASE_MARK
}

/// Whether an event of type `ty` is a button going down (true) or up; `None`
/// for any other.
fn button_goes(ty: u32) -> Option<bool> {
    match ty {
        LEFT_MOUSE_DOWN | RIGHT_MOUSE_DOWN | OTHER_MOUSE_DOWN => Some(true),
        LEFT_MOUSE_UP | RIGHT_MOUSE_UP | OTHER_MOUSE_UP => Some(false),
        _ => None,
    }
}

/// The move that is to go in before `event` of type `ty`, a button let by
/// (see [`Pressed`]); the caller's to release. Null when none is.
///
/// # Safety
/// `event` is an event.
unsafe fn move_first(pressed: &mut Pressed, ty: u32, event: CGEventRef) -> CGEventRef {
    let Some(down) = button_goes(ty) else {
        return null_mut();
    };
    // SAFETY: as the caller says.
    unsafe {
        let at = CGEventGetLocation(event);
        let number = CGEventGetIntegerValueField(event, MOUSE_BUTTON_NUMBER);
        if pressed.move_first(number as isize, down, (at.x, at.y)) {
            move_to_up(ty, event)
        } else {
            null_mut()
        }
    }
}

/// A move with the button of the button-up `event` of type `ty` held, to
/// where that is; the caller's to release. Null when it cannot be made.
///
/// # Safety
/// `event` is an event.
unsafe fn move_to_up(ty: u32, event: CGEventRef) -> CGEventRef {
    let moved = match ty {
        LEFT_MOUSE_UP => LEFT_MOUSE_DRAGGED,
        RIGHT_MOUSE_UP => RIGHT_MOUSE_DRAGGED,
        _ => OTHER_MOUSE_DRAGGED,
    };
    // SAFETY: as the caller says; the event made is checked.
    unsafe {
        let number = CGEventGetIntegerValueField(event, MOUSE_BUTTON_NUMBER);
        let e =
            CGEventCreateMouseEvent(null_mut(), moved, CGEventGetLocation(event), number as u32);
        if !e.is_null() {
            CGEventSetIntegerValueField(e, MOUSE_BUTTON_NUMBER, number);
            CGEventSetFlags(e, CGEventGetFlags(event));
        }
        e
    }
}

/// Runs `f` on the capture state unless it is missing or already borrowed.
fn with_ctx<R>(f: impl FnOnce(&mut Ctx) -> R) -> Option<R> {
    CTX.with(|c| c.try_borrow_mut().ok()?.as_mut().map(f))
}

/// What to do with the local cursor after an event, done once the state is
/// released.
#[derive(Debug, Clone, Copy)]
enum CursorAction {
    /// Put it at the point and keep it there while the mouse moves.
    Hold((i32, i32)),
    /// Put it at the point and let the mouse move it again.
    Release((i32, i32)),
}

#[derive(Default)]
struct Stats {
    moves: u64,
    motions_logged: u64,
    errors_logged: u64,
}

struct Ctx {
    /// The button pressed last that was not for a client.
    pressed: Pressed,
    /// The buttons macOS saw go down.
    let_by: LetBy,
    /// The buttons and keys held, for when the tap was off.
    holds: Holds,
    /// The clients next to the server.
    roots: Vec<Root>,
    engine: Engine,
    motion: MotionOut,
    events: mpsc::Sender<Event>,
    out: Vec<Out>,
    monitors: Vec<Rect>,
    /// The monitors are to be looked at once it is quiet: a client had the
    /// cursor since, and macOS may not have told of a change.
    monitors_due: bool,
    /// The monitors as last looked at, until that is taken up.
    found_monitors: Option<Vec<Rect>>,
    /// When to ask whether the tap is still on.
    quiet: Quiet,
    /// The fractions of the mouse deltas not sent yet, while remote.
    moves: Accum,
    /// Tells the mouse's moves from the cursor being put elsewhere.
    jump: Jump,
    /// The same of the wheel.
    wheel: WheelUnits,
    stats: Stats,
    /// Drops here the files of a drag from a client, if this server can.
    sink: SinkSlot,
    /// Calls for the sink, handed on once the cursor is put where the event
    /// left it.
    sink_out: Vec<SinkCall>,
}

impl Ctx {
    /// Keeps what is held. Lets go first of what went up while the tap was
    /// off, once the event tells.
    ///
    /// # Safety
    /// `event` is the event the tap was called with.
    unsafe fn follow_holds(&mut self, ty: u32, event: CGEventRef) {
        let int = |field| unsafe { CGEventGetIntegerValueField(event, field) };
        let at = unsafe { CGEventGetTimestamp(event) };
        let of = match ty {
            KEY_DOWN | KEY_UP => {
                let key = Input::Key(int(KEYBOARD_KEYCODE) as u16);
                Some((key, ty == KEY_DOWN))
            }
            FLAGS_CHANGED => {
                let key = int(KEYBOARD_KEYCODE) as u16;
                modifier_down(key, unsafe { CGEventGetFlags(event) })
                    .map(|down| (Input::Key(key), down))
            }
            _ => button_goes(ty).map(|down| (Input::Button(int(MOUSE_BUTTON_NUMBER)), down)),
        };
        if self.holds.in_doubt(of.is_none() && ty != SCROLL_WHEEL) {
            let seen = Seen {
                from: int(SOURCE_PROCESS),
                at,
                drag: match ty {
                    MOUSE_MOVED => Some(None),
                    LEFT_MOUSE_DRAGGED | RIGHT_MOUSE_DRAGGED | OTHER_MOUSE_DRAGGED => {
                        Some(Some(int(MOUSE_BUTTON_NUMBER)))
                    }
                    _ => None,
                },
                flags: unsafe { CGEventGetFlags(event) },
                of: of.map(|(input, down)| {
                    let again = ty == KEY_DOWN && int(KEYBOARD_AUTOREPEAT) != 0;
                    (input, down && !again)
                }),
            };
            let up = self.holds.gone(&seen);
            self.went_up(up);
        }
        if let Some((input, down)) = of {
            self.holds.goes(input, down, int(SOURCE_PROCESS), at);
        }
    }

    /// Lets go of what [`UPS`] has as up since, while the tap was off.
    fn up_unseen(&mut self) {
        let up = self.holds.up_unseen(stamp(), &crate::lock(&UPS));
        self.went_up(up);
    }

    /// The button-ups and key releases `up`, which the tap did not see.
    fn went_up(&mut self, up: Vec<Input>) {
        if up.is_empty() {
            return;
        }
        *crate::lock(&UP_AT) = None;
        log!(
            "let go of {} held while the event tap was off",
            match up.len() {
                1 => "a button or key".to_string(),
                n => format!("{n} buttons or keys"),
            }
        );
        let_go(up, &mut self.engine, &mut self.let_by, &mut self.out);
    }

    /// Handles one tapped event. Returns true to swallow it.
    ///
    /// # Safety
    /// `event` is the event the tap was called with.
    unsafe fn on_event(&mut self, ty: u32, event: CGEventRef) -> bool {
        let int = |field| unsafe { CGEventGetIntegerValueField(event, field) };
        let out = &mut self.out;
        if button_goes(ty) == Some(false) {
            // Let go of on a client, it went up at no place here: a drag gone
            // on to there ends over its own window, where the cursor is held.
            let here = !self.engine.is_remote();
            *crate::lock(&UP_AT) = here.then(|| unsafe { CGEventGetLocation(event) });
        }
        match ty {
            MOUSE_MOVED | LEFT_MOUSE_DRAGGED | RIGHT_MOUSE_DRAGGED | OTHER_MOUSE_DRAGGED => {
                let p = unsafe { CGEventGetLocation(event) };
                let delta = unsafe {
                    (
                        CGEventGetDoubleValueField(event, MOUSE_DELTA_X),
                        CGEventGetDoubleValueField(event, MOUSE_DELTA_Y),
                    )
                };
                let (dx, dy) = self.jump.own((p.x, p.y), delta);
                if self.engine.is_remote() {
                    self.stats.moves += 1;
                    let (dx, dy) = self.moves.take(dx, dy);
                    if dx != 0 || dy != 0 {
                        self.engine.on_fine_motion(dx, dy, out);
                    }
                    return true;
                }
                let hits = hits(&self.roots, &self.monitors, p);
                if !hits.is_empty() {
                    let (down, all) = modifiers_down(unsafe { CGEventGetFlags(event) });
                    self.engine.sync_keys(all, down);
                }
                self.engine.on_local_move(&hits, out)
            }
            LEFT_MOUSE_DOWN => self.engine.on_button(BUTTON_LEFT, true, out),
            LEFT_MOUSE_UP => self.engine.on_button(BUTTON_LEFT, false, out),
            RIGHT_MOUSE_DOWN => self.engine.on_button(BUTTON_RIGHT, true, out),
            RIGHT_MOUSE_UP => self.engine.on_button(BUTTON_RIGHT, false, out),
            OTHER_MOUSE_DOWN | OTHER_MOUSE_UP => match button_of(int(MOUSE_BUTTON_NUMBER)) {
                Some(b) => self.engine.on_button(b, ty == OTHER_MOUSE_DOWN, out),
                None => self.engine.is_remote(),
            },
            SCROLL_WHEEL => {
                let (a1, a2) = unsafe {
                    (
                        CGEventGetDoubleValueField(event, SCROLL_FIXED_DELTA_AXIS_1),
                        CGEventGetDoubleValueField(event, SCROLL_FIXED_DELTA_AXIS_2),
                    )
                };
                let (dx, dy) = self.wheel.take(a1, a2);
                self.engine.on_wheel(dx, dy, out)
            }
            KEY_DOWN | KEY_UP => {
                let keycode = int(KEYBOARD_KEYCODE) as u16;
                let (vk, scan, ext) = engine_key(keycode);
                // The tap sees no keys while a password is typed.
                if !self.engine.is_remote() {
                    let (down, all) = modifiers_down(unsafe { CGEventGetFlags(event) });
                    self.engine.sync_keys(all, down);
                }
                let swallow = self.engine.on_key(vk, scan, ext, ty == KEY_DOWN, out);
                if let Some(call) =
                    SinkCall::of_key(keycode, ty == KEY_DOWN, self.engine.is_remote())
                {
                    self.sink_out.push(call);
                }
                swallow
            }
            FLAGS_CHANGED => {
                let keycode = int(KEYBOARD_KEYCODE) as u16;
                let (vk, scan, ext) = engine_key(keycode);
                if keycode == KEY_CAPS_LOCK {
                    // One event for each press, turning the lock on or off:
                    // the client gets a whole press.
                    let down = self.engine.on_key(vk, scan, ext, true, out);
                    let up = self.engine.on_key(vk, scan, ext, false, out);
                    return down || up;
                }
                let flags = unsafe { CGEventGetFlags(event) };
                match modifier_down(keycode, flags) {
                    Some(down) => self.engine.on_key(vk, scan, ext, down, out),
                    None => self.engine.is_remote(),
                }
            }
            _ => self.engine.is_remote(),
        }
    }

    /// Lets a file drag that rests on an edge go over once it is reported
    /// (see [`Engine::files_told`]), the cursor still being there.
    fn files_told(&mut self) -> Option<CursorAction> {
        if self.engine.files_told(&mut self.out)
            && let Some(at) = cursor_at()
        {
            let hits = hits(&self.roots, &self.monitors, at);
            self.engine.on_local_move(&hits, &mut self.out);
        }
        // Asked for every time the run loop comes back.
        if self.out.is_empty() {
            return None;
        }
        self.flush()
    }

    /// Carries out queued outputs; returns what to do with the cursor.
    fn flush(&mut self) -> Option<CursorAction> {
        let mut action = None;
        for out in self.out.drain(..) {
            if let Some(call) = SinkCall::of(&out) {
                self.sink_out.push(call);
            }
            match out {
                Out::Send(msg) => {
                    self.motion.put(msg, &self.events);
                }
                Out::Motion(x, y, frac) => self.motion.send(x, y, frac),
                Out::Target(id) => {
                    let _ = self.events.send(Event::Target(id));
                    self.motion.select(id);
                }
                Out::Entered { client, server } => {
                    let enter = Msg::Enter {
                        x: client.0,
                        y: client.1,
                    };
                    self.motion.put(enter, &self.events);
                    let at = monitor_at(&self.monitors, server).map_or(server, pointer::center);
                    if let Some((w, h)) = source_size(&self.monitors, server) {
                        self.engine.set_source_size(w, h);
                    }
                    self.moves = Accum::default();
                    self.jump.put(at);
                    self.wheel = WheelUnits::default();
                    log!(
                        "enter: server ({}, {}) -> client ({}, {}), cursor held at ({}, {})",
                        server.0,
                        server.1,
                        client.0,
                        client.1,
                        at.0,
                        at.1
                    );
                    action = Some(CursorAction::Hold(at));
                }
                Out::Left { reason, warp } => {
                    self.motion.put(Msg::Leave, &self.events);
                    log!(
                        "leave ({reason:?}): server cursor at ({}, {})",
                        warp.0,
                        warp.1
                    );
                    self.monitors_due = true;
                    action = Some(CursorAction::Release(warp));
                }
                Out::SinkStart { .. } | Out::SinkUp(_) => {}
            }
        }
        action
    }

    /// Picks up a changed monitor layout while local.
    fn refresh_monitors(&mut self) {
        if self.engine.is_remote() {
            return;
        }
        let Some(now) = self.found_monitors.take() else {
            return;
        };
        if !now.is_empty() && now != self.monitors {
            log_screens(&now);
            self.engine.set_monitors(&now);
            self.monitors = now;
        }
    }

    /// At most one line per second, only while something happens and only
    /// when verbose logging is on.
    fn log_stats(&mut self) {
        let motions = self.motion.sent() - self.stats.motions_logged;
        let errors = self.motion.send_errors() - self.stats.errors_logged;
        let moves = self.stats.moves;
        self.stats = Stats {
            moves: 0,
            motions_logged: self.motion.sent(),
            errors_logged: self.motion.send_errors(),
        };
        if (motions == 0 && moves == 0 && errors == 0) || !proto::status::verbose() {
            return;
        }
        let at = self
            .engine
            .virtual_cursor()
            .map(|(x, y)| format!(", client cursor ({x}, {y})"))
            .unwrap_or_default();
        log!("current rate {motions} Hz (mouse events {moves}/s, send errors {errors}){at}");
    }
}

/// Hands the calls in `calls` on to the sink, if there is one.
fn hand_on(sink: &SinkSlot, calls: Vec<SinkCall>) {
    if calls.is_empty() {
        return;
    }
    if let Some(sink) = crate::lock(sink).clone() {
        for call in calls {
            call.hand_on(&*sink);
        }
    }
}

/// The mouse event of `button` (`BUTTON_*`) going down or up at the cursor,
/// as a click.
///
/// # Safety
/// The event returned is the caller's to release.
unsafe fn sink_button_event(
    button: u8,
    down: bool,
    at: Option<CGPoint>,
) -> Result<CGEventRef, String> {
    let number = button_number(button).ok_or_else(|| format!("no macOS button {button}"))?;
    let ty = match (number, down) {
        (0, true) => LEFT_MOUSE_DOWN,
        (0, false) => LEFT_MOUSE_UP,
        (1, true) => RIGHT_MOUSE_DOWN,
        (1, false) => RIGHT_MOUSE_UP,
        (_, true) => OTHER_MOUSE_DOWN,
        (_, false) => OTHER_MOUSE_UP,
    };
    unsafe {
        let at = at
            .or_else(cursor_at)
            .ok_or("cannot read where the cursor is")?;
        let e = CGEventCreateMouseEvent(null_mut(), ty, at, number as u32);
        if e.is_null() {
            return Err("cannot make the mouse event".into());
        }
        CGEventSetIntegerValueField(e, MOUSE_BUTTON_NUMBER, number);
        CGEventSetIntegerValueField(e, MOUSE_CLICK_STATE, 1);
        Ok(e)
    }
}

/// Whether the left button is in down for the server sink's drag.
static SINK_LEFT: AtomicBool = AtomicBool::new(false);

/// Longest the button-up of the sink's drag waits for the drag to see where
/// the mouse is ([`dnd::sink_mac::see_move`]), and as long again for what is
/// there to answer. The calls for the sink wait as long, behind it; the
/// capture goes on.
const SEE_MOVE_WAIT: Duration = Duration::from_secs(3);

/// Where the mouse button that went up last did, until [`went_up_at`] asks.
static UP_AT: Mutex<Option<CGPoint>> = Mutex::new(None);

/// Where the button of the sink's drag went up, as its event has it: what the
/// system says of the cursor is behind the moves the tap just let by. `None`
/// when no event told of it.
pub(crate) fn went_up_at() -> Option<proto::Spot> {
    crate::lock(&UP_AT).take().map(|p| proto::Spot {
        x: p.x.floor() as i32,
        y: p.y.floor() as i32,
        ..Default::default()
    })
}

/// Puts `button` (`BUTTON_*`) in down or up at `at`, or where the cursor is,
/// for the server sink's drag: posted after the capture's tap, which so lets
/// it by.
pub(crate) fn put_sink_button(
    button: u8,
    down: bool,
    at: Option<(i32, i32)>,
) -> Result<(), String> {
    let left = button == BUTTON_LEFT;
    // SAFETY: the events are posted and released here.
    unsafe {
        let e = sink_button_event(button, down, at.map(point))?;
        if left && !down {
            let move_there = || {
                let m = move_to_up(LEFT_MOUSE_UP, e);
                if !m.is_null() {
                    CGEventPost(SESSION_EVENT_TAP, m);
                    CFRelease(m);
                }
            };
            let at = CGEventGetLocation(e);
            if !dnd::sink_mac::see_move((at.x, at.y), move_there, SEE_MOVE_WAIT) {
                log!("file drag from a client: it saw no move before its button goes up");
            }
        }
        if left {
            SINK_LEFT.store(down, Ordering::Release);
        }
        CGEventPost(SESSION_EVENT_TAP, e);
        CFRelease(e);
    }
    Ok(())
}

/// Makes a move with a button held one of the left button where the sink's
/// drag is to see it ([`moves_sink`]).
///
/// # Safety
/// `event`, of type `ty`, is the event the tap was called with, and let by.
unsafe fn for_sink(ty: u32, event: CGEventRef) {
    // SAFETY: as the caller says.
    unsafe {
        let drag = matches!(ty, RIGHT_MOUSE_DRAGGED | OTHER_MOUSE_DRAGGED)
            .then(|| CGEventGetIntegerValueField(event, MOUSE_BUTTON_NUMBER));
        let put_in = SINK_LEFT.load(Ordering::Acquire);
        if moves_sink(drag, put_in, dnd::sink_mac::carrying()) {
            CGEventSetType(event, LEFT_MOUSE_DRAGGED);
            CGEventSetIntegerValueField(event, MOUSE_BUTTON_NUMBER, 0);
        }
    }
    if matches!(
        ty,
        MOUSE_MOVED | LEFT_MOUSE_DRAGGED | RIGHT_MOUSE_DRAGGED | OTHER_MOUSE_DRAGGED
    ) {
        dnd::sink_mac::move_goes_in();
    }
}

/// Where the cursor is; `None` when that cannot be read.
fn cursor_at() -> Option<CGPoint> {
    // SAFETY: the event is made and released here.
    unsafe {
        let probe = CGEventCreate(null_mut());
        if probe.is_null() {
            return None;
        }
        let at = CGEventGetLocation(probe);
        CFRelease(probe);
        Some(at)
    }
}

/// The borders the cursor is at with `p`, the ones to clients.
fn hits(roots: &[Root], monitors: &[Rect], p: CGPoint) -> Vec<Entry> {
    let at = (p.x.floor() as i32, p.y.floor() as i32);
    let Some(desk) = desktop(monitors) else {
        return Vec::new();
    };
    layout::probe(roots, at, desk, monitors, || monitor_at(monitors, at))
}

/// The run loop of a thread, for another thread to end its run.
struct RunLoop {
    run_loop: CFRunLoopRef,
    /// Ends the run from within. `CFRunLoopStop` from another thread is lost
    /// between two runs, this is there for the next one.
    end: CFRunLoopSourceRef,
}

// SAFETY: both are retained, and may be told on any thread.
unsafe impl Send for RunLoop {}
// SAFETY: as above.
unsafe impl Sync for RunLoop {}

unsafe extern "C" fn end_run(_info: *mut c_void) {
    // SAFETY: called by the run loop of this thread.
    unsafe { CFRunLoopStop(CFRunLoopGetCurrent()) };
}

impl RunLoop {
    /// That of the calling thread.
    fn current() -> RunLoop {
        let mut context = RunLoopSourceContext {
            unused: [0; 9],
            perform: end_run,
        };
        // SAFETY: the context is copied; both are let go of when this is
        // dropped.
        unsafe {
            let run_loop = CFRetain(CFRunLoopGetCurrent()).cast_mut();
            let end = CFRunLoopSourceCreate(null(), 0, &raw mut context);
            CFRunLoopAddSource(run_loop, end, kCFRunLoopCommonModes);
            RunLoop { run_loop, end }
        }
    }

    /// Ends the run the thread is in, or the next one if it is in none.
    fn stop(&self) {
        // SAFETY: both retained by this.
        unsafe {
            CFRunLoopSourceSignal(self.end);
            CFRunLoopWakeUp(self.run_loop);
        }
    }
}

impl Drop for RunLoop {
    fn drop(&mut self) {
        // SAFETY: retained in `current` and not used after.
        unsafe {
            CFRunLoopSourceInvalidate(self.end);
            CFRelease(self.end);
            CFRelease(self.run_loop);
        }
    }
}

fn point((x, y): (i32, i32)) -> CGPoint {
    CGPoint {
        x: f64::from(x),
        y: f64::from(y),
    }
}

/// While this is there, the mouse moves the cursor at once after
/// `CGWarpMouseCursorPosition`: macOS holds the cursor for 0.25 s after it
/// otherwise, also when the mouse is attached to the cursor again. Only a
/// source of the session's state does this, not one of the hardware's.
struct NoPause(*mut c_void);

impl NoPause {
    fn new() -> NoPause {
        // SAFETY: a source of our own, released when this is dropped.
        unsafe {
            let source = CGEventSourceCreate(COMBINED_SESSION_STATE);
            if source.is_null() {
                log!("the cursor will stand still for a moment when it comes back");
            } else {
                CGEventSourceSetLocalEventsSuppressionInterval(source, 0.0);
            }
            NoPause(source)
        }
    }
}

impl Drop for NoPause {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: created in `new` and used nowhere else.
            unsafe { CFRelease(self.0) };
        }
    }
}

fn apply(action: CursorAction) {
    // SAFETY: plain calls with values.
    unsafe {
        match action {
            CursorAction::Hold(at) => {
                CGWarpMouseCursorPosition(point(at));
                CGAssociateMouseAndMouseCursorPosition(0);
            }
            CursorAction::Release(to) => {
                CGWarpMouseCursorPosition(point(to));
                CGAssociateMouseAndMouseCursorPosition(1);
            }
        }
    }
}

/// Hides the cursor or shows it again.
fn show_cursor(show: bool) {
    if HIDDEN.with(|h| h.replace(!show)) == show {
        // SAFETY: plain calls, one to show for each one to hide.
        unsafe {
            if show {
                CGDisplayShowCursor(CGMainDisplayID());
            } else {
                CGDisplayHideCursor(CGMainDisplayID());
            }
        }
    }
}

fn rect(r: CGRect) -> Rect {
    let (left, top) = (r.origin.x.floor() as i32, r.origin.y.floor() as i32);
    Rect {
        left,
        top,
        right: left + r.size.width.round() as i32,
        bottom: top + r.size.height.round() as i32,
    }
}

/// The active displays, in global display points (origin at the top left of
/// the main display).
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
        // SAFETY: display ids from the list.
        .map(|id| rect(unsafe { CGDisplayBounds(*id) }))
        .filter(|r| r.width() > 0 && r.height() > 0)
        .collect()
}

fn log_screens(monitors: &[Rect]) {
    for (i, r) in monitors.iter().enumerate() {
        log!(
            "monitor {i}: ({}, {})-({}, {}) {}x{}",
            r.left,
            r.top,
            r.right,
            r.bottom,
            r.width(),
            r.height()
        );
    }
    if let Some(d) = crate::mac_logic::desktop(monitors) {
        log!(
            "desktop: ({}, {})-({}, {})",
            d.left,
            d.top,
            d.right,
            d.bottom
        );
    }
}

/// The tap was off, and is on again: lets go of the keys that may have gone up
/// meanwhile. The run loop does so with the mouse buttons and modifiers that did, as
/// [`UPS`] has them, or the next event tells (see [`Holds`]).
///
/// A key held on the client is let go of whether it is up or not, since
/// nothing tells: the auto repeat of the last one pressed has it down again.
fn tap_was_off() {
    let done = with_ctx(|c| {
        let up = c.holds.tap_was_off(stamp(), |key| {
            let (vk, scan, ext) = engine_key(key);
            match c.engine.key_on_client(vk, scan, ext) {
                Some(true) => true,
                // SAFETY: a plain query. macOS saw this one go down.
                Some(false) => unsafe { !CGEventSourceKeyState(HID_SYSTEM_STATE, key) },
                None => false,
            }
        });
        c.went_up(up);
        (c.flush(), std::mem::take(&mut c.sink_out), c.sink.clone())
    });
    if let Some((action, calls, sink)) = done {
        have_done(action, calls, &sink);
    }
}

/// When the mouse buttons and modifiers last went up, as [`listen_ups`] hears.
static UPS: Mutex<Ups> = Mutex::new(Ups::new());

/// Notes in [`UPS`] which mouse buttons and modifiers go up, until `stop`.
/// macOS turns the capture's tap off when an answer is late, as on a busy Mac;
/// one let go of then would stay held here until the next event. This tap is asked
/// for nothing but that, on a thread of its own that waits for nothing. It
/// lets every event by, yet is of the kind that may change them: that takes
/// the permission the other one has, where a tap that only listens may need
/// Input Monitoring too, and would hear nothing without it. The thread wakes
/// for such an event alone, and for the run loop `told` gets being stopped.
fn listen_ups(stop: &AtomicBool, told: mpsc::Sender<Arc<RunLoop>>) {
    let mask = [LEFT_MOUSE_UP, RIGHT_MOUSE_UP, OTHER_MOUSE_UP, FLAGS_CHANGED];
    let mask = mask.iter().fold(0u64, |m, t| m | (1u64 << t));
    // SAFETY: the callback matches the signature the tap calls; no user data.
    // Everything made is let go of on this thread.
    unsafe {
        let tap = CGEventTapCreate(
            HID_EVENT_TAP,
            HEAD_INSERT_EVENT_TAP,
            TAP_OPTION_DEFAULT,
            mask,
            ups_callback,
            null_mut(),
        );
        if tap.is_null() {
            log!("no second event tap: a button let go of while the first is off is up later");
            return;
        }
        let source = CFMachPortCreateRunLoopSource(null(), tap, 0);
        if !source.is_null() {
            let run_loop = CFRunLoopGetCurrent();
            CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes);
            let this = Arc::new(RunLoop::current());
            match Tap::new(tap, this.clone()) {
                Ok(on_again) => TAP.with(|t| *t.borrow_mut() = Some(on_again)),
                Err(e) => log!("the second event tap is not turned on again: {e}"),
            }
            CGEventTapEnable(tap, true);
            let _ = told.send(this);
            while !stop.load(Ordering::Acquire)
                && CFRunLoopRunInMode(kCFRunLoopDefaultMode, FOR_GOOD, 0) != RUN_FINISHED
            {
            }
            if let Some(tap) = TAP.with(|t| t.borrow_mut().take()) {
                tap.jobs.finish();
            }
            CFRunLoopRemoveSource(run_loop, source, kCFRunLoopCommonModes);
            CFRelease(source);
        }
        CFMachPortInvalidate(tap);
        CFRelease(tap);
    }
}

unsafe extern "C" fn ups_callback(
    _proxy: CGEventTapProxy,
    ty: u32,
    event: CGEventRef,
    _user: *mut c_void,
) -> CGEventRef {
    if ty == TAP_DISABLED_BY_TIMEOUT || ty == TAP_DISABLED_BY_USER_INPUT {
        TAP.with(|t| t.borrow_mut().as_mut().map(Tap::found_off));
        return event;
    }
    // SAFETY: the event the tap was called with.
    unsafe {
        let int = |field| CGEventGetIntegerValueField(event, field);
        let input = if ty == FLAGS_CHANGED {
            let key = int(KEYBOARD_KEYCODE) as u16;
            if modifier_down(key, CGEventGetFlags(event)) != Some(false) {
                return event;
            }
            Input::Key(key)
        } else {
            Input::Button(int(MOUSE_BUTTON_NUMBER))
        };
        let (from, at) = (int(SOURCE_PROCESS), CGEventGetTimestamp(event));
        crate::lock(&UPS).add(input, from, at);
    }
    event
}

unsafe extern "C" fn tap_callback(
    proxy: CGEventTapProxy,
    ty: u32,
    event: CGEventRef,
    _user: *mut c_void,
) -> CGEventRef {
    if ty == TAP_DISABLED_BY_TIMEOUT || ty == TAP_DISABLED_BY_USER_INPUT {
        let found = TAP.with(|t| t.borrow_mut().as_mut().map(Tap::found_off));
        if found.is_some() {
            log!("macOS turned the event tap off, turning it on again");
        }
        return event;
    }
    tap_on_again(true);
    let button = button_goes(ty).map(|down| {
        // SAFETY: the event the tap was called with.
        let number = unsafe { CGEventGetIntegerValueField(event, MOUSE_BUTTON_NUMBER) };
        (number, down)
    });
    with_ctx(|c| c.quiet.event(button));
    // SAFETY: as above.
    if unsafe { before_back(ty, event) } {
        return null_mut();
    }
    // SAFETY: as above.
    if unsafe { put_in_for_drag(ty, event) } {
        return event;
    }
    // SAFETY: as above.
    let done = with_ctx(|c| {
        unsafe { c.follow_holds(ty, event) };
        let mut swallow = unsafe { c.on_event(ty, event) };
        if let Some(down) = button_goes(ty) {
            let number = unsafe { CGEventGetIntegerValueField(event, MOUSE_BUTTON_NUMBER) };
            swallow = c.let_by.swallows(number, down, swallow);
            // Of a button whose press goes on from a strip: posted there.
            if !(down && swallow) {
                let at = unsafe { CGEventGetLocation(event) };
                swallow |= c.pressed.waits(Click {
                    button: number as isize,
                    down,
                    at: (at.x, at.y),
                    clicks: unsafe { CGEventGetIntegerValueField(event, MOUSE_CLICK_STATE) },
                    flags: unsafe { CGEventGetFlags(event) },
                });
            }
        }
        let action = c.flush();
        let calls = std::mem::take(&mut c.sink_out);
        let first = if swallow {
            null_mut()
        } else {
            unsafe { move_first(&mut c.pressed, ty, event) }
        };
        (swallow, action, calls, c.sink.clone(), first)
    });
    match done {
        Some((swallow, action, calls, sink, first)) => {
            have_done(action, calls, &sink);
            if !first.is_null() {
                // SAFETY: the proxy the tap was called with; made above.
                unsafe {
                    CGEventTapPostEvent(proxy, first);
                    CFRelease(first);
                }
            }
            if swallow {
                return null_mut();
            }
            // SAFETY: as above.
            unsafe { for_sink(ty, event) };
            event
        }
        None => event,
    }
}

fn capture_thread(
    p: CaptureParams,
    stop: Arc<AtomicBool>,
    ready: mpsc::SyncSender<Result<Arc<RunLoop>, String>>,
) {
    proto::prio::raise_current_thread("capture");
    let monitors = monitors();
    if monitors.is_empty() {
        let _ = ready.send(Err("no active display".into()));
        return;
    }
    log_screens(&monitors);
    let roots = p.engine.roots();
    let sink = p.sink.clone();
    let mut engine = p.engine;
    engine.set_monitors(&monitors);
    let this = Arc::new(RunLoop::current());
    let wake = this.clone();
    engine.wake_with(move || wake.stop());
    CTX.with(|c| {
        *c.borrow_mut() = Some(Ctx {
            pressed: Pressed::default(),
            let_by: LetBy::default(),
            holds: Holds::default(),
            roots,
            engine,
            motion: p.motion,
            events: p.events,
            out: Vec::new(),
            monitors,
            // For a change before macOS was asked to tell of them.
            monitors_due: true,
            found_monitors: None,
            quiet: Quiet::default(),
            moves: Accum::default(),
            jump: Jump::default(),
            wheel: WheelUnits::default(),
            stats: Stats::default(),
            sink: p.sink,
            sink_out: Vec::new(),
        })
    });
    let mask = EVENTS.iter().fold(0u64, |m, t| m | (1u64 << t));
    // SAFETY: the callback matches the signature the tap calls; no user data.
    let tap = unsafe {
        CGEventTapCreate(
            HID_EVENT_TAP,
            HEAD_INSERT_EVENT_TAP,
            TAP_OPTION_DEFAULT,
            mask,
            tap_callback,
            null_mut(),
        )
    };
    if tap.is_null() {
        CTX.with(|c| c.borrow_mut().take());
        let _ = ready.send(Err(format!("cannot tap input: {ACCESS_HINT}")));
        return;
    }
    // SAFETY: the tap is valid until invalidated below, on this thread.
    let (run_loop, source) = unsafe {
        let source = CFMachPortCreateRunLoopSource(null(), tap, 0);
        let run_loop = CFRunLoopGetCurrent();
        if !source.is_null() {
            CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes);
        }
        (run_loop, source)
    };
    if source.is_null() {
        // SAFETY: created above and not used elsewhere.
        unsafe {
            CFMachPortInvalidate(tap);
            CFRelease(tap);
        }
        CTX.with(|c| c.borrow_mut().take());
        let _ = ready.send(Err("CFMachPortCreateRunLoopSource failed".into()));
        return;
    }
    let to = sink.clone();
    let _no_pause = NoPause::new();
    let run = move |job| {
        // Once: a second call on the thread changes nothing.
        proto::prio::raise_current_thread("cursor");
        match job {
            CursorJob::Put(action) => apply(action),
            CursorJob::Show(show) => show_cursor(show),
            CursorJob::Calls(calls) => hand_on(&to, calls),
        }
    };
    let threads = Aside::new("cursor", run, stamp)
        .and_then(|cursor| Ok((cursor, Tap::new(tap, this.clone())?)));
    match threads {
        Ok((cursor, on_again)) => {
            CURSOR.with(|c| *c.borrow_mut() = Some(cursor));
            TAP.with(|t| *t.borrow_mut() = Some(on_again));
        }
        Err(e) => {
            // SAFETY: created above and not used elsewhere.
            unsafe {
                CFMachPortInvalidate(tap);
                CFRelease(source);
                CFRelease(tap);
            }
            CTX.with(|c| c.borrow_mut().take());
            let _ = ready.send(Err(format!("cannot start the capture's threads: {e}")));
            return;
        }
    }
    // SAFETY: as above.
    unsafe { CGEventTapEnable(tap, true) };
    DISPLAYS_CHANGED.store(false, Ordering::Release);
    *crate::lock(&CAPTURE) = Some(this.clone());
    // SAFETY: the callback matches the signature it is called with, and takes
    // no user data.
    let err = unsafe { CGDisplayRegisterReconfigurationCallback(displays_change, null_mut()) };
    if err != 0 {
        log!("macOS does not tell of changed displays (error {err})");
    }
    let _ = ready.send(Ok(this));
    log!("input capture started");
    let (until, (told, ups_loop)) = (stop.clone(), mpsc::channel());
    let ups = thread::Builder::new()
        .name("button-ups".into())
        .spawn(move || listen_ups(&until, told))
        .inspect_err(|e| log!("cannot start the thread that hears of button-ups: {e}"));

    let mut next = Instant::now() + HOUSEKEEPING_EVERY;
    // Said once: without the permission the tap stays off.
    let mut said_off = false;
    while !stop.load(Ordering::Acquire) {
        // SAFETY: runs this thread's run loop, which calls the tap.
        let run = |seconds, one| unsafe {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, seconds, u8::from(one))
        };
        // Has the events that wait already handled.
        let take_waiting = || {
            for _ in 0..EVENTS_FIRST {
                if !matches!(run(0.0, true), RUN_HANDLED_SOURCE | RUN_STOPPED) {
                    break;
                }
            }
        };
        if run(run_for().as_secs_f64(), false) == RUN_STOPPED {
            // Woken, as for a file drag the source reported. What came before
            // it goes first: the button may be up already, or the edge left.
            take_waiting();
        }
        if Instant::now() >= next {
            next = Instant::now() + HOUSEKEEPING_EVERY;
            let asks = with_ctx(|c| {
                c.log_stats();
                c.quiet.asks().then_some(c.monitors_due)
            });
            if let Some(Some(due)) = asks {
                let looks = TAP.with(|t| {
                    let mut t = t.borrow_mut();
                    t.as_mut().is_some_and(|t| !t.was_off && t.look(due))
                });
                if looks && due {
                    with_ctx(|c| c.monitors_due = false);
                }
            }
        }
        let looked = TAP.with(|t| t.borrow_mut().as_mut().and_then(Tap::looked));
        if let Some(looked) = looked {
            if looked.monitors.is_some() {
                with_ctx(|c| c.found_monitors = looked.monitors);
            }
            // An event since, or word of macOS, says more.
            let off = looked.off && TAP.with(|t| t.borrow().as_ref().is_some_and(|t| t.unknown));
            if off {
                // The event the tap was too late for still waits here, and
                // is older than what went up since. Handled after that, a
                // key it repeats would be down for good.
                take_waiting();
            }
            // macOS may have told the callback by now.
            let found = TAP.with(|t| {
                let mut t = t.borrow_mut();
                t.as_mut().filter(|t| off && !t.was_off).map(Tap::found_off)
            });
            if found.is_some() && !said_off {
                log!("the event tap was found off, turning it on again");
            }
            said_off = off;
        }
        // After every run above: one of them may have been what it ended.
        tap_on_again(false);
        if DISPLAYS_CHANGED.load(Ordering::Acquire) {
            // Before the look, for a change during it to have another.
            TAP.with(|t| {
                if let Some(t) = t.borrow_mut().as_mut().filter(|t| !t.looking) {
                    DISPLAYS_CHANGED.store(false, Ordering::Release);
                    t.look(true);
                }
            });
        }
        if let Some((action, calls)) = with_ctx(|c| {
            c.refresh_monitors();
            c.up_unseen();
            let action = c.files_told();
            (action, std::mem::take(&mut c.sink_out))
        }) {
            have_done(action, calls, &sink);
        }
    }

    // SAFETY: as it was registered.
    unsafe { CGDisplayRemoveReconfigurationCallback(displays_change, null_mut()) };
    crate::lock(&CAPTURE).take();
    // The callback finds it gone.
    if let Some(tap) = TAP.with(|t| t.borrow_mut().take()) {
        tap.jobs.finish();
    }
    // SAFETY: tears down what was set up above, on the same thread.
    unsafe {
        CGEventTapEnable(tap, false);
        CFRunLoopRemoveSource(run_loop, source, kCFRunLoopCommonModes);
        CFMachPortInvalidate(tap);
        CFRelease(source);
        CFRelease(tap);
    }
    if let (Ok(ups), Ok(run_loop)) = (ups, ups_loop.recv()) {
        // Again until it ends: a stop before its run began ends nothing.
        while !ups.is_finished() {
            run_loop.stop();
            thread::sleep(Duration::from_millis(1));
        }
    }
    let released = with_ctx(|c| {
        let was_remote = c.engine.is_remote();
        c.engine.release(&mut c.out);
        let action = c.flush();
        (was_remote, action, std::mem::take(&mut c.sink_out))
    });
    CTX.with(|c| c.borrow_mut().take());
    let (was_remote, action, calls) = released.unwrap_or((false, None, Vec::new()));
    have_done(action, calls, &sink);
    if let Some(cursor) = CURSOR.with(|c| c.borrow_mut().take()) {
        cursor.finish();
    }
    // The engine no longer swallows the release of the sink's drag button.
    if let Some(sink) = crate::lock(&sink).clone() {
        sink.stop();
    }
    if was_remote {
        log!("input capture stopped while remote, local input released");
    } else {
        log!("input capture stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{BUTTON_FORWARD, BUTTON_MIDDLE};

    #[cfg_attr(target_os = "macos", link(name = "CoreGraphics", kind = "framework"))]
    unsafe extern "C" {
        fn CGEventGetType(event: CGEventRef) -> u32;
    }

    #[test]
    fn a_sink_button_is_a_click_of_that_button_at_the_cursor() {
        let cases = [
            (BUTTON_LEFT, true, LEFT_MOUSE_DOWN, 0),
            (BUTTON_LEFT, false, LEFT_MOUSE_UP, 0),
            (BUTTON_RIGHT, true, RIGHT_MOUSE_DOWN, 1),
            (BUTTON_RIGHT, false, RIGHT_MOUSE_UP, 1),
            (BUTTON_MIDDLE, true, OTHER_MOUSE_DOWN, 2),
            (BUTTON_FORWARD, false, OTHER_MOUSE_UP, 4),
        ];
        for (button, down, ty, number) in cases {
            // SAFETY: made and released here; nothing is posted.
            unsafe {
                let e = sink_button_event(button, down, None).unwrap();
                assert_eq!(CGEventGetType(e), ty, "button {button} down {down}");
                assert_eq!(CGEventGetIntegerValueField(e, MOUSE_BUTTON_NUMBER), number);
                assert_eq!(CGEventGetIntegerValueField(e, MOUSE_CLICK_STATE), 1);
                CFRelease(e);
            }
        }
        // SAFETY: fails before making anything.
        assert!(unsafe { sink_button_event(0, true, None) }.is_err());
        // SAFETY: as above.
        unsafe {
            let e = sink_button_event(BUTTON_LEFT, false, Some(point((-7, 30)))).unwrap();
            let at = CGEventGetLocation(e);
            assert_eq!((at.x, at.y), (-7.0, 30.0), "where it is told to");
            CFRelease(e);
        }
    }

    #[test]
    fn another_thread_ends_the_run_of_the_capture_s_run_loop() {
        // SAFETY: runs the run loop of the calling thread.
        let run = |seconds| unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, seconds, 0) };
        let (tx, rx) = mpsc::channel();
        let (go, told) = mpsc::channel();
        let thread = thread::spawn(move || {
            let this = Arc::new(RunLoop::current());
            // No one is there to end it.
            let quiet = run(0.02);
            tx.send(this.clone()).unwrap();
            // Told while it does not run.
            told.recv().unwrap();
            let since = Instant::now();
            let (ended, took) = (run(20.0), since.elapsed());
            let again = run(0.02);
            tx.send(this).unwrap();
            (quiet, ended, took, again, run(20.0), since.elapsed())
        });
        let other = rx.recv().unwrap();
        other.stop();
        go.send(()).unwrap();
        // And while it runs.
        rx.recv().unwrap();
        thread::sleep(Duration::from_millis(50));
        other.stop();
        let (quiet, ended, took, again, ended_again, both) = thread.join().unwrap();
        assert_ne!(quiet, RUN_STOPPED);
        assert_eq!(ended, RUN_STOPPED);
        assert!(took < Duration::from_secs(10), "{took:?}");
        assert_ne!(again, RUN_STOPPED, "one stop ends one run");
        assert_eq!(ended_again, RUN_STOPPED);
        assert!(both < Duration::from_secs(15), "{both:?}");
        // The thread is gone, its run loop is still there to be told.
        other.stop();
    }

    #[test]
    fn the_move_before_a_button_up_is_made_of_it() {
        const OPTION: u64 = 0x8_0000;
        for (ty, moved, number) in [
            (LEFT_MOUSE_UP, LEFT_MOUSE_DRAGGED, 0),
            (RIGHT_MOUSE_UP, RIGHT_MOUSE_DRAGGED, 1),
            (OTHER_MOUSE_UP, OTHER_MOUSE_DRAGGED, 4),
        ] {
            // SAFETY: made and released here; nothing is posted.
            unsafe {
                let up = CGEventCreateMouseEvent(null_mut(), ty, point((9, 5)), number);
                assert!(!up.is_null());
                CGEventSetFlags(up, OPTION);
                // No press came to a strip.
                assert!(move_first(&mut Pressed::default(), ty, up).is_null());
                let e = move_to_up(ty, up);
                assert!(!e.is_null());
                let at = CGEventGetLocation(e);
                assert_eq!((CGEventGetType(e), at.x, at.y), (moved, 9.0, 5.0));
                assert_eq!(
                    CGEventGetIntegerValueField(e, MOUSE_BUTTON_NUMBER),
                    i64::from(number)
                );
                assert_eq!(CGEventGetFlags(e) & OPTION, OPTION);
                CFRelease(e);
                CFRelease(up);
            }
        }
    }

    #[test]
    fn only_what_is_marked_as_put_in_for_a_drag_goes_by_the_engine() {
        let cases = [
            (LEFT_MOUSE_UP, RELEASE_MARK, true),
            (LEFT_MOUSE_DRAGGED, RELEASE_MARK, true),
            // The move that has macOS look again.
            (MOUSE_MOVED, RELEASE_MARK, true),
            // The mouse's own, and a click that goes on from a strip.
            (LEFT_MOUSE_UP, 0, false),
            (LEFT_MOUSE_DRAGGED, 0, false),
            (MOUSE_MOVED, 0, false),
            (LEFT_MOUSE_UP, RELEASE_MARK - 1, false),
            (LEFT_MOUSE_UP, RELEASE_MARK - 2, false),
            // No press is put in.
            (LEFT_MOUSE_DOWN, RELEASE_MARK, false),
        ];
        for (ty, mark, by) in cases {
            // SAFETY: made and released here; nothing is posted.
            unsafe {
                let e = CGEventCreateMouseEvent(null_mut(), ty, point((5, 5)), 0);
                assert!(!e.is_null());
                CGEventSetIntegerValueField(e, SOURCE_USER_DATA, mark);
                assert_eq!(put_in_for_drag(ty, e), by, "type {ty} mark {mark:#x}");
                CFRelease(e);
            }
        }
    }
}
