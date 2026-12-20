//! macOS input capture: a Quartz event tap at the HID level, on a thread of
//! its own that runs the tap in a run loop.
//!
//! While local, mouse moves pass and are only watched for the client side
//! edge. On entering, the cursor is put in the middle of the monitor it
//! entered from and detached from the mouse
//! (`CGAssociateMouseAndMouseCursorPosition`), so it stays there while the
//! mouse keeps reporting moves; each move is taken from the event's delta
//! fields and swallowed, as are buttons, wheel and keys. Leaving attaches the
//! cursor again at the edge it left from.
//!
//! The tap needs the Accessibility permission (Privacy & Security), given to
//! the program or to the terminal it runs in.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use proto::status::Status;
use proto::{BUTTON_LEFT, BUTTON_RIGHT, Msg};

use crate::edge::Rect;
use crate::engine::{Engine, Out};
use crate::layout::{self, Root};
use crate::mac_logic::{
    KEY_CAPS_LOCK, button_of, desktop, engine_key, modifier_down, monitor_at, source_size, wheel_of,
};
use crate::pointer;
use crate::{Capture, CaptureParams, Event, MotionOut, ServerError};

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CGEventRef = *mut c_void;
type CGEventTapProxy = *mut c_void;
type CGDirectDisplayID = u32;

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
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventGetDoubleValueField(event: CGEventRef, field: u32) -> f64;
    fn CGEventGetFlags(event: CGEventRef) -> u64;
    fn CGWarpMouseCursorPosition(point: CGPoint) -> i32;
    fn CGAssociateMouseAndMouseCursorPosition(connected: i32) -> i32;
    fn CGGetActiveDisplayList(max: u32, displays: *mut CGDirectDisplayID, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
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

// CGEventTapLocation, CGEventTapPlacement, CGEventTapOptions.
const HID_EVENT_TAP: u32 = 0;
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
const MOUSE_BUTTON_NUMBER: u32 = 3;
const MOUSE_DELTA_X: u32 = 4;
const MOUSE_DELTA_Y: u32 = 5;
const KEYBOARD_KEYCODE: u32 = 9;
const SCROLL_FIXED_DELTA_AXIS_1: u32 = 93;
const SCROLL_FIXED_DELTA_AXIS_2: u32 = 94;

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

/// How long the run loop waits before the capture thread looks for a stop.
const LOOP_SLICE: f64 = 0.1;
const HOUSEKEEPING_EVERY: Duration = Duration::from_secs(1);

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
    thread: JoinHandle<()>,
}

impl Capture for MacCapture {
    fn stop(self: Box<Self>) {
        self.stop.store(true, Ordering::Release);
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
        Ok(Ok(())) => Ok(Box::new(MacCapture { stop, thread })),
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
    static TAP: Cell<CFMachPortRef> = const { Cell::new(null_mut()) };
    /// Whether this thread hid the cursor and has to show it again.
    static HIDDEN: Cell<bool> = const { Cell::new(false) };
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
    /// The clients next to the server.
    roots: Vec<Root>,
    engine: Engine,
    motion: MotionOut,
    events: mpsc::Sender<Event>,
    out: Vec<Out>,
    monitors: Vec<Rect>,
    stats: Stats,
}

impl Ctx {
    /// Handles one tapped event. Returns true to swallow it.
    ///
    /// # Safety
    /// `event` is the event the tap was called with.
    unsafe fn on_event(&mut self, ty: u32, event: CGEventRef) -> bool {
        let int = |field| unsafe { CGEventGetIntegerValueField(event, field) };
        let out = &mut self.out;
        match ty {
            MOUSE_MOVED | LEFT_MOUSE_DRAGGED | RIGHT_MOUSE_DRAGGED | OTHER_MOUSE_DRAGGED => {
                if self.engine.is_remote() {
                    self.stats.moves += 1;
                    let (dx, dy) = (int(MOUSE_DELTA_X) as i32, int(MOUSE_DELTA_Y) as i32);
                    if dx != 0 || dy != 0 {
                        self.engine.on_raw_motion(dx, dy, out);
                    }
                    return true;
                }
                let p = unsafe { CGEventGetLocation(event) };
                let at = (p.x.floor() as i32, p.y.floor() as i32);
                let Some(desk) = desktop(&self.monitors) else {
                    return false;
                };
                let monitors = &self.monitors;
                let hits =
                    layout::probe(&self.roots, at, desk, monitors, || monitor_at(monitors, at));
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
                let (dx, dy) = wheel_of(a1, a2);
                self.engine.on_wheel(dx, dy, out)
            }
            KEY_DOWN | KEY_UP => {
                let (vk, scan, ext) = engine_key(int(KEYBOARD_KEYCODE) as u16);
                self.engine.on_key(vk, scan, ext, ty == KEY_DOWN, out)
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

    /// Carries out queued outputs; returns what to do with the cursor.
    fn flush(&mut self) -> Option<CursorAction> {
        let mut action = None;
        for out in self.out.drain(..) {
            match out {
                Out::Send(msg) => {
                    let _ = self.events.send(Event::Send(msg));
                }
                Out::Motion(x, y) => self.motion.send(x, y),
                Out::Target(id) => {
                    let _ = self.events.send(Event::Target(id));
                    self.motion.select(id);
                }
                Out::Entered { client, server } => {
                    let _ = self.events.send(Event::Send(Msg::Enter {
                        x: client.0,
                        y: client.1,
                    }));
                    let at = monitor_at(&self.monitors, server).map_or(server, pointer::center);
                    if let Some((w, h)) = source_size(&self.monitors, server) {
                        self.engine.set_source_size(w, h);
                    }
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
                    let _ = self.events.send(Event::Send(Msg::Leave));
                    log!(
                        "leave ({reason:?}): server cursor at ({}, {})",
                        warp.0,
                        warp.1
                    );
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
        let now = monitors();
        if !now.is_empty() && now != self.monitors {
            log_screens(&now);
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

fn point((x, y): (i32, i32)) -> CGPoint {
    CGPoint {
        x: f64::from(x),
        y: f64::from(y),
    }
}

fn apply(action: Option<CursorAction>) {
    // SAFETY: plain calls with values.
    unsafe {
        match action {
            Some(CursorAction::Hold(at)) => {
                CGWarpMouseCursorPosition(point(at));
                CGAssociateMouseAndMouseCursorPosition(0);
                if !HIDDEN.with(|h| h.replace(true)) {
                    CGDisplayHideCursor(CGMainDisplayID());
                }
            }
            Some(CursorAction::Release(to)) => {
                CGWarpMouseCursorPosition(point(to));
                // Also ends the short pause in mouse input that follows a warp.
                CGAssociateMouseAndMouseCursorPosition(1);
                if HIDDEN.with(|h| h.replace(false)) {
                    CGDisplayShowCursor(CGMainDisplayID());
                }
            }
            None => {}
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

unsafe extern "C" fn tap_callback(
    _proxy: CGEventTapProxy,
    ty: u32,
    event: CGEventRef,
    _user: *mut c_void,
) -> CGEventRef {
    if ty == TAP_DISABLED_BY_TIMEOUT || ty == TAP_DISABLED_BY_USER_INPUT {
        let tap = TAP.with(|t| t.get());
        if !tap.is_null() {
            // SAFETY: the tap of this thread, still installed.
            unsafe { CGEventTapEnable(tap, true) };
        }
        log!("macOS turned the event tap off, turned it on again");
        return event;
    }
    // SAFETY: the event the tap was called with.
    let done = with_ctx(|c| (unsafe { c.on_event(ty, event) }, c.flush()));
    match done {
        Some((swallow, action)) => {
            apply(action);
            if swallow { null_mut() } else { event }
        }
        None => event,
    }
}

fn capture_thread(
    p: CaptureParams,
    stop: Arc<AtomicBool>,
    ready: mpsc::SyncSender<Result<(), String>>,
) {
    proto::prio::raise_current_thread("capture");
    let monitors = monitors();
    if monitors.is_empty() {
        let _ = ready.send(Err("no active display".into()));
        return;
    }
    log_screens(&monitors);
    let roots = p.engine.roots();
    CTX.with(|c| {
        *c.borrow_mut() = Some(Ctx {
            roots,
            engine: p.engine,
            motion: p.motion,
            events: p.events,
            out: Vec::new(),
            monitors,
            stats: Stats::default(),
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
    TAP.with(|t| t.set(tap));
    // SAFETY: as above.
    unsafe { CGEventTapEnable(tap, true) };
    let _ = ready.send(Ok(()));
    log!("input capture started");

    let mut next = Instant::now() + HOUSEKEEPING_EVERY;
    while !stop.load(Ordering::Acquire) {
        // SAFETY: runs this thread's run loop, which calls the tap.
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, LOOP_SLICE, 0) };
        if Instant::now() >= next {
            next = Instant::now() + HOUSEKEEPING_EVERY;
            with_ctx(|c| {
                c.refresh_monitors();
                c.log_stats();
            });
            // SAFETY: the tap of this thread.
            unsafe {
                if !CGEventTapIsEnabled(tap) {
                    CGEventTapEnable(tap, true);
                }
            }
        }
    }

    TAP.with(|t| t.set(null_mut()));
    // SAFETY: tears down what was set up above, on the same thread.
    unsafe {
        CGEventTapEnable(tap, false);
        CFRunLoopRemoveSource(run_loop, source, kCFRunLoopCommonModes);
        CFMachPortInvalidate(tap);
        CFRelease(source);
        CFRelease(tap);
    }
    let released = with_ctx(|c| {
        let was_remote = c.engine.is_remote();
        c.engine.release(&mut c.out);
        (was_remote, c.flush())
    });
    CTX.with(|c| c.borrow_mut().take());
    let (was_remote, action) = released.unwrap_or((false, None));
    apply(action);
    if was_remote {
        log!("input capture stopped while remote, local input released");
    } else {
        log!("input capture stopped");
    }
}
