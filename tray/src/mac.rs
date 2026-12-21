//! The macOS menu bar item (NSStatusItem) and its menu, called through the
//! Objective-C runtime.
//!
//! AppKit is used on the main thread only. [`crate::spawn`] is called there,
//! so the item is made at once; each change after comes from the tray's
//! thread and is queued on the main dispatch queue, which runs while the
//! main thread runs its AppKit event loop (`server::pump_main`). A menu open
//! at the time is changed in place ([`crate::edits`]).

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{APP_NAME, Dot, Edit, Entry, Quit, View, edits, icon, label, menu};

type Id = *mut c_void;
type Sel = *mut c_void;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
struct NSSize {
    width: f64,
    height: f64,
}

/// Opaque structures only used by address.
#[repr(C)]
struct Opaque {
    _private: [u8; 0],
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_allocateClassPair(superclass: Id, name: *const c_char, extra: usize) -> Id;
    fn objc_registerClassPair(class: Id);
    fn class_addMethod(class: Id, name: Sel, imp: *const c_void, types: *const c_char) -> u8;
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSDeviceRGBColorSpace: Id;
    static NSApp: Id;
}

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {
    static NSDefaultRunLoopMode: Id;
}

// libdispatch and libpthread, both in libSystem.
unsafe extern "C" {
    static _dispatch_main_q: Opaque;
    fn dispatch_async_f(
        queue: *const Opaque,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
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

/// NSVariableStatusItemLength: as wide as the picture.
const VARIABLE_LENGTH: f64 = -1.0;
/// NSApplicationActivationPolicyAccessory: no Dock icon, no menu bar.
const ACCESSORY: isize = 1;
/// NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical.
const NO_NAP: u64 = 0x00EF_FFFF | 0xFF_0000_0000;
/// NSEventMaskAny.
const ANY_EVENT: u64 = u64::MAX;
/// The class of the object the menu's choices are sent to.
const TARGET_CLASS: &CStr = c"FloeMenuBarTarget";

/// The item shown, on the main thread.
struct Shown {
    /// Which [`Handle`] it belongs to.
    id: u64,
    /// NSStatusItem, NSMenu and the target object, each held (retained).
    item: Id,
    menu: Id,
    target: Id,
    /// What the menu holds, top to bottom.
    entries: Vec<Entry>,
    dot: Dot,
    tooltip: String,
    quit: Quit,
}

thread_local! {
    static SHOWN: RefCell<Option<Shown>> = const { RefCell::new(None) };
}

type Job = Box<dyn FnOnce() + Send>;

unsafe extern "C" fn run_job(ctx: *mut c_void) {
    // SAFETY: made by `Box::into_raw` in `on_main`, run once.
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

/// The shared application, set up once per process as the drag parts of
/// `dnd` set it up, by whichever comes first: without a Dock icon, and
/// never napped. They take the nap away only when they find the application
/// not yet an accessory, so this does it too.
///
/// # Safety
/// Main thread only.
unsafe fn app() -> Id {
    static DONE: AtomicBool = AtomicBool::new(false);
    unsafe {
        let app = msg!(Id; class(c"NSApplication"), c"sharedApplication");
        if !DONE.swap(true, Ordering::AcqRel) && msg!(isize; app, c"activationPolicy") != ACCESSORY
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

/// `s` as an autoreleased NSString, without the NULs C strings cannot hold.
///
/// # Safety
/// Calls into Foundation, inside an autorelease pool.
unsafe fn ns_string(s: &str) -> Id {
    let c = CString::new(s.replace('\0', "")).unwrap_or_default();
    unsafe { msg!(Id; class(c"NSString"), c"stringWithUTF8String:", c.as_ptr() => *const c_char) }
}

/// The text of an NSString.
///
/// # Safety
/// `s` is an NSString or nil.
unsafe fn rust_string(s: Id) -> String {
    if s.is_null() {
        return String::new();
    }
    unsafe {
        let p = msg!(*const c_char; s, c"UTF8String");
        if p.is_null() {
            return String::new();
        }
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

unsafe extern "C" fn choose_settings(_this: Id, _sel: Sel, _sender: Id) {
    super::open_settings();
}

unsafe extern "C" fn choose_info(_this: Id, _sel: Sel, _sender: Id) {
    super::open_info();
}

unsafe extern "C" fn choose_update(_this: Id, _sel: Sel, _sender: Id) {
    super::press_update();
}

unsafe extern "C" fn choose_quit(_this: Id, _sel: Sel, _sender: Id) {
    let quit = SHOWN.with(|s| s.borrow().as_ref().map(|s| s.quit.clone()));
    if let Some(quit) = quit {
        quit.quit();
    }
}

/// The class of the object the menu's choices are sent to, made once.
///
/// # Safety
/// Calls into the Objective-C runtime.
unsafe fn target_class() -> Id {
    static MADE: Once = Once::new();
    unsafe {
        MADE.call_once(|| {
            let cls = objc_allocateClassPair(class(c"NSObject"), TARGET_CLASS.as_ptr(), 0);
            if cls.is_null() {
                return;
            }
            let methods: [(&CStr, unsafe extern "C" fn(Id, Sel, Id)); 4] = [
                (c"openSettings:", choose_settings),
                (c"openInfo:", choose_info),
                (c"updateFloe:", choose_update),
                (c"quit:", choose_quit),
            ];
            for (name, imp) in methods {
                class_addMethod(cls, sel(name), imp as *const c_void, c"v@:@".as_ptr());
            }
            objc_registerClassPair(cls);
        });
        class(TARGET_CLASS)
    }
}

/// A menu item for `entry`, held by the caller (retained once).
///
/// # Safety
/// Main thread, inside an autorelease pool.
unsafe fn menu_item(entry: &Entry, target: Id) -> Id {
    let (title, action) = match entry {
        Entry::Line(s) => (s.clone(), None),
        Entry::Separator => {
            return unsafe {
                msg!(Id; msg!(Id; class(c"NSMenuItem"), c"separatorItem"), c"retain")
            };
        }
        Entry::Settings => (label(0), Some(c"openSettings:")),
        Entry::Info => (label(1), Some(c"openInfo:")),
        Entry::Update(s) => (s.clone(), Some(c"updateFloe:")),
        Entry::Quit => (label(2), Some(c"quit:")),
    };
    unsafe {
        let action = action.map_or(std::ptr::null_mut(), |a| sel(a));
        let item = msg!(Id; msg!(Id; class(c"NSMenuItem"), c"alloc"),
            c"initWithTitle:action:keyEquivalent:",
            ns_string(&title) => Id, action => Sel, ns_string("") => Id);
        if action.is_null() {
            msg!((); item, c"setEnabled:", 0u8 => u8);
        } else {
            msg!((); item, c"setTarget:", target => Id);
        }
        item
    }
}

/// A menu of `entries`, held by the caller.
///
/// # Safety
/// Main thread, inside an autorelease pool.
unsafe fn make_menu(entries: &[Entry], target: Id) -> Id {
    unsafe {
        let menu = msg!(Id; msg!(Id; class(c"NSMenu"), c"alloc"), c"initWithTitle:",
            ns_string(APP_NAME) => Id);
        // The lines stay greyed out; the choices stay on.
        msg!((); menu, c"setAutoenablesItems:", 0u8 => u8);
        for entry in entries {
            let item = menu_item(entry, target);
            msg!((); menu, c"addItem:", item => Id);
            msg!((); item, c"release");
        }
        menu
    }
}

/// `mask` as a bitmap of `points`, held by the caller; nil if AppKit
/// refused it.
///
/// # Safety
/// Main thread.
unsafe fn bitmap(mask: &icon::Mask, points: NSSize) -> Id {
    let (w, h) = (mask.width as isize, mask.height as isize);
    unsafe {
        let rep = msg!(Id; msg!(Id; class(c"NSBitmapImageRep"), c"alloc"),
            c"initWithBitmapDataPlanes:pixelsWide:pixelsHigh:bitsPerSample:samplesPerPixel:hasAlpha:isPlanar:colorSpaceName:bytesPerRow:bitsPerPixel:",
            std::ptr::null_mut::<*mut u8>() => *mut *mut u8, w => isize, h => isize,
            8isize => isize, 4isize => isize, 1u8 => u8, 0u8 => u8,
            NSDeviceRGBColorSpace => Id, w * 4 => isize, 32isize => isize);
        if rep.is_null() {
            return rep;
        }
        let data = msg!(*mut u8; rep, c"bitmapData");
        if data.is_null() {
            msg!((); rep, c"release");
            return std::ptr::null_mut();
        }
        // Black with the coverage as alpha (premultiplied, as the bitmap
        // wants it): a template image is read by its alpha alone.
        let pixels = std::slice::from_raw_parts_mut(data, mask.alpha.len() * 4);
        for (px, &a) in pixels.chunks_exact_mut(4).zip(&mask.alpha) {
            px.copy_from_slice(&[0, 0, 0, a]);
        }
        msg!((); rep, c"setSize:", points => NSSize);
        rep
    }
}

/// The size of the menu bar picture in points.
fn picture_size() -> NSSize {
    NSSize {
        width: icon::MENU_BAR.0 as f64,
        height: icon::MENU_BAR.1 as f64,
    }
}

/// Gives `button` the template picture for `dot`, for normal and Retina
/// screens.
///
/// # Safety
/// Main thread, inside an autorelease pool.
unsafe fn set_picture(button: Id, dot: Dot) {
    if button.is_null() {
        return;
    }
    let size = picture_size();
    unsafe {
        let image = msg!(Id; msg!(Id; class(c"NSImage"), c"alloc"), c"initWithSize:",
            size => NSSize);
        for scale in [1, 2] {
            let rep = bitmap(&icon::template(scale, dot), size);
            if !rep.is_null() {
                msg!((); image, c"addRepresentation:", rep => Id);
                msg!((); rep, c"release");
            }
        }
        msg!((); image, c"setTemplate:", 1u8 => u8);
        msg!((); image, c"setAccessibilityDescription:", ns_string(APP_NAME) => Id);
        msg!((); button, c"setImage:", image => Id);
        msg!((); image, c"release");
    }
}

/// # Safety
/// Main thread, inside an autorelease pool.
unsafe fn set_tooltip(button: Id, tooltip: &str) {
    if !button.is_null() {
        unsafe { msg!((); button, c"setToolTip:", ns_string(tooltip) => Id) };
    }
}

/// Takes `shown` out of the menu bar and lets go of its objects.
///
/// # Safety
/// Main thread.
unsafe fn take_away(shown: Shown) {
    let _pool = Pool::new();
    unsafe {
        let bar = msg!(Id; class(c"NSStatusBar"), c"systemStatusBar");
        msg!((); bar, c"removeStatusItem:", shown.item => Id);
        for held in [shown.item, shown.menu, shown.target] {
            msg!((); held, c"release");
        }
    }
}

/// Puts the item for `view` in the menu bar, in place of one shown before.
///
/// # Safety
/// Main thread.
unsafe fn show(id: u64, view: &View, quit: Quit) -> Result<(), String> {
    let _pool = Pool::new();
    unsafe {
        app();
        let target = msg!(Id; msg!(Id; target_class(), c"alloc"), c"init");
        if target.is_null() {
            return Err("cannot make the menu's target".into());
        }
        let bar = msg!(Id; class(c"NSStatusBar"), c"systemStatusBar");
        let item = if bar.is_null() {
            bar
        } else {
            msg!(Id; bar, c"statusItemWithLength:", VARIABLE_LENGTH => f64)
        };
        if item.is_null() {
            msg!((); target, c"release");
            return Err("the menu bar gave no item".into());
        }
        // The menu bar keeps the item only while it is held.
        msg!(Id; item, c"retain");
        let entries = menu(view);
        let menu = make_menu(&entries, target);
        msg!((); item, c"setMenu:", menu => Id);
        let button = msg!(Id; item, c"button");
        set_picture(button, view.dot);
        set_tooltip(button, &view.tooltip);
        let before = SHOWN.with(|s| {
            s.borrow_mut().replace(Shown {
                id,
                item,
                menu,
                target,
                entries,
                dot: view.dot,
                tooltip: view.tooltip.clone(),
                quit,
            })
        });
        if let Some(before) = before {
            take_away(before);
        }
    }
    Ok(())
}

/// Changes the item of `id`, if it is still shown, to show `view`.
///
/// # Safety
/// Main thread.
unsafe fn change(id: u64, view: &View) {
    let _pool = Pool::new();
    SHOWN.with(|s| {
        let mut s = s.borrow_mut();
        let Some(shown) = s.as_mut().filter(|s| s.id == id) else {
            return;
        };
        let entries = menu(view);
        unsafe {
            match edits(&shown.entries, &entries) {
                Some(list) => {
                    for edit in list {
                        match edit {
                            Edit::Retitle(i, line) => {
                                let item =
                                    msg!(Id; shown.menu, c"itemAtIndex:", i as isize => isize);
                                msg!((); item, c"setTitle:", ns_string(&line) => Id);
                            }
                            Edit::Insert(i, line) => {
                                let item = menu_item(&Entry::Line(line), shown.target);
                                msg!((); shown.menu, c"insertItem:atIndex:",
                                    item => Id, i as isize => isize);
                                msg!((); item, c"release");
                            }
                            Edit::Remove(i) => {
                                msg!((); shown.menu, c"removeItemAtIndex:", i as isize => isize);
                            }
                        }
                    }
                }
                None => {
                    let menu = make_menu(&entries, shown.target);
                    msg!((); shown.item, c"setMenu:", menu => Id);
                    msg!((); shown.menu, c"release");
                    shown.menu = menu;
                }
            }
            shown.entries = entries;
            let button = msg!(Id; shown.item, c"button");
            if view.dot != shown.dot {
                set_picture(button, view.dot);
                shown.dot = view.dot;
            }
            if view.tooltip != shown.tooltip {
                set_tooltip(button, &view.tooltip);
                shown.tooltip = view.tooltip.clone();
            }
        }
    });
}

/// Takes the item of `id` away, if it is still shown.
///
/// # Safety
/// Main thread.
unsafe fn remove(id: u64) {
    let shown = SHOWN.with(|s| {
        let mut s = s.borrow_mut();
        if s.as_ref().is_some_and(|s| s.id == id) {
            s.take()
        } else {
            None
        }
    });
    if let Some(shown) = shown {
        unsafe { take_away(shown) };
    }
}

/// The item in the menu bar; dropping it takes the item away.
pub struct Handle {
    id: u64,
}

impl Handle {
    pub fn update(&self, view: View) {
        let id = self.id;
        // SAFETY: on the main thread.
        on_main(move || unsafe { change(id, &view) });
    }
}

impl Drop for Handle {
    /// Queued, not waited for: the main thread may be the one waiting for
    /// the tray to end, and a process that ends takes its item away anyway.
    fn drop(&mut self) {
        let id = self.id;
        // SAFETY: on the main thread.
        on_main(move || unsafe { remove(id) });
    }
}

/// Puts the item in the menu bar. Fails off the main thread.
pub fn spawn(view: View, quit: Quit) -> Result<Handle, String> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    // SAFETY: a plain query.
    if unsafe { pthread_main_np() } == 0 {
        return Err("the menu bar item can only be made on the main thread".into());
    }
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    // SAFETY: on the main thread.
    unsafe { show(id, &view, quit) }?;
    Ok(Handle { id })
}

/// What the macOS test and the example need: the item read back from
/// AppKit, a choice made in its menu, and an event loop for a program
/// without one. All on the main thread.
pub mod probe {
    use std::time::Duration;

    use super::*;

    /// The item as AppKit holds it.
    #[derive(Debug, Clone, PartialEq)]
    pub struct Item {
        /// Each menu entry's title (`-` for a separator) and whether it can
        /// be chosen.
        pub menu: Vec<(String, bool)>,
        pub tooltip: String,
        /// The picture: its address (another for another state), whether it
        /// is a template image, its size in points and each bitmap's pixels.
        pub picture: usize,
        pub template: bool,
        pub points: (f64, f64),
        pub pixels: Vec<(isize, isize)>,
    }

    /// The item shown, if one is (and this is the main thread).
    pub fn item() -> Option<Item> {
        // SAFETY: a plain query.
        if unsafe { pthread_main_np() } == 0 {
            return None;
        }
        let _pool = Pool::new();
        let item = SHOWN.with(|s| s.borrow().as_ref().map(|s| s.item))?;
        // SAFETY: AppKit on the main thread, on objects SHOWN holds.
        unsafe {
            let menu = msg!(Id; item, c"menu");
            let count = if menu.is_null() {
                0
            } else {
                msg!(isize; menu, c"numberOfItems")
            };
            let mut lines = Vec::new();
            for i in 0..count {
                let entry = msg!(Id; menu, c"itemAtIndex:", i => isize);
                let title = if msg!(u8; entry, c"isSeparatorItem") != 0 {
                    "-".to_string()
                } else {
                    rust_string(msg!(Id; entry, c"title"))
                };
                lines.push((title, msg!(u8; entry, c"isEnabled") != 0));
            }
            let button = msg!(Id; item, c"button");
            let image = msg!(Id; button, c"image");
            let mut pixels = Vec::new();
            let (mut template, mut points) = (false, (0.0, 0.0));
            if !image.is_null() {
                template = msg!(u8; image, c"isTemplate") != 0;
                let size = msg!(NSSize; image, c"size");
                points = (size.width, size.height);
                let reps = msg!(Id; image, c"representations");
                for i in 0..msg!(usize; reps, c"count") {
                    let rep = msg!(Id; reps, c"objectAtIndex:", i => usize);
                    pixels.push((
                        msg!(isize; rep, c"pixelsWide"),
                        msg!(isize; rep, c"pixelsHigh"),
                    ));
                }
            }
            Some(Item {
                menu: lines,
                tooltip: rust_string(msg!(Id; button, c"toolTip")),
                picture: image as usize,
                template,
                points,
                pixels,
            })
        }
    }

    /// Chooses menu entry `index` as a click would.
    pub fn press(index: usize) {
        // SAFETY: a plain query.
        if unsafe { pthread_main_np() } == 0 {
            return;
        }
        let _pool = Pool::new();
        let Some(menu) = SHOWN.with(|s| s.borrow().as_ref().map(|s| s.menu)) else {
            return;
        };
        // SAFETY: AppKit on the main thread; SHOWN is not borrowed while
        // the choice runs.
        unsafe { msg!((); menu, c"performActionForItemAtIndex:", index as isize => isize) };
    }

    /// Runs the main thread's event loop for `wait`, handing out the events
    /// that come (a click on the item) and what was queued for it (the
    /// changes). On another thread it only sleeps.
    pub fn pump(wait: Duration) {
        // SAFETY: a plain query.
        if unsafe { pthread_main_np() } == 0 {
            std::thread::sleep(wait);
            return;
        }
        let _pool = Pool::new();
        // SAFETY: AppKit on the main thread.
        unsafe {
            let app = app();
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

    /// Whether the application is an accessory one, without a Dock icon.
    /// False before there is one.
    pub fn accessory() -> bool {
        // SAFETY: a read of AppKit's global, and a plain query on it.
        unsafe {
            let app = std::ptr::read_volatile(&raw const NSApp);
            !app.is_null() && msg!(isize; app, c"activationPolicy") == ACCESSORY
        }
    }
}
