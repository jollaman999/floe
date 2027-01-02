//! The macOS injector: Quartz events posted at the HID level, on a thread of
//! its own, and for motion on the motion thread (see `DirectMotion`).
//!
//! The screen is every active display together, in global display points
//! (origin at the top left of the main display); it is looked at again once a
//! second and a change is reported as [`Event::Screen`]. Posting events needs
//! the Accessibility permission (Privacy & Security), given to the program or
//! to the terminal it runs in.
//!
//! The Korean Han/Yeong and Hanja keys are not posted as keys, which the
//! Korean input method does not take (see [`korean_key`]).

use std::collections::BTreeSet;
use std::ffi::{c_char, c_void};
use std::ptr::null;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dnd::source_mac::{Click, Pressed};
use proto::mac_keys::evdev_to_mac;
use proto::status::Status;

use crate::ClientError;
use crate::cliplink::ClipLink;
use crate::inject::{
    BTN_LEFT, Cmd, CmdReceiver, CmdSender, DirectMotion, Ignored, InputCost, Keep, MoveNow, Op,
    Order, Pos, Rect, Screen, Shared, State, cmd_channel, coalesce,
};
use crate::mac_logic::{
    Clicks, Dropping, HanYeong, HanYeongToggle, KeySwap, KoreanKey, LandWait, Landing, Look,
    MAC_KANA, Modifiers, Source, Still, WheelLines, hanja_keys, mac_button, rises_to,
    swap_control_command,
};
use crate::pass::pass;
use crate::session::{Event, InjectorHandle};

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CGEventRef = *mut c_void;
type CGEventSourceRef = *mut c_void;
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

#[cfg_attr(target_os = "macos", link(name = "CoreGraphics", kind = "framework"))]
unsafe extern "C" {
    fn CGEventSourceCreate(state: i32) -> CGEventSourceRef;
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: CGEventSourceRef, seconds: f64);
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        ty: u32,
        position: CGPoint,
        button: u32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(source: CGEventSourceRef, key: u16, down: bool) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent2(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventSetDoubleValueField(event: CGEventRef, field: u32, value: f64);
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CGEventSourceCounterForEventType(state: i32, ty: u32) -> u32;
    fn CGGetActiveDisplayList(max: u32, displays: *mut CGDirectDisplayID, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
}

#[cfg_attr(target_os = "macos", link(name = "CoreFoundation", kind = "framework"))]
unsafe extern "C" {
    static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: Opaque;
    static kCFTypeDictionaryValueCallBacks: Opaque;
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: isize,
        key_callbacks: *const Opaque,
        value_callbacks: *const Opaque,
    ) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFArrayGetCount(array: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFTypeRef, index: isize) -> CFTypeRef;
    fn CFStringGetCString(s: CFStringRef, buf: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFBooleanGetValue(b: CFTypeRef) -> u8;
    fn CFEqual(a: CFTypeRef, b: CFTypeRef) -> u8;
}

#[cfg_attr(
    target_os = "macos",
    link(name = "ApplicationServices", kind = "framework")
)]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> u8;
}

// Text Input Sources (HIToolbox). Called from another thread they wait for
// the main thread (macOS 15), so they are made there.
#[cfg_attr(target_os = "macos", link(name = "Carbon", kind = "framework"))]
unsafe extern "C" {
    static kTISPropertyInputSourceCategory: CFStringRef;
    static kTISPropertyInputSourceID: CFStringRef;
    static kTISPropertyInputSourceIsASCIICapable: CFStringRef;
    static kTISPropertyInputSourceIsSelectCapable: CFStringRef;
    static kTISPropertyInputSourceLanguages: CFStringRef;
    static kTISCategoryKeyboardInputSource: CFStringRef;
    fn TISCopyCurrentKeyboardInputSource() -> CFTypeRef;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> CFTypeRef;
    fn TISCreateInputSourceList(properties: CFTypeRef, include_all_installed: u8) -> CFTypeRef;
    fn TISGetInputSourceProperty(source: CFTypeRef, key: CFStringRef) -> CFTypeRef;
    fn TISSelectInputSource(source: CFTypeRef) -> i32;
}

// libdispatch, in libSystem.
unsafe extern "C" {
    static _dispatch_main_q: Opaque;
    fn dispatch_async_f(
        queue: *const Opaque,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
}

/// kCGEventSourceStateHIDSystemState.
const HID_SYSTEM_STATE: i32 = 1;
/// kCGHIDEventTap.
const HID_EVENT_TAP: u32 = 0;
/// kCGEventMouseMoved.
const MOUSE_MOVED: u32 = 5;
/// kCGScrollEventUnitLine.
const SCROLL_LINE: u32 = 1;
// CGEventField.
const MOUSE_CLICK_STATE: u32 = 1;
const MOUSE_BUTTON_NUMBER: u32 = 3;
const MOUSE_DELTA_X: u32 = 4;
const MOUSE_DELTA_Y: u32 = 5;
const SCROLL_FIXED_DELTA_AXIS_1: u32 = 93;
const SCROLL_FIXED_DELTA_AXIS_2: u32 = 94;
const SCROLL_POINT_DELTA_AXIS_1: u32 = 96;
const SCROLL_POINT_DELTA_AXIS_2: u32 = 97;

/// How long the thread waits for commands before it looks at the screen
/// layout and the statistics.
const POLL: Duration = Duration::from_millis(100);
const SCREEN_EVERY: Duration = Duration::from_secs(1);
const STATS_EVERY: Duration = Duration::from_secs(1);
/// Longest the button-up of files dragged here waits for the drag to see where
/// the mouse is ([`dnd::sink_mac::see_move`]), and as long again for what is
/// there to answer.
const SEE_MOVE_WAIT: Duration = Duration::from_secs(3);
/// Longest what follows that button-up waits for the files to be where they go,
/// when what is there was slow to answer.
const LANDS_WAIT: Duration = Duration::from_secs(1);
/// What posting one move costs before it is measured here: taken as dear as
/// `SendInput` on Windows, not measured on a Mac.
const MOVE_COST: InputCost = InputCost::new(Duration::from_micros(350));

/// What a move takes from its post until the cursor is there, before it is
/// measured here: 0.15 to 0.2 ms at the median on a Mac.
const LAND_COST: InputCost = InputCost::new(Duration::from_micros(200));
/// A stroke's shape gets this many positions of those that came at once,
/// however long a post takes: a busy Mac took up to 0.15 ms for one, and the
/// 14 a [`SHAPE_BUDGET`] pays for then cut corners off a stroke whose moves
/// had waited for a tenth of a second. A circle of 120 pixels takes 25 for
/// each turn.
///
/// [`SHAPE_BUDGET`]: crate::inject::SHAPE_BUDGET
const SHAPE_LEAST: usize = 256;
/// How long the motion thread sleeps between two looks at whether the moves
/// posted were taken (see [`Landing`]).
const LOOK_EVERY: Duration = Duration::from_micros(50);

/// What the status says while the needed permission is missing.
pub(crate) const ACCESS_WAIT: &str = "waiting for Accessibility: allow Floe (or the terminal it \
     runs in) under System Settings > Privacy & Security > Accessibility; it goes on by itself";
/// How often the permission is looked at again while it is missing.
pub(crate) const ACCESS_POLL: Duration = Duration::from_secs(2);

fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Whether this process may post input; when not and `prompt`, macOS shows
/// its dialog that leads to the setting.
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

/// Every active display, in global display points.
fn screen() -> Option<Screen> {
    let mut ids = [0u32; 32];
    let mut n = 0u32;
    // SAFETY: the list has room for the count passed.
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) };
    if err != 0 {
        return None;
    }
    let regions = ids[..n as usize]
        .iter()
        .map(|id| {
            // SAFETY: display ids from the list.
            let r = unsafe { CGDisplayBounds(*id) };
            Rect {
                x: r.origin.x.floor() as i32,
                y: r.origin.y.floor() as i32,
                w: r.size.width.round().max(0.0) as u32,
                h: r.size.height.round().max(0.0) as u32,
            }
        })
        .collect();
    Screen::new(regions)
}

/// Waits for the permission to post input (see
/// [`Status::wait_for_permission`]); false when a quit came first.
pub(crate) fn wait_for_access(status: &Status) -> bool {
    let failure = proto::status::Failure::NeedsAccess;
    status.wait_for_permission(failure, ACCESS_WAIT, ACCESS_POLL, |prompt| {
        let granted = access_granted(prompt);
        if granted && !prompt {
            log("Accessibility allowed, going on");
        } else if !granted && prompt {
            log(ACCESS_WAIT);
        }
        granted
    })
}

/// Reads the screen and starts the injector thread, once
/// [`wait_for_access`] got the permission. The screen layout arrives as
/// [`Event::Screen`]. The thread ends when every command sender is dropped,
/// after applying what was queued. Each absolute move it posts is counted in
/// `status`.
pub(crate) fn start(
    events: Sender<Event>,
    status: Arc<Status>,
) -> Result<(InjectorHandle, JoinHandle<()>), ClientError> {
    let screen = screen().ok_or_else(|| ClientError::Injector("no active display".into()))?;
    log(format!("screen area {screen}"));
    let _ = events.send(Event::Screen(screen.clone()));
    let clip = join_clipboard();
    let (tx, rx) = cmd_channel();
    let shared = Arc::new(Shared::new(Injector::new(screen, events, status), &rx));
    shared.lock().own = Arc::downgrade(&shared);
    let direct = Arc::new(Direct(shared.clone()));
    let thread = thread::Builder::new()
        .name("inject".into())
        .spawn(move || {
            proto::prio::raise_current_thread("inject");
            let why = run(&shared, &rx);
            let mut inj = shared.lock();
            inj.release();
            let _ = inj.events.send(Event::InjectorFailed(why));
        })?;
    Ok((
        InjectorHandle {
            cmds: tx,
            clip,
            direct: Some(direct),
        },
        thread,
    ))
}

/// The injector as the motion thread uses it: a motion is done once the
/// window server took it (see [`Landing`]).
struct Direct(Arc<Shared<Injector>>);

impl DirectMotion for Direct {
    fn motions(
        &self,
        order: &Mutex<Order>,
        cmds: &CmdSender,
        path: &mut Vec<Pos>,
        decide: &mut dyn FnMut(&mut Order, &mut Vec<Pos>),
    ) -> bool {
        self.0.motions(order, cmds, path, decide)
    }

    /// Whether the moves posted are taken, or not awaited.
    fn idle(&self) -> bool {
        let awaited = self.0.lock().landing.awaited(Instant::now());
        awaited.is_none_or(|(ty, all)| !rises_to(taken(ty), all))
    }

    /// Waits until the moves posted are taken. The injector is free
    /// meanwhile: a button does not wait.
    fn settle(&self, hurry: &dyn Fn() -> bool) -> bool {
        let started = Instant::now();
        let (awaited, patience, most) = {
            let mut inj = self.0.lock();
            let l = &mut inj.landing;
            (l.awaited(started), l.patience(), l.most())
        };
        let Some((ty, all)) = awaited else {
            return true;
        };
        let was = taken(ty);
        let moves = all.wrapping_sub(was) as i32;
        let mut wait = LandWait::new(all, was, patience, most);
        let mut looked = started;
        while rises_to(taken(ty), all) {
            if hurry() {
                return false;
            }
            thread::sleep(LOOK_EVERY);
            let now = Instant::now();
            match wait.look(taken(ty), now - looked) {
                Look::Landed => break,
                Look::Wait => looked = now,
                Look::Over => {
                    self.0.lock().landing.over();
                    return true;
                }
                Look::Lost => {
                    let off = self.0.lock().landing.lost(now, wait.rose);
                    if let Some(off) = off
                        && proto::status::verbose()
                    {
                        log(format!(
                            "moves of type {ty} not taken, not waiting for any for {} s",
                            off.as_secs()
                        ));
                    }
                    return true;
                }
            }
        }
        let mut inj = self.0.lock();
        inj.landing.landed();
        if moves > 0 {
            inj.landed.measured(started.elapsed(), moves as usize);
        }
        true
    }

    fn commands(
        &self,
        order: &Mutex<Order>,
        cmds: &CmdSender,
        now: &mut Vec<Cmd>,
        decide: &mut dyn FnMut(&mut Order, &mut Vec<Cmd>),
    ) -> bool {
        self.0.commands(order, cmds, now, decide)
    }

    fn working(&self) -> Option<u64> {
        self.0.working()
    }

    fn fractions(&self) -> bool {
        self.0.fractions()
    }

    fn helper_notes(&self) -> bool {
        self.0.helper_notes()
    }
}

/// How many events of type `ty` the window server took.
fn taken(ty: u32) -> u32 {
    // SAFETY: a plain query.
    unsafe { CGEventSourceCounterForEventType(HID_SYSTEM_STATE, ty) }
}

/// The `inject` thread: runs until every command sender is gone; returns why.
/// The displays are looked at after the input that came (see [`pass`]).
fn run(shared: &Shared<Injector>, rx: &CmdReceiver) -> String {
    let mut batch = Vec::new();
    let mut screen_at = Instant::now();
    loop {
        // Until the displays are due: input that comes later than that finds
        // them read again.
        let wait = POLL.min(SCREEN_EVERY.saturating_sub(screen_at.elapsed()));
        let apply = |batch: &mut Vec<Cmd>| {
            let received = batch.len();
            let mut inj = shared.lock();
            inj.apply(batch);
            rx.applied(received);
        };
        let look = || {
            if screen_at.elapsed() < SCREEN_EVERY {
                return;
            }
            // Read without the lock, so the motion thread does not wait.
            if let Some(screen) = screen() {
                shared.lock().update_screen(screen);
            }
            screen_at = Instant::now();
        };
        if !pass(rx, &mut batch, wait, apply, look) {
            return "stopped".into();
        }
        shared.lock().log_stats();
    }
}

/// The pasteboard, shared with the server; `None` (logged) when it cannot be.
fn join_clipboard() -> Option<Arc<ClipLink>> {
    let link = clip::mac::MacClipboard::new()
        .map_err(|e| e.to_string())
        .and_then(|cb| {
            if let Some(s) = clip::Clipboard::sharing(&cb) {
                s.used_as(clip::used::mac());
            }
            ClipLink::start(Box::new(cb)).map_err(|e| e.to_string())
        });
    match link {
        Ok(l) => Some(Arc::new(l)),
        Err(e) => {
            log(format!("clipboard not shared: {e}"));
            None
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;

unsafe extern "C" fn run_job(ctx: *mut c_void) {
    // SAFETY: made by `Box::into_raw` in `on_main`, run once.
    let job = unsafe { Box::from_raw(ctx as *mut Job) };
    job();
}

/// Runs `f` on the main thread, through the main dispatch queue, which runs
/// while the main thread runs its AppKit event loop; not waited for.
fn on_main(f: impl FnOnce() + Send + 'static) {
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

/// The Korean input source left with Han/Yeong, kept for the next press.
static HAN_YEONG: Mutex<HanYeongToggle> = Mutex::new(HanYeongToggle::new());

/// A Korean key pressed on the server, on the main thread. Han/Yeong
/// selects a Korean input source, or the ASCII capable layout used last
/// when one is selected: the input method takes no posted key for it. With
/// no Korean input source on it posts the JIS Kana key, as a Mac keyboard's
/// LANG1 key is. Hanja posts Option-Return in a Korean input source, else
/// the JIS Eisu key.
fn korean_key(key: KoreanKey) {
    // SAFETY: Text Input Source calls on the main thread; every object
    // copied or created here is released here.
    unsafe {
        let current = TISCopyCurrentKeyboardInputSource();
        if current.is_null() {
            log("no current input source for a Korean key");
            return;
        }
        let now = input_source(current);
        CFRelease(current);
        let Some(now) = now else {
            return;
        };
        match key {
            KoreanKey::Hanja => post_keys(hanja_keys(now.korean)),
            KoreanKey::HanYeong => {
                let list = TISCreateInputSourceList(null(), 0);
                if list.is_null() {
                    log("no input sources for Han/Yeong");
                    return;
                }
                let sources: Vec<(CFTypeRef, Source)> = (0..CFArrayGetCount(list))
                    .map(|i| CFArrayGetValueAtIndex(list, i))
                    .filter(|s| selectable_keyboard(*s))
                    .filter_map(|s| input_source(s).map(|i| (s, i)))
                    .collect();
                let infos: Vec<Source> = sources.iter().map(|(_, i)| i.clone()).collect();
                let action = HAN_YEONG
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .press(&now, &infos);
                match action {
                    HanYeong::Korean(id) => {
                        if let Some((s, _)) = sources.iter().find(|(_, i)| i.id == id)
                            && !ask_focused_app(*s)
                        {
                            select(*s, &id);
                        }
                    }
                    HanYeong::Latin => {
                        let latin = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
                        if !latin.is_null() {
                            select(latin, "the ASCII capable layout");
                            CFRelease(latin);
                        }
                    }
                    HanYeong::Kana => post_keys(&[(MAC_KANA, true, 0), (MAC_KANA, false, 0)]),
                }
                CFRelease(list);
            }
        }
    }
}

/// # Safety
/// Main thread; `source` an input source.
unsafe fn select(source: CFTypeRef, what: &str) {
    // SAFETY: as the caller says.
    let err = unsafe { TISSelectInputSource(source) };
    if err != 0 {
        log(format!("cannot select {what} (error {err})"));
    }
}

// Private calls of HIToolbox, CoreFoundation and the process manager, looked
// up at run time so a macOS without one of them falls back to
// TISSelectInputSource.
unsafe extern "C" {
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn CFStringCreateWithCString(alloc: CFTypeRef, s: *const c_char, encoding: u32) -> CFStringRef;
    fn CFPropertyListCreateData(
        alloc: CFTypeRef,
        list: CFTypeRef,
        format: isize,
        options: usize,
        error: *mut CFTypeRef,
    ) -> CFTypeRef;
    fn CFMessagePortSendRequest(
        port: CFTypeRef,
        id: i32,
        data: CFTypeRef,
        send_timeout: f64,
        receive_timeout: f64,
        reply_mode: CFStringRef,
        reply: *mut CFTypeRef,
    ) -> i32;
    static kCFRunLoopDefaultMode: CFStringRef;
}

/// ProcessSerialNumber.
#[repr(C)]
#[derive(Default)]
struct Psn {
    high: u32,
    low: u32,
}

/// Asks the process with keyboard focus to select the input method `source`,
/// as the Input menu does: a request on the process's Text Services Manager
/// port. TISSelectInputSource from Floe, which has no keyboard focus, makes
/// the source current for the whole system before the focused application
/// takes it, and an application busy at that moment is left showing the
/// Korean source while its keys skip the input method. A request on its port
/// waits until it reads it. False when it cannot be sent, for
/// TISSelectInputSource to be used instead.
///
/// # Safety
/// Main thread; `source` an input source.
unsafe fn ask_focused_app(source: CFTypeRef) -> bool {
    const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;
    const UTF8: u32 = 0x0800_0100;
    const XML: isize = 100;
    const SELECT_INPUT_SOURCE: i32 = 7;
    /// kCFMessagePortReceiveTimeout: sent, the application busy.
    const RECEIVE_TIMEOUT: i32 = -2;
    // SAFETY: symbols looked up by name and called with the types they
    // have; every object created here is released here.
    unsafe {
        let look = |name: &std::ffi::CStr| dlsym(RTLD_DEFAULT, name.as_ptr());
        let (focus, pid_of, port_of, flatten) = (
            look(c"CPSGetKeyFocusProcess"),
            look(c"GetProcessPID"),
            look(c"CFMessagePortCreatePerProcessRemote"),
            look(c"_CreateFlattenedInputSource"),
        );
        if focus.is_null() || pid_of.is_null() || port_of.is_null() || flatten.is_null() {
            return false;
        }
        let focus: unsafe extern "C" fn(*mut Psn, *mut u8) -> i32 = std::mem::transmute(focus);
        let pid_of: unsafe extern "C" fn(*const Psn, *mut i32) -> i32 = std::mem::transmute(pid_of);
        let port_of: unsafe extern "C" fn(CFTypeRef, CFStringRef, i32) -> CFTypeRef =
            std::mem::transmute(port_of);
        let flatten: unsafe extern "C" fn(CFTypeRef, *mut CFTypeRef) -> u8 =
            std::mem::transmute(flatten);
        let mut psn = Psn::default();
        let mut front = 0u8;
        let mut pid = -1;
        if focus(&mut psn, &mut front) != 0 || pid_of(&psn, &mut pid) != 0 || pid <= 0 {
            return false;
        }
        let mut flat: CFTypeRef = null();
        if flatten(source, &mut flat) == 0 || flat.is_null() {
            return false;
        }
        let key =
            CFStringCreateWithCString(null(), c"tsmInputSourceSelectedInpSrcKey".as_ptr(), UTF8);
        let request = CFDictionaryCreate(
            null(),
            &key,
            &flat,
            1,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        );
        CFRelease(key);
        CFRelease(flat);
        let data = CFPropertyListCreateData(null(), request, XML, 0, std::ptr::null_mut());
        CFRelease(request);
        let name = CFStringCreateWithCString(null(), c"com.apple.tsm.portname".as_ptr(), UTF8);
        let port = port_of(null(), name, pid);
        CFRelease(name);
        if data.is_null() || port.is_null() {
            for o in [data, port] {
                if !o.is_null() {
                    CFRelease(o);
                }
            }
            return false;
        }
        let mut reply: CFTypeRef = null();
        let status = CFMessagePortSendRequest(
            port,
            SELECT_INPUT_SOURCE,
            data,
            0.3,
            0.3,
            kCFRunLoopDefaultMode,
            &mut reply,
        );
        if !reply.is_null() {
            CFRelease(reply);
        }
        CFRelease(port);
        CFRelease(data);
        if status != 0 && status != RECEIVE_TIMEOUT {
            log(format!(
                "cannot ask process {pid} to select the input source (error {status})"
            ));
            return false;
        }
        true
    }
}

/// Whether `source` is a keyboard input source that can be selected.
///
/// # Safety
/// Main thread; `source` an input source.
unsafe fn selectable_keyboard(source: CFTypeRef) -> bool {
    // SAFETY: as the caller says; the properties are owned by the source.
    unsafe {
        let category = TISGetInputSourceProperty(source, kTISPropertyInputSourceCategory);
        let selectable = TISGetInputSourceProperty(source, kTISPropertyInputSourceIsSelectCapable);
        !category.is_null()
            && CFEqual(category, kTISCategoryKeyboardInputSource) != 0
            && !selectable.is_null()
            && CFBooleanGetValue(selectable) != 0
    }
}

/// `source` as the Korean keys look at it; `None` without an ID.
///
/// # Safety
/// Main thread; `source` an input source.
unsafe fn input_source(source: CFTypeRef) -> Option<Source> {
    // SAFETY: as the caller says; the properties are owned by the source.
    unsafe {
        let id = cf_string(TISGetInputSourceProperty(source, kTISPropertyInputSourceID))?;
        let ascii = TISGetInputSourceProperty(source, kTISPropertyInputSourceIsASCIICapable);
        let ascii = !ascii.is_null() && CFBooleanGetValue(ascii) != 0;
        let languages = TISGetInputSourceProperty(source, kTISPropertyInputSourceLanguages);
        let first = if !languages.is_null() && CFArrayGetCount(languages) > 0 {
            cf_string(CFArrayGetValueAtIndex(languages, 0))
        } else {
            None
        };
        Some(Source::new(&id, first.as_deref(), ascii))
    }
}

/// # Safety
/// `s` null or a CFString.
unsafe fn cf_string(s: CFStringRef) -> Option<String> {
    const UTF8: u32 = 0x0800_0100;
    if s.is_null() {
        return None;
    }
    let mut buf = [0 as c_char; 256];
    // SAFETY: as the caller says; the buffer's size is passed.
    if unsafe { CFStringGetCString(s, buf.as_mut_ptr(), buf.len() as isize, UTF8) } == 0 {
        return None;
    }
    // SAFETY: filled with a NUL ended string above.
    let c = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    Some(c.to_string_lossy().into_owned())
}

/// Posts `(macOS key, down, flags)` in order, from a source of its own.
fn post_keys(keys: &[(u16, bool, u64)]) {
    // SAFETY: each event is created, posted and released here.
    unsafe {
        let source = CGEventSourceCreate(HID_SYSTEM_STATE);
        if !source.is_null() {
            CGEventSourceSetLocalEventsSuppressionInterval(source, 0.0);
        }
        for &(key, down, flags) in keys {
            let e = CGEventCreateKeyboardEvent(source, key, down);
            if e.is_null() {
                continue;
            }
            CGEventSetFlags(e, flags);
            CGEventPost(HID_EVENT_TAP, e);
            CFRelease(e);
        }
        if !source.is_null() {
            CFRelease(source);
        }
    }
}

struct Injector {
    source: CGEventSourceRef,
    state: State,
    events: Sender<Event>,
    status: Arc<Status>,
    /// Where the cursor was put last.
    pos: CGPoint,
    /// Buttons held down (evdev codes), for drag events.
    buttons: BTreeSet<u32>,
    modifiers: Modifiers,
    /// Control and Command swapped when the settings say so.
    keys: KeySwap,
    clicks: Clicks,
    still: Still,
    pressed: Pressed,
    /// This one, for the thread a drop waits on.
    own: Weak<Shared<Injector>>,
    dropping: Dropping,
    wheel: WheelLines,
    /// evdev key codes already logged as having no macOS key.
    unmapped: BTreeSet<u32>,
    moves: u64,
    coalesced: u64,
    stats_at: Instant,
    ignored_logged: Ignored,
    /// What posting a move takes here, averaged as it goes.
    cost: InputCost,
    /// What a move takes until the cursor is there, averaged as it goes.
    landed: InputCost,
    landing: Landing,
    /// Kept from stroke to stroke, so a motion allocates nothing.
    places: Vec<Pos>,
}

// SAFETY: the event source is a Core Foundation object, not bound to the
// thread that made it, and the injector is used by one thread at a time,
// under the lock of its `Shared`.
unsafe impl Send for Injector {}

impl Injector {
    fn new(screen: Screen, events: Sender<Event>, status: Arc<Status>) -> Injector {
        // SAFETY: plain calls; a null source is allowed everywhere it is used.
        let (source, pos) = unsafe {
            let source = CGEventSourceCreate(HID_SYSTEM_STATE);
            if !source.is_null() {
                // Local mouse and keys are not held back after a posted event.
                CGEventSourceSetLocalEventsSuppressionInterval(source, 0.0);
            }
            let probe = CGEventCreate(std::ptr::null_mut());
            let pos = if probe.is_null() {
                CGPoint { x: 0.0, y: 0.0 }
            } else {
                let p = CGEventGetLocation(probe);
                CFRelease(probe);
                p
            };
            (source, pos)
        };
        Injector {
            source,
            state: State::new(screen),
            events,
            status,
            pos,
            buttons: BTreeSet::new(),
            modifiers: Modifiers::default(),
            keys: KeySwap::default(),
            clicks: Clicks::default(),
            still: Still::default(),
            pressed: Pressed::default(),
            own: Weak::new(),
            dropping: Dropping::default(),
            wheel: WheelLines::default(),
            unmapped: BTreeSet::new(),
            moves: 0,
            coalesced: 0,
            stats_at: Instant::now(),
            ignored_logged: Ignored::default(),
            cost: MOVE_COST,
            landed: LAND_COST,
            landing: Landing::default(),
            places: Vec::new(),
        }
    }

    /// How many positions of a stroke go in together: every one of as many
    /// as the window server takes in [`SHAPE_BUDGET`], and of more those the
    /// shape takes, as many as can be posted in that time and
    /// [`SHAPE_LEAST`] in any case.
    ///
    /// [`SHAPE_BUDGET`]: crate::inject::SHAPE_BUDGET
    fn keep(&self) -> Keep {
        let all = self.landed.keep().most;
        Keep {
            all,
            most: self.cost.keep().most.max(all).max(SHAPE_LEAST),
        }
    }

    fn update_screen(&mut self, screen: Screen) {
        if *self.state.screen() == screen {
            return;
        }
        log(format!("screen area {screen}"));
        self.state.set_screen(screen.clone());
        let _ = self.events.send(Event::Screen(screen));
    }

    /// Lets go of what is still held down.
    fn release(&mut self) {
        let mut batch = vec![Cmd::Disconnected];
        self.apply(&mut batch);
        // Nothing waits any more.
        for op in self.dropping.end() {
            self.put(op);
        }
    }

    fn apply(&mut self, batch: &mut Vec<Cmd>) {
        self.coalesced += coalesce(batch, &self.state, self.keep()) as u64;
        let mut ops = Vec::new();
        let was = self.state.entered();
        for c in batch.iter() {
            self.state.handle(*c, &mut ops);
        }
        if was && !self.state.entered() && self.state.ignored != self.ignored_logged {
            log(format!("ignored so far: {:?}", self.state.ignored));
            self.ignored_logged = self.state.ignored;
        }
        for op in ops {
            self.post(op);
        }
    }

    fn post(&mut self, op: Op) {
        let Some(op) = self.dropping.next(op) else {
            return;
        };
        if !(matches!(
            op,
            Op::Button {
                down: false,
                code: BTN_LEFT
            }
        ) && dnd::sink_mac::drops_next()
            && self.drop_files(op))
        {
            self.put(op);
        }
    }

    /// Has `up`, the button-up of files dragged here, go in once the drag saw
    /// where the mouse is and what is there answers, and what comes until then
    /// behind it ([`Dropping`]), once a slow program there took the files.
    /// Waited for on a thread of its own: keys go in meanwhile. False when there
    /// is none.
    fn drop_files(&mut self, up: Op) -> bool {
        let Some(shared) = self.own.upgrade() else {
            return false;
        };
        let at = (self.pos.x, self.pos.y);
        let to = Op::MoveTo {
            x: at.0 as f32,
            y: at.1 as f32,
        };
        let n = self.dropping.begin(up);
        let waits = thread::Builder::new().name("drop".into()).spawn(move || {
            let move_there = || shared.lock().put(to);
            if !dnd::sink_mac::see_move(at, move_there, SEE_MOVE_WAIT) {
                log("file drag: it saw no move before its button goes up");
            }
            let mut inj = shared.lock();
            if let Some(up) = inj.dropping.up(n) {
                inj.put(up);
            }
            drop(inj);
            dnd::sink_mac::lands(LANDS_WAIT);
            let mut inj = shared.lock();
            for op in inj.dropping.landed(n) {
                inj.post(op);
            }
        });
        if let Err(e) = &waits {
            log(format!("file drag: no thread for its drop: {e}"));
            self.dropping.end();
        }
        waits.is_ok()
    }

    fn put(&mut self, op: Op) {
        if let Op::Button { code, down } = op
            && let Some(b) = mac_button(code)
            && (self
                .pressed
                .move_first(b.number as isize, down, (self.pos.x, self.pos.y))
                | (!down && self.still.needs_move(dnd::sink_mac::carrying())))
        {
            self.put(Op::MoveTo {
                x: self.pos.x as f32,
                y: self.pos.y as f32,
            });
        }
        // SAFETY: each event is created, filled, posted and released here.
        unsafe {
            let event = match op {
                Op::MoveTo { x, y } => {
                    let to = CGPoint {
                        x: f64::from(x),
                        y: f64::from(y),
                    };
                    let held = self.buttons.iter().next().and_then(|c| mac_button(*c));
                    let (ty, number) = held.map_or((MOUSE_MOVED, 0), |b| (b.dragged, b.number));
                    if self.landing.posting(ty, taken(ty)) && proto::status::verbose() {
                        log(format!("moves of type {ty} taken again, waiting for them"));
                    }
                    let e = CGEventCreateMouseEvent(self.source, ty, to, number);
                    if !e.is_null() {
                        // Between whole points, so the deltas of moves by
                        // fractions add up to how far the cursor went.
                        CGEventSetIntegerValueField(
                            e,
                            MOUSE_DELTA_X,
                            (to.x.round() - self.pos.x.round()) as i64,
                        );
                        CGEventSetIntegerValueField(
                            e,
                            MOUSE_DELTA_Y,
                            (to.y.round() - self.pos.y.round()) as i64,
                        );
                        if held.is_some() {
                            CGEventSetIntegerValueField(e, MOUSE_BUTTON_NUMBER, number.into());
                        }
                    }
                    self.pos = to;
                    self.still.moved();
                    self.moves += 1;
                    self.status.count_motion();
                    e
                }
                Op::Button { code, down } => {
                    let Some(b) = mac_button(code) else {
                        return;
                    };
                    let clicks = if down {
                        self.still.press(!self.buttons.is_empty());
                        self.buttons.insert(code);
                        self.clicks
                            .press(b.number, (self.pos.x, self.pos.y), Instant::now())
                    } else {
                        self.buttons.remove(&code);
                        self.clicks.release(b.number, (self.pos.x, self.pos.y))
                    };
                    // Of a button whose press goes on from a strip: posted
                    // there.
                    if self.pressed.waits(Click {
                        button: b.number as isize,
                        down,
                        at: (self.pos.x, self.pos.y),
                        clicks,
                        flags: self.modifiers.flags(),
                    }) {
                        return;
                    }
                    let ty = if down { b.down } else { b.up };
                    let e = CGEventCreateMouseEvent(self.source, ty, self.pos, b.number);
                    if !e.is_null() {
                        CGEventSetIntegerValueField(e, MOUSE_BUTTON_NUMBER, b.number.into());
                        CGEventSetIntegerValueField(e, MOUSE_CLICK_STATE, clicks);
                    }
                    e
                }
                Op::Scroll { dx, dy } => {
                    let Some(scroll) = self.wheel.scroll(dx, dy) else {
                        return;
                    };
                    let (v, h) = scroll.lines;
                    let e = CGEventCreateScrollWheelEvent2(self.source, SCROLL_LINE, 2, v, h, 0);
                    if let Some((fixed, points)) = scroll.parts
                        && !e.is_null()
                    {
                        for (field, lines) in [
                            (SCROLL_FIXED_DELTA_AXIS_1, fixed.0),
                            (SCROLL_FIXED_DELTA_AXIS_2, fixed.1),
                        ] {
                            CGEventSetDoubleValueField(e, field, lines);
                        }
                        for (field, n) in [
                            (SCROLL_POINT_DELTA_AXIS_1, points.0),
                            (SCROLL_POINT_DELTA_AXIS_2, points.1),
                        ] {
                            CGEventSetIntegerValueField(e, field, n.into());
                        }
                    }
                    e
                }
                Op::Key { code, down } => {
                    let code = self.keys.key(code, down, swap_control_command());
                    if let Some(k) = KoreanKey::of(code) {
                        if down {
                            on_main(move || korean_key(k));
                        }
                        return;
                    }
                    let Some(key) = evdev_to_mac(code) else {
                        if self.unmapped.insert(code) {
                            log(format!("no macOS key for evdev key {code}, dropping it"));
                        }
                        return;
                    };
                    self.modifiers.update(code, down);
                    CGEventCreateKeyboardEvent(self.source, key, down)
                }
            };
            if event.is_null() {
                return;
            }
            CGEventSetFlags(event, self.modifiers.flags());
            if matches!(op, Op::MoveTo { .. }) {
                dnd::sink_mac::move_goes_in();
            }
            let started = Instant::now();
            CGEventPost(HID_EVENT_TAP, event);
            if matches!(op, Op::MoveTo { .. }) {
                self.cost.measured(started.elapsed(), 1);
            }
            CFRelease(event);
        }
    }

    fn log_stats(&mut self) {
        let elapsed = self.stats_at.elapsed();
        if elapsed < STATS_EVERY {
            return;
        }
        if self.moves > 0 && proto::status::verbose() {
            log(format!(
                "current rate {} Hz (coalesced {})",
                (self.moves as f64 / elapsed.as_secs_f64()).round(),
                self.coalesced
            ));
        }
        self.moves = 0;
        self.coalesced = 0;
        self.stats_at = Instant::now();
    }
}

impl MoveNow for Injector {
    /// Quartz takes positions in points as doubles.
    const FRACTIONS: bool = true;

    fn cmds_now(&mut self, cmds: &mut Vec<Cmd>) -> bool {
        self.apply(cmds);
        true
    }

    /// One posted move, as `apply` does for a lone motion, with no
    /// allocation; a drag while a button is held, as there.
    fn move_now(&mut self, p: Pos) -> bool {
        let Some(p) = self.state.motion(p) else {
            return true;
        };
        self.post(p.move_to());
        self.log_stats();
        true
    }

    /// One posted move for each place [`State::path`] keeps, in order.
    fn path_now(&mut self, points: &[Pos]) -> bool {
        let mut places = std::mem::take(&mut self.places);
        self.state.path(points, self.keep(), &mut places);
        for p in &places {
            self.post(p.move_to());
        }
        self.places = places;
        self.log_stats();
        true
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        if !self.source.is_null() {
            // SAFETY: created in `new`, not used after this.
            unsafe { CFRelease(self.source) };
        }
    }
}
