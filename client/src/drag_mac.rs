//! macOS drag sink: starts a native drag of the received files at the
//! cursor, so the program under it gets them when the button goes up.
//!
//! `begin` puts a small borderless, non-activating panel under the cursor
//! and returns; the core then injects the drag's button-down
//! ([`DragSink::press_after_begin`]), which lands on the panel, and its view
//! starts an `NSDraggingSession` from that mouse-down, with one file URL
//! dragging item for each path (the drag image is the file's icon). The
//! injected moves carry the drag; the injected button-up drops it where the
//! cursor is. `cancel` ends the drag without a drop: the source allows no
//! operation any more, the panel moves under the cursor (no program gets the
//! button-up there) and an Escape ends the session.
//!
//! AppKit windows and drags live on the main thread and its event loop: the
//! work is sent there through the main dispatch queue, and the main thread
//! has to run `server::pump_main` (or another AppKit event loop).
//!
//! The parts that need no macOS calls are outside `imp`, so their tests run
//! on every platform.

/// The size of the window the drag starts from, in points: the press lands
/// on it.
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

/// What the drag offers the program under the cursor: a copy, or nothing
/// once it is cancelled (so the button-up that follows drops nothing).
fn operations(cancelled: bool) -> usize {
    if cancelled {
        DRAG_NONE
    } else {
        DRAG_COPY | DRAG_GENERIC
    }
}

#[cfg(target_os = "macos")]
pub(crate) use imp::MacDragSink;

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::RefCell;
    use std::ffi::{CStr, c_char, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::ptr::null_mut;
    use std::sync::Arc;
    use std::sync::Once;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::{COVER_WINDOW, CocoaRect, ICON, START_WINDOW, around, operations};
    use crate::drag::DragSink;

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

    // Linked for the classes used by name (NSWindow, NSDraggingItem, ...).
    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreateKeyboardEvent(source: *mut c_void, key: u16, down: bool) -> *mut c_void;
        fn CGEventPost(tap: u32, event: *mut c_void);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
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
    /// kCGHIDEventTap, where the injector posts too.
    const HID_EVENT_TAP: u32 = 0;
    /// The class of the view the drag starts from.
    const VIEW_CLASS: &CStr = c"FloeDragSourceView";
    /// How long `begin` waits for the main thread to start the drag.
    const BEGIN_WAIT: Duration = Duration::from_secs(1);
    /// How long `cancel` waits for the main thread to refuse the drop.
    const CANCEL_WAIT: Duration = Duration::from_millis(500);
    /// How long after a drop or cancel the window goes even when the session
    /// did not say it ended, and how long it waits for the press after
    /// `begin`.
    const CLEANUP_AFTER: Duration = Duration::from_secs(5);

    /// BOOL in a method type encoding.
    #[cfg(target_arch = "aarch64")]
    const BOOL_ENC: &CStr = c"B@:@";
    #[cfg(not(target_arch = "aarch64"))]
    const BOOL_ENC: &CStr = c"c@:@";

    fn log(msg: impl AsRef<str>) {
        eprintln!("{} client: {}", crate::APP, msg.as_ref());
    }

    /// The drag going on, on the main thread.
    struct Current {
        window: Id,
        view: Id,
        /// The paths to drag, until the press starts the session.
        waiting: Option<Vec<PathBuf>>,
        cancelled: bool,
        /// Tells this drag from a later one for the delayed cleanup.
        generation: u64,
    }

    thread_local! {
        static CURRENT: RefCell<Option<Current>> = const { RefCell::new(None) };
        static GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    type Job = Box<dyn FnOnce() + Send>;

    unsafe extern "C" fn run_job(ctx: *mut c_void) {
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
        let current = CURRENT.with(|c| {
            let mut c = c.borrow_mut();
            if c.as_ref().is_some_and(|c| c.view == this) {
                c.take()
            } else {
                None
            }
        });
        if let Some(cur) = current {
            if cur.cancelled {
                log("file drag cancelled");
            } else if operation == 0 {
                log("file drag ended without a drop");
            } else {
                log("file drag dropped");
            }
            // SAFETY: on the main thread; the window of the drag that ended.
            unsafe { close(cur.window) };
        }
    }

    /// The press (or a first move with it) on the panel: starts the drag
    /// from it.
    unsafe extern "C" fn mouse_down(this: Id, _sel: Sel, event: Id) {
        let paths = CURRENT.with(|c| {
            let mut c = c.borrow_mut();
            let cur = c.as_mut().filter(|c| c.view == this && !c.cancelled)?;
            cur.waiting.take().map(|p| (p, cur.window))
        });
        let Some((paths, window)) = paths else {
            return;
        };
        // SAFETY: on the main thread, inside the event.
        if let Err(e) = unsafe { start_session(this, window, &paths, event) } {
            log(format!("file drag not started: {e}"));
            // SAFETY: as above.
            unsafe { end_current() };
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

    /// Puts the panel the drag starts from under the cursor; the press on
    /// it starts the drag of `paths`.
    ///
    /// # Safety
    /// Main thread only.
    unsafe fn start(paths: Vec<PathBuf>) -> Result<(), String> {
        let _pool = Pool::new();
        unsafe {
            app();
            end_current();
            let view_cls = view_class();
            if view_cls.is_null() {
                return Err("cannot make the drag view class".into());
            }
            let frame: NSRect = around(cursor(), START_WINDOW).into();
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
                    waiting: Some(paths),
                    cancelled: false,
                    generation,
                })
            });
            drop_unpressed_later(generation);
            Ok(())
        }
    }

    /// Takes the panel of drag `generation` away later when no press came
    /// on it by then.
    fn drop_unpressed_later(generation: u64) {
        on_main_after(CLEANUP_AFTER, move || {
            let unpressed = CURRENT.with(|c| {
                c.borrow()
                    .as_ref()
                    .is_some_and(|c| c.generation == generation && c.waiting.is_some())
            });
            if unpressed {
                log("file drag: no press came on the drag window, taken away");
                // SAFETY: on the main thread.
                unsafe { end_current() };
            }
        });
    }

    /// Starts the dragging session of `paths` from `view` (in `window`) with
    /// the press `event`.
    ///
    /// # Safety
    /// Main thread only, inside the event.
    unsafe fn start_session(
        view: Id,
        window: Id,
        paths: &[PathBuf],
        event: Id,
    ) -> Result<(), String> {
        let _pool = Pool::new();
        unsafe {
            let at = msg!(NSPoint; event, c"locationInWindow");
            let icon_frame: NSRect = around((at.x, at.y), ICON).into();
            let workspace = msg!(Id; class(c"NSWorkspace"), c"sharedWorkspace");
            let items = msg!(Id; class(c"NSMutableArray"), c"arrayWithCapacity:",
                paths.len() => usize);
            for path in paths {
                let s = path_string(path);
                if s.is_null() {
                    continue;
                }
                let url = msg!(Id; class(c"NSURL"), c"fileURLWithPath:", s => Id);
                let item = msg!(Id; class(c"NSDraggingItem"), c"alloc");
                let item = msg!(Id; item, c"initWithPasteboardWriter:", url => Id);
                if item.is_null() {
                    continue;
                }
                // The file is still on its way: its icon comes from its name.
                let image = msg!(Id; workspace, c"iconForFile:", s => Id);
                msg!((); item, c"setDraggingFrame:contents:",
                    icon_frame => NSRect, image => Id);
                msg!((); items, c"addObject:", item => Id);
                msg!((); item, c"release");
            }
            if msg!(usize; items, c"count") == 0 {
                return Err("no path to drag".into());
            }
            let session = msg!(Id; view, c"beginDraggingSessionWithItems:event:source:",
                items => Id, event => Id, view => Id);
            if session.is_null() {
                return Err("macOS did not start the drag".into());
            }
            msg!((); session, c"setAnimatesToStartingPositionsOnCancelOrFail:", 0u8 => u8);
            // The drop goes to the window under the cursor, not this one.
            msg!((); window, c"setIgnoresMouseEvents:", 1u8 => u8);
            log(format!("file drag started with {} item(s)", paths.len()));
            Ok(())
        }
    }

    /// Takes away the window of a drag that is still there (its session
    /// never said it ended).
    ///
    /// # Safety
    /// Main thread only.
    unsafe fn end_current() {
        if let Some(cur) = CURRENT.with(|c| c.borrow_mut().take()) {
            // SAFETY: on the main thread; made by `start`.
            unsafe { close(cur.window) };
        }
    }

    /// Takes the window of drag `generation` away later, when its session
    /// did not say it ended by then.
    fn cleanup_later(generation: u64) {
        on_main_after(CLEANUP_AFTER, move || {
            let stale = CURRENT.with(|c| {
                c.borrow()
                    .as_ref()
                    .is_some_and(|c| c.generation == generation)
            });
            if stale {
                log("file drag: the session did not end, its window is taken away");
                // SAFETY: on the main thread.
                unsafe { end_current() };
            }
        });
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
            for down in [true, false] {
                let e = CGEventCreateKeyboardEvent(null_mut(), KEY_ESCAPE, down);
                if !e.is_null() {
                    CGEventPost(HID_EVENT_TAP, e);
                    CFRelease(e as *const c_void);
                }
            }
        }
        Some(generation)
    }

    /// The macOS drag sink: one `NSDraggingSession` at a time, made and
    /// ended on the main thread.
    pub(crate) struct MacDragSink {
        _private: (),
    }

    impl MacDragSink {
        pub(crate) fn new() -> MacDragSink {
            MacDragSink { _private: () }
        }
    }

    impl DragSink for MacDragSink {
        fn press_after_begin(&self) -> bool {
            true
        }

        fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
            let (tx, rx) = mpsc::channel();
            // Set when `begin` gave up waiting, so a late start does not
            // leave a drag nobody follows.
            let abandoned = Arc::new(AtomicBool::new(false));
            {
                let abandoned = abandoned.clone();
                on_main(move || {
                    if abandoned.load(Ordering::Acquire) {
                        return;
                    }
                    // SAFETY: on the main thread.
                    let r = unsafe { start(paths) };
                    if r.is_ok() && tx.send(Ok(())).is_err() {
                        // SAFETY: as above.
                        unsafe {
                            cancel_current();
                            end_current();
                        }
                    } else if let Err(e) = r {
                        let _ = tx.send(Err(e));
                    }
                });
            }
            match rx.recv_timeout(BEGIN_WAIT) {
                Ok(r) => r,
                Err(_) => {
                    abandoned.store(true, Ordering::Release);
                    Err("the main thread runs no AppKit event loop".into())
                }
            }
        }

        fn cancel(&mut self) {
            let (tx, rx) = mpsc::channel();
            on_main(move || {
                // SAFETY: on the main thread.
                if let Some(generation) = unsafe { cancel_current() } {
                    cleanup_later(generation);
                }
                let _ = tx.send(());
            });
            // The button-up comes right after: the drop must be refused by
            // then.
            let _ = rx.recv_timeout(CANCEL_WAIT);
        }

        fn dropped(&mut self) {
            on_main(|| {
                if let Some(generation) =
                    CURRENT.with(|c| c.borrow().as_ref().map(|c| c.generation))
                {
                    cleanup_later(generation);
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
            let mut sink = MacDragSink::new();
            let at = std::time::Instant::now();
            let r = sink.begin(vec![PathBuf::from("/tmp/x")]);
            assert!(r.is_err());
            assert!(at.elapsed() < BEGIN_WAIT * 3);
        }
    }
}

#[cfg(test)]
mod tests {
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
    fn a_cancelled_drag_offers_nothing() {
        assert_eq!(operations(true), DRAG_NONE);
        assert_eq!(operations(false) & DRAG_COPY, DRAG_COPY);
        assert_ne!(operations(false), DRAG_NONE);
    }
}
