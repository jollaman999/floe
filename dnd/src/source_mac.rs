//! macOS drag source: learns which files a drag in another program carries
//! when it reaches a screen edge that leads to a client.
//!
//! Along each such edge lies a borderless, nearly transparent window one
//! point wide, above the other windows on every Space, whose view is
//! registered for dragged file URLs (`public.file-url`, and the older
//! `NSFilenamesPboardType`). When a drag enters it, the file URLs on the
//! dragging pasteboard are read and reported. The view answers "copy" while
//! the drag is over it, so the drag goes on, and refuses the drop: files let
//! go on the strip stay where they are.
//!
//! A drag that crossed to a client stays alive here: its button-up went to
//! the client. When it is over there ([`DragSource::end_drag`]) a small
//! window of the same refusing view is put under the local cursor and a
//! button-up is posted onto it, behind the capture's event tap: the drag ends
//! on Floe's own window, declined, and falls onto no other window.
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

use crate::source::Edge;
use crate::{Rect, Side};

/// How wide the strip along the edge is, in points.
const STRIP: f64 = 1.0;

/// A rectangle in Cocoa screen coordinates: points, origin at the bottom
/// left of the main display, y growing upward.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CocoaRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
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
fn edge_screens(edge: Edge, monitors: &[Rect]) -> Vec<Rect> {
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex, MutexGuard, Once};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{CocoaRect, STRIP, Watch, Windows, around, edge_screens, strip};
    use crate::source::{DragSource, Edge, OnFiles};
    use crate::{Log, Rect, Side};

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
    const LEFT_MOUSE_DRAGGED: u32 = 6;
    /// kCGSessionEventTap: after the capture's HID level tap, which so does
    /// not take the events for the client.
    const SESSION_EVENT_TAP: u32 = 1;
    /// How long the cover is on screen before the button-up is posted onto
    /// it, and how long it stays after.
    const COVER_SETTLE: Duration = Duration::from_millis(100);
    const COVER_KEEP: Duration = Duration::from_millis(500);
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

    /// What the strips of one `start` share with the source.
    struct Shared {
        on_files: OnFiles,
        watch: Mutex<Watch>,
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
                msg!((); app, c"sendEvent:", event => Id);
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
        // SAFETY: called by AppKit on the main thread with the drag.
        let paths = unsafe { dragged_files(info) };
        let Some(shared) = shared_of(this) else {
            return DRAG_NONE;
        };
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

    unsafe extern "C" fn dragging_exited(this: Id, _sel: Sel, _info: Id) {
        if let Some(s) = shared_of(this)
            && s.watch().over
        {
            left(&s);
        }
    }

    /// Refuses the drop: the strip only watches drags go by. A drag let go
    /// on it ended without crossing.
    unsafe extern "C" fn refuse_drop(this: Id, _sel: Sel, _info: Id) -> u8 {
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
                let refuse: unsafe extern "C" fn(Id, Sel, Id) -> u8 = refuse_drop;
                let methods: [(&CStr, *const c_void, *const c_char); 5] = [
                    (c"draggingEntered:", entered as *const c_void, op.as_ptr()),
                    (c"draggingUpdated:", updated as *const c_void, op.as_ptr()),
                    (c"draggingExited:", exited as *const c_void, none.as_ptr()),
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
    /// refuses.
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
            msg!((); window, c"orderFrontRegardless");
            // Drawn now: until its background is drawn the window is not
            // there for the pointer.
            msg!((); window, c"display");
            Ok(window)
        }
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

    /// Posts a left drag move and button-up where the cursor is, behind the
    /// capture's tap: the drag still held here sees the window under the
    /// cursor (the cover) and ends there.
    ///
    /// # Safety
    /// Calls into Quartz.
    unsafe fn post_release() {
        unsafe {
            let probe = CGEventCreate(null_mut());
            if probe.is_null() {
                return;
            }
            let at = CGEventGetLocation(probe);
            CFRelease(probe as *const c_void);
            for ty in [LEFT_MOUSE_DRAGGED, LEFT_MOUSE_UP] {
                let e = CGEventCreateMouseEvent(null_mut(), ty, at, 0);
                if !e.is_null() {
                    CGEventPost(SESSION_EVENT_TAP, e);
                    CFRelease(e as *const c_void);
                }
            }
        }
        log!("the drag that crossed ended on the cover window");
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

    /// The macOS drag source: a strip window along each edge while started.
    pub struct MacDragSource {
        /// Those of the last start, until it is stopped.
        windows: Option<Arc<Windows<Window>>>,
        shared: Option<Arc<Shared>>,
        /// A crossed drag ends by itself (see [`MacDragSource::holding`]).
        hold: bool,
    }

    impl MacDragSource {
        pub fn new(log: Log) -> MacDragSource {
            *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(log);
            MacDragSource {
                windows: None,
                shared: None,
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
            let monitors = monitors();
            let main_height = main_height();
            let mut strips: Vec<(Side, Rect, CocoaRect)> = Vec::new();
            for edge in edges {
                for screen in edge_screens(edge, &monitors) {
                    strips.push((
                        edge.side,
                        screen,
                        strip(edge.side, screen, main_height, STRIP),
                    ));
                }
            }
            if strips.is_empty() {
                return Err("no monitor on the edges that lead to a client".into());
            }
            let shared = Arc::new(Shared {
                on_files,
                watch: Mutex::new(Watch::default()),
            });
            self.shared = Some(shared.clone());
            let windows = Arc::<Windows<Window>>::default();
            self.windows = Some(windows.clone());
            let (made_tx, made) = mpsc::channel();
            on_main(move || {
                for (side, s, frame) in strips {
                    if windows.stopped() {
                        break;
                    }
                    // SAFETY: on the main thread.
                    match unsafe { open_window(frame, Some(&shared), STATUS_LEVEL) } {
                        Ok(w) => {
                            log!(
                                "file drags watched at the {side:?} edge of ({}, {})-({}, {})",
                                s.left,
                                s.top,
                                s.right,
                                s.bottom
                            );
                            windows.add(Window(w));
                        }
                        Err(e) => log!("file drags not watched at the {side:?} edge: {e}"),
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
            if let Some(s) = &self.shared {
                s.watch().crossed();
            }
        }

        fn end_drag(&mut self) {
            if self.hold {
                return;
            }
            on_main(|| {
                // SAFETY: on the main thread.
                let cover = match unsafe { open_window(around(cursor(), COVER), None, COVER_LEVEL) }
                {
                    Ok(w) => Window(w),
                    Err(e) => {
                        log!("the drag that crossed is not ended here: {e}");
                        return;
                    }
                };
                // Once the cover is on screen, the release goes onto it.
                on_main_after(COVER_SETTLE, move || {
                    // SAFETY: plain event calls.
                    unsafe { post_release() };
                    on_main_after(COVER_KEEP, move || {
                        // SAFETY: on the main thread; made above.
                        unsafe { close_window(cover.id()) };
                    });
                });
            });
        }

        fn stop(&mut self) {
            self.shared = None;
            let Some(windows) = self.windows.take() else {
                return;
            };
            windows.stop();
            // Taken in the job: the one making them may not have run yet.
            on_main(move || {
                for w in windows.take() {
                    // SAFETY: on the main thread; made by `open_window`.
                    unsafe { close_window(w.id()) };
                }
            });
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
