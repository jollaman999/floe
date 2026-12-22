//! The macOS injector: Quartz events posted at the HID level, on a thread of
//! its own, and for motion on the motion thread (see `DirectMotion`).
//!
//! The screen is every active display together, in global display points
//! (origin at the top left of the main display); it is looked at again once a
//! second and a change is reported as [`Event::Screen`]. Posting events needs
//! the Accessibility permission (Privacy & Security), given to the program or
//! to the terminal it runs in.

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::ptr::null;
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use proto::mac_keys::evdev_to_mac;
use proto::status::Status;

use crate::ClientError;
use crate::cliplink::ClipLink;
use crate::inject::{
    Cmd, CmdReceiver, Ignored, InputCost, MoveNow, Op, Pos, Rect, Screen, Shared, State,
    cmd_channel, coalesce,
};
use crate::mac_logic::{Clicks, KeySwap, Modifiers, WheelLines, mac_button, swap_control_command};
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
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventPost(tap: u32, event: CGEventRef);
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
}

#[cfg_attr(
    target_os = "macos",
    link(name = "ApplicationServices", kind = "framework")
)]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> u8;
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

/// How long the thread waits for commands before it looks at the screen
/// layout and the statistics.
const POLL: Duration = Duration::from_millis(100);
const SCREEN_EVERY: Duration = Duration::from_secs(1);
const STATS_EVERY: Duration = Duration::from_secs(1);
/// What posting one move costs before it is measured here: taken as dear as
/// `SendInput` on Windows, not measured on a Mac.
const MOVE_COST: InputCost = InputCost::new(Duration::from_micros(350));

/// What the status says while the needed permission is missing.
pub(crate) const ACCESS_WAIT: &str = "waiting for Accessibility: allow Floe (or the terminal it \
     runs in) under System Settings > Privacy & Security > Accessibility; it goes on by itself";
/// How often the permission is looked at again while it is missing.
pub(crate) const ACCESS_POLL: Duration = Duration::from_secs(2);

fn log(msg: impl AsRef<str>) {
    eprintln!("{} client: {}", crate::APP, msg.as_ref());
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
    let direct = shared.clone();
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

/// The `inject` thread: runs until every command sender is gone; returns why.
fn run(shared: &Shared<Injector>, rx: &CmdReceiver) -> String {
    let mut batch = Vec::new();
    let mut screen_at = Instant::now();
    loop {
        match rx.recv_timeout(POLL) {
            Ok(c) => {
                batch.push(c);
                batch.extend(rx.try_iter());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return "stopped".into(),
        }
        if screen_at.elapsed() >= SCREEN_EVERY {
            screen_at = Instant::now();
            // Read without the lock, so the motion thread does not wait.
            if let Some(screen) = screen() {
                shared.lock().update_screen(screen);
            }
        }
        let mut inj = shared.lock();
        if !batch.is_empty() {
            let received = batch.len();
            inj.apply(&mut batch);
            rx.applied(received);
            batch.clear();
        }
        inj.log_stats();
    }
}

/// The pasteboard, shared with the server; `None` (logged) when it cannot be.
fn join_clipboard() -> Option<Arc<ClipLink>> {
    let link = clip::mac::MacClipboard::new()
        .map_err(|e| e.to_string())
        .and_then(|cb| ClipLink::start(Box::new(cb)).map_err(|e| e.to_string()));
    match link {
        Ok(l) => Some(Arc::new(l)),
        Err(e) => {
            log(format!("clipboard not shared: {e}"));
            None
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
    wheel: WheelLines,
    /// evdev key codes already logged as having no macOS key.
    unmapped: BTreeSet<u32>,
    moves: u64,
    coalesced: u64,
    stats_at: Instant,
    ignored_logged: Ignored,
    /// What posting a move takes here, averaged as it goes.
    cost: InputCost,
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
            wheel: WheelLines::default(),
            unmapped: BTreeSet::new(),
            moves: 0,
            coalesced: 0,
            stats_at: Instant::now(),
            ignored_logged: Ignored::default(),
            cost: MOVE_COST,
            places: Vec::new(),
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
    }

    fn apply(&mut self, batch: &mut Vec<Cmd>) {
        self.coalesced += coalesce(batch, &self.state, self.cost.keep()) as u64;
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
                    self.moves += 1;
                    self.status.count_motion();
                    e
                }
                Op::Button { code, down } => {
                    let Some(b) = mac_button(code) else {
                        return;
                    };
                    let clicks = if down {
                        self.buttons.insert(code);
                        self.clicks
                            .press(b.number, (self.pos.x, self.pos.y), Instant::now())
                    } else {
                        self.buttons.remove(&code);
                        self.clicks.current()
                    };
                    let ty = if down { b.down } else { b.up };
                    let e = CGEventCreateMouseEvent(self.source, ty, self.pos, b.number);
                    if !e.is_null() {
                        CGEventSetIntegerValueField(e, MOUSE_BUTTON_NUMBER, b.number.into());
                        CGEventSetIntegerValueField(e, MOUSE_CLICK_STATE, clicks);
                    }
                    e
                }
                Op::Scroll { dx, dy } => {
                    let (v, h) = self.wheel.lines(dx, dy);
                    if v == 0 && h == 0 {
                        return;
                    }
                    CGEventCreateScrollWheelEvent2(self.source, SCROLL_LINE, 2, v, h, 0)
                }
                Op::Key { code, down } => {
                    let code = self.keys.key(code, down, swap_control_command());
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
        self.state.path(points, self.cost.keep(), &mut places);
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
