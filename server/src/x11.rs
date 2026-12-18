//! Linux server in an X11 session (Xfce and other X11 desktops): input capture
//! through XInput 2 raw events and core grabs.
//!
//! While local, XInput 2 raw motion on the root window says that the mouse
//! moved; the pointer is then looked up (`QueryPointer`) and checked against
//! the client side edges. Raw button events keep track of buttons held
//! locally, so a drag does not cross over. Raw events are read on a second
//! connection: the X server sends none to the client that holds a core grab,
//! and they are wanted while grabbed too. On entering, the pointer and the
//! keyboard are grabbed, the cursor is hidden and held in the middle of the
//! monitor it entered from, and the moves are the raw (unaccelerated) motion
//! values, as Raw Input gives them on Windows. Buttons, wheel (buttons 4 to 7)
//! and keys come from the grab; an X key code is the evdev code plus 8.
//! Leaving lets go of the grabs and puts the cursor just inside the edge it
//! left by.
//!
//! The clipboard is shared through the `CLIPBOARD` selection (text, HTML and
//! PNG; see `clip::x11`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clip::{ClipError, Clipboard};
use proto::status::Status;
use proto::{BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, Msg};
use rustix::event::{PollFd, PollFlags, Timespec};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event as XEvent;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use crate::edge::Rect;
use crate::engine::{Engine, Out};
use crate::layout::{self, Root};
use crate::mac_logic::{desktop, monitor_at};
use crate::pointer;
use crate::{
    Capture, CaptureParams, Event, MotionOut, ServerConfig, ServerError, serve, start_time,
};

/// Longest wait on the X connection before the stop flag is looked at.
const POLL: Duration = Duration::from_millis(10);
const HOUSEKEEPING_EVERY: Duration = Duration::from_secs(1);
/// How far the hidden cursor may drift from where it is held before it is
/// put back, in pixels along either axis.
const DRIFT: i32 = 64;
/// How long after a failed grab the edges are not looked at.
const GRAB_RETRY: Duration = Duration::from_secs(1);
/// X key codes are evdev key codes plus this.
const KEYCODE_OFFSET: u8 = 8;
const NOTCH: i32 = proto::WHEEL_DELTA;
/// `XIAllMasterDevices`.
const ALL_MASTER_DEVICES: u16 = 1;
/// How many X errors are logged before the rest are only counted.
const ERRORS_LOGGED: u64 = 10;

/// Whether this process runs in an X11 session rather than a Wayland one:
/// `XDG_SESSION_TYPE` says x11, or there is an X display and no Wayland one.
pub(crate) fn x11_session() -> bool {
    let var = |name| std::env::var(name).ok();
    is_x11(
        var("XDG_SESSION_TYPE").as_deref(),
        var("WAYLAND_DISPLAY").as_deref(),
        var("DISPLAY").as_deref(),
    )
}

fn is_x11(session_type: Option<&str>, wayland: Option<&str>, display: Option<&str>) -> bool {
    let set = |v: Option<&str>| v.is_some_and(|v| !v.is_empty());
    session_type == Some("x11") || (!set(wayland) && set(display))
}

/// Runs the server until a fatal error or a quit request. Blocks.
pub(crate) fn run(
    cfg: ServerConfig,
    watch: Arc<layout::Watch>,
    status: Arc<Status>,
) -> Result<(), ServerError> {
    start_time();
    // Before listening: a missing display or extension ends the server here.
    let x = X::connect().map_err(ServerError::Capture)?;
    log!("X11 session: input capture through XInput 2 and grabs");
    log_monitors(&x.monitors());
    drop(x);
    let (listener, udp) = crate::bind_ports(cfg.listen)?;
    log!("listening on {} (tcp+udp)", listener.local_addr()?);
    serve(
        listener,
        udp,
        &cfg,
        watch,
        status,
        start_capture,
        open_clipboard,
    )
}

fn open_clipboard() -> Result<Box<dyn Clipboard + Send>, ClipError> {
    Ok(Box::new(clip::x11::X11Clipboard::new()?))
}

/// The X connections and what the capture uses of them.
struct X {
    /// Grabs, pointer queries and warps; the grabbed input arrives here.
    conn: RustConnection,
    /// Raw events. The X server does not send them to the client holding a
    /// core grab, so they come on a connection of their own.
    raw: RustConnection,
    root: xproto::Window,
    randr: bool,
    xfixes: bool,
    /// An empty cursor, shown while the pointer is grabbed.
    blank: xproto::Cursor,
}

impl X {
    /// Connects twice to the display in `DISPLAY` and checks for XInput 2.2.
    fn connect() -> Result<X, String> {
        let open =
            || RustConnection::connect(None).map_err(|e| format!("cannot open the X display: {e}"));
        let (conn, screen_num) = open()?;
        let (raw, _) = open()?;
        let root = conn.setup().roots[screen_num].root;
        let xi = raw
            .extension_information(xinput::X11_EXTENSION_NAME)
            .map_err(|e| format!("X connection: {e}"))?
            .is_some();
        // 2.1 and later get raw events while another client grabs.
        let version = if xi {
            raw.xinput_xi_query_version(2, 2)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|v| (v.major_version, v.minor_version))
        } else {
            None
        };
        if !version.is_some_and(|v| v >= (2, 2)) {
            return Err(format!(
                "the X server has no XInput 2.2 (found {version:?}), which the input capture needs"
            ));
        }
        let randr = conn
            .randr_query_version(1, 5)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|v| (v.major_version, v.minor_version) >= (1, 5));
        let xfixes = conn
            .xfixes_query_version(4, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|v| v.major_version >= 4);
        let blank = blank_cursor(&conn, root).map_err(|e| format!("X connection: {e}"))?;
        Ok(X {
            conn,
            raw,
            root,
            randr,
            xfixes,
            blank,
        })
    }

    /// Asks for raw motion and buttons from every master device, and for key
    /// releases that are not sent for auto repeat.
    fn select_input(&self) -> Result<(), String> {
        let mask = xinput::XIEventMask::RAW_MOTION
            | xinput::XIEventMask::RAW_BUTTON_PRESS
            | xinput::XIEventMask::RAW_BUTTON_RELEASE;
        self.raw
            .xinput_xi_select_events(
                self.root,
                &[xinput::EventMask {
                    deviceid: ALL_MASTER_DEVICES,
                    mask: vec![mask],
                }],
            )
            .map_err(|e| e.to_string())?
            .check()
            .map_err(|e| format!("selecting XInput 2 raw events: {e}"))?;
        let detectable = self
            .conn
            .xkb_use_extension(1, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .filter(|r| r.supported)
            .and_then(|_| {
                let flag = xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT;
                let none = xkb::BoolCtrl::from(0u32);
                self.conn
                    .xkb_per_client_flags(
                        xkb::ID::USE_CORE_KBD.into(),
                        flag,
                        flag,
                        none,
                        none,
                        none,
                    )
                    .ok()?
                    .reply()
                    .ok()
            })
            .is_some_and(|r| {
                r.supported & xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT != 0u32.into()
            });
        if !detectable {
            log!("no detectable auto repeat: a held key reaches the client as repeated presses");
        }
        Ok(())
    }

    /// The RandR monitors, or the root window when there are none.
    fn monitors(&self) -> Vec<Rect> {
        let mut out = Vec::new();
        if self.randr
            && let Ok(Ok(m)) = randr::get_monitors(&self.conn, self.root, true).map(|c| c.reply())
        {
            out.extend(m.monitors.iter().map(|m| Rect {
                left: i32::from(m.x),
                top: i32::from(m.y),
                right: i32::from(m.x) + i32::from(m.width),
                bottom: i32::from(m.y) + i32::from(m.height),
            }));
        }
        out.retain(|r| r.width() > 0 && r.height() > 0);
        if out.is_empty()
            && let Ok(Ok(g)) = self.conn.get_geometry(self.root).map(|c| c.reply())
        {
            out.push(Rect {
                left: 0,
                top: 0,
                right: i32::from(g.width),
                bottom: i32::from(g.height),
            });
        }
        out
    }

    fn pointer(&self) -> Result<(i32, i32), String> {
        let p = self
            .conn
            .query_pointer(self.root)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        Ok((i32::from(p.root_x), i32::from(p.root_y)))
    }

    fn warp(&self, (x, y): (i32, i32)) {
        let c = |v: i32| v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let _ = self
            .conn
            .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, c(x), c(y));
    }

    /// Grabs the pointer and the keyboard, hides the cursor and puts it at
    /// `at`. On failure nothing stays grabbed.
    fn grab(&self, at: (i32, i32)) -> Result<(), String> {
        let mask = xproto::EventMask::BUTTON_PRESS
            | xproto::EventMask::BUTTON_RELEASE
            | xproto::EventMask::POINTER_MOTION;
        let pointer = self
            .conn
            .grab_pointer(
                false,
                self.root,
                mask,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
                x11rb::NONE,
                self.blank,
                x11rb::CURRENT_TIME,
            )
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?
            .status;
        if pointer != xproto::GrabStatus::SUCCESS {
            return Err(format!("the pointer: {pointer:?}"));
        }
        let keyboard = self
            .conn
            .grab_keyboard(
                false,
                self.root,
                x11rb::CURRENT_TIME,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
            )
            .map_err(|e| e.to_string())
            .and_then(|c| c.reply().map_err(|e| e.to_string()))
            .map(|r| r.status);
        match keyboard {
            Ok(s) if s == xproto::GrabStatus::SUCCESS => {}
            other => {
                let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
                let _ = self.conn.flush();
                return Err(match other {
                    Ok(s) => format!("the keyboard: {s:?}"),
                    Err(e) => format!("the keyboard: {e}"),
                });
            }
        }
        self.warp(at);
        if self.xfixes {
            let _ = self.conn.xfixes_hide_cursor(self.root);
        }
        let _ = self.conn.flush();
        Ok(())
    }

    /// Lets go of the grabs, shows the cursor and puts it at `to`. Waits
    /// until the X server has done so: when the capture stops, the connection
    /// closes next, and requests still unread then are dropped.
    fn release(&self, to: (i32, i32)) {
        let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        if self.xfixes {
            let _ = self.conn.xfixes_show_cursor(self.root);
        }
        self.warp(to);
        let _ = self.conn.get_input_focus().map(|c| c.reply());
    }
}

/// A 1x1 cursor with nothing drawn.
fn blank_cursor(
    conn: &RustConnection,
    root: xproto::Window,
) -> Result<xproto::Cursor, Box<dyn std::error::Error>> {
    let pixmap = conn.generate_id()?;
    conn.create_pixmap(1, pixmap, root, 1, 1)?;
    let gc = conn.generate_id()?;
    conn.create_gc(
        gc,
        pixmap,
        &xproto::CreateGCAux::new().foreground(0).background(0),
    )?;
    conn.poly_fill_rectangle(
        pixmap,
        gc,
        &[xproto::Rectangle {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        }],
    )?;
    let cursor = conn.generate_id()?;
    conn.create_cursor(cursor, pixmap, pixmap, 0, 0, 0, 0, 0, 0, 0, 0)?;
    conn.free_gc(gc)?;
    conn.free_pixmap(pixmap)?;
    Ok(cursor)
}

fn log_monitors(monitors: &[Rect]) {
    for (i, r) in monitors.iter().enumerate() {
        log!(
            "monitor {i}: ({}, {}) {}x{}",
            r.left,
            r.top,
            r.width(),
            r.height()
        );
    }
}

/// What a core button press while grabbed is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Press {
    Button(u8),
    /// A wheel notch in the protocol's units (positive dy = up, dx = right).
    Wheel(i32, i32),
}

/// X pointer button numbers: 1 left, 2 middle, 3 right, 4 to 7 the wheel
/// (up, down, left, right), 8 back, 9 forward.
fn press_of(detail: u32) -> Option<Press> {
    Some(match detail {
        1 => Press::Button(BUTTON_LEFT),
        2 => Press::Button(BUTTON_MIDDLE),
        3 => Press::Button(BUTTON_RIGHT),
        4 => Press::Wheel(0, NOTCH),
        5 => Press::Wheel(0, -NOTCH),
        6 => Press::Wheel(-NOTCH, 0),
        7 => Press::Wheel(NOTCH, 0),
        8 => Press::Button(BUTTON_BACK),
        9 => Press::Button(BUTTON_FORWARD),
        _ => return None,
    })
}

fn fp(v: xinput::Fp3232) -> f64 {
    f64::from(v.integral) + f64::from(v.frac) / 4_294_967_296.0
}

/// The x and y motion of a raw event: the values of axes 0 and 1. `mask` has
/// a bit for each axis that has a value, and `values` lists those in order.
fn raw_xy(mask: &[u32], values: &[xinput::Fp3232]) -> (f64, f64) {
    let (mut x, mut y) = (0.0, 0.0);
    let mut i = 0;
    for axis in 0..mask.len() * 32 {
        if mask[axis / 32] & (1 << (axis % 32)) == 0 {
            continue;
        }
        let Some(v) = values.get(i) else {
            break;
        };
        match axis {
            0 => x = fp(*v),
            1 => y = fp(*v),
            _ => break,
        }
        i += 1;
    }
    (x, y)
}

/// Turns fractional motion into whole pixels, keeping the remainder.
#[derive(Debug, Default, Clone, Copy)]
struct Accum {
    x: f64,
    y: f64,
}

impl Accum {
    fn take(&mut self, dx: f64, dy: f64) -> (i32, i32) {
        self.x += dx;
        self.y += dy;
        let (ix, iy) = (self.x.trunc(), self.y.trunc());
        self.x -= ix;
        self.y -= iy;
        (ix as i32, iy as i32)
    }
}

struct X11Capture {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Capture for X11Capture {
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
        Ok(Ok(())) => Ok(Box::new(X11Capture { stop, thread })),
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

/// What to do with the local cursor after an event.
#[derive(Debug, Clone, Copy)]
enum CursorAction {
    /// Grab, hide the cursor and hold it at the point.
    Hold((i32, i32)),
    /// Let go and put the cursor at the point.
    Release((i32, i32)),
}

#[derive(Default)]
struct Stats {
    moves: u64,
    motions_logged: u64,
    errors_logged: u64,
}

struct Ctx {
    x: X,
    roots: Vec<Root>,
    engine: Engine,
    motion: MotionOut,
    events: mpsc::Sender<Event>,
    out: Vec<Out>,
    monitors: Vec<Rect>,
    moves: Accum,
    /// Where the hidden cursor is held while remote.
    held: Option<(i32, i32)>,
    /// When the last grab failed.
    grab_failed: Option<Instant>,
    x_errors: u64,
    stats: Stats,
}

impl Ctx {
    fn on_event(&mut self, ev: XEvent) -> Result<(), String> {
        let out = &mut self.out;
        match ev {
            XEvent::XinputRawMotion(e) => {
                if self.engine.is_remote() {
                    self.stats.moves += 1;
                    let (dx, dy) = raw_xy(&e.valuator_mask, &e.axisvalues_raw);
                    let (dx, dy) = self.moves.take(dx, dy);
                    if dx != 0 || dy != 0 {
                        self.engine.on_raw_motion(dx, dy, out);
                    }
                } else if self.grab_failed.is_none_or(|t| t.elapsed() >= GRAB_RETRY) {
                    let at = self.x.pointer()?;
                    if let Some(desk) = desktop(&self.monitors) {
                        let monitors = &self.monitors;
                        let hits = layout::probe(&self.roots, at, desk, monitors, || {
                            monitor_at(monitors, at)
                        });
                        self.engine.on_local_move(&hits, out);
                    }
                }
            }
            // Only buttons held while local matter here: the engine does not
            // cross over during a drag. While remote the grab reports them.
            XEvent::XinputRawButtonPress(e) | XEvent::XinputRawButtonRelease(e)
                if !self.engine.is_remote() =>
            {
                if let Some(Press::Button(b)) = press_of(e.detail) {
                    let down = e.event_type == xinput::RAW_BUTTON_PRESS_EVENT;
                    self.engine.on_button(b, down, out);
                }
            }
            XEvent::ButtonPress(e) => match press_of(u32::from(e.detail)) {
                Some(Press::Button(b)) => {
                    self.engine.on_button(b, true, out);
                }
                Some(Press::Wheel(dx, dy)) => {
                    self.engine.on_wheel(dx, dy, out);
                }
                None => {}
            },
            XEvent::ButtonRelease(e) => {
                if let Some(Press::Button(b)) = press_of(u32::from(e.detail)) {
                    self.engine.on_button(b, false, out);
                }
            }
            XEvent::KeyPress(e) | XEvent::KeyRelease(e) => {
                if let Some(code) = e.detail.checked_sub(KEYCODE_OFFSET) {
                    let down = e.response_type & 0x7f == xproto::KEY_PRESS_EVENT;
                    self.engine.on_evdev_key(u32::from(code), down, out);
                }
            }
            XEvent::MotionNotify(e) => {
                if let Some(at) = self.held {
                    let (x, y) = (i32::from(e.root_x), i32::from(e.root_y));
                    if (x - at.0).abs() > DRIFT || (y - at.1).abs() > DRIFT {
                        self.x.warp(at);
                        let _ = self.x.conn.flush();
                    }
                }
            }
            XEvent::Error(e) => {
                self.x_errors += 1;
                if self.x_errors <= ERRORS_LOGGED {
                    log!("X error: {e:?}");
                }
            }
            _ => {}
        }
        self.flush_all();
        Ok(())
    }

    /// Carries out queued outputs and the cursor actions they lead to.
    fn flush_all(&mut self) {
        while let Some(action) = self.flush() {
            match action {
                CursorAction::Hold(at) => match self.x.grab(at) {
                    Ok(()) => {
                        self.held = Some(at);
                        self.moves = Accum::default();
                        self.grab_failed = None;
                    }
                    Err(e) => {
                        if self.grab_failed.is_none() {
                            log!("cannot grab {e} (another program holds it), staying here");
                        }
                        self.grab_failed = Some(Instant::now());
                        self.engine.release(&mut self.out);
                    }
                },
                CursorAction::Release(to) => {
                    self.held = None;
                    self.x.release(to);
                }
            }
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
            }
        }
        action
    }

    /// Picks up a changed monitor layout while local.
    fn refresh_monitors(&mut self) {
        if self.engine.is_remote() {
            return;
        }
        let now = self.x.monitors();
        if !now.is_empty() && now != self.monitors {
            log_monitors(&now);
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
        log!("current rate {motions} Hz (raw motion events {moves}/s, send errors {errors}){at}");
    }

    /// Handles every event that arrived on either connection; an error when
    /// one broke.
    fn drain(&mut self) -> Result<(), String> {
        loop {
            let ev = match self.x.raw.poll_for_event() {
                Ok(None) => self.x.conn.poll_for_event(),
                r => r,
            };
            match ev {
                Ok(Some(ev)) => self.on_event(ev)?,
                Ok(None) => return Ok(()),
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    /// Waits until an X connection is readable or `POLL` passed.
    fn wait(&self) {
        let mut fds = [
            PollFd::new(self.x.conn.stream(), PollFlags::IN),
            PollFd::new(self.x.raw.stream(), PollFlags::IN),
        ];
        let t = Timespec {
            tv_sec: 0,
            tv_nsec: POLL.as_nanos() as _,
        };
        let _ = rustix::event::poll(&mut fds, Some(&t));
    }
}

fn capture_thread(
    p: CaptureParams,
    stop: Arc<AtomicBool>,
    ready: mpsc::SyncSender<Result<(), String>>,
) {
    let x = match X::connect().and_then(|x| x.select_input().map(|()| x)) {
        Ok(x) => x,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let monitors = x.monitors();
    if monitors.is_empty() {
        let _ = ready.send(Err("no monitor found".into()));
        return;
    }
    let roots = p.engine.roots();
    let mut c = Ctx {
        x,
        roots,
        engine: p.engine,
        motion: p.motion,
        events: p.events,
        out: Vec::new(),
        monitors,
        moves: Accum::default(),
        held: None,
        grab_failed: None,
        x_errors: 0,
        stats: Stats::default(),
    };
    let _ = ready.send(Ok(()));
    log!("input capture started");

    let mut next = Instant::now() + HOUSEKEEPING_EVERY;
    let mut broken = None;
    while !stop.load(Ordering::Acquire) {
        // Housekeeping first: its replies may queue events, which the drain
        // below then handles before waiting on the socket again.
        if Instant::now() >= next {
            next = Instant::now() + HOUSEKEEPING_EVERY;
            c.refresh_monitors();
            c.log_stats();
        }
        if let Err(e) = c.drain() {
            broken = Some(e);
            break;
        }
        c.wait();
    }

    let was_remote = c.engine.is_remote();
    c.engine.release(&mut c.out);
    c.flush_all();
    match broken {
        Some(e) => log!("input capture ended, X connection: {e}"),
        None if was_remote => log!("input capture stopped while remote, local input released"),
        None => log!("input capture stopped"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(integral: i32, frac: u32) -> xinput::Fp3232 {
        xinput::Fp3232 { integral, frac }
    }

    #[test]
    fn picks_x11_from_the_session_type_or_the_displays() {
        assert!(is_x11(Some("x11"), Some("wayland-0"), Some(":0")));
        assert!(is_x11(None, None, Some(":0")));
        assert!(!is_x11(Some("wayland"), Some("wayland-0"), Some(":0")));
        assert!(!is_x11(None, None, None));
        assert!(!is_x11(None, Some(""), Some("")));
    }

    #[test]
    fn x_buttons_map_to_protocol_buttons_and_wheel_notches() {
        assert_eq!(press_of(1), Some(Press::Button(BUTTON_LEFT)));
        assert_eq!(press_of(2), Some(Press::Button(BUTTON_MIDDLE)));
        assert_eq!(press_of(3), Some(Press::Button(BUTTON_RIGHT)));
        assert_eq!(press_of(8), Some(Press::Button(BUTTON_BACK)));
        assert_eq!(press_of(9), Some(Press::Button(BUTTON_FORWARD)));
        // Protocol: positive dy is up, positive dx is right.
        assert_eq!(press_of(4), Some(Press::Wheel(0, 120)));
        assert_eq!(press_of(5), Some(Press::Wheel(0, -120)));
        assert_eq!(press_of(6), Some(Press::Wheel(-120, 0)));
        assert_eq!(press_of(7), Some(Press::Wheel(120, 0)));
        assert_eq!(press_of(10), None);
    }

    #[test]
    fn raw_motion_takes_axes_0_and_1_only() {
        // Both axes, half a pixel on x.
        assert_eq!(raw_xy(&[0b11], &[v(3, 1 << 31), v(-2, 0)]), (3.5, -2.0));
        // Only y moved.
        assert_eq!(raw_xy(&[0b10], &[v(4, 0)]), (0.0, 4.0));
        // A scroll axis (3) after x is left out.
        assert_eq!(raw_xy(&[0b1001], &[v(1, 0), v(15, 0)]), (1.0, 0.0));
        // Too few values for the mask.
        assert_eq!(raw_xy(&[0b11], &[v(1, 0)]), (1.0, 0.0));
        assert_eq!(raw_xy(&[], &[]), (0.0, 0.0));
    }

    #[test]
    fn fractions_add_up_to_whole_pixels() {
        let mut a = Accum::default();
        assert_eq!(a.take(0.6, -0.6), (0, 0));
        assert_eq!(a.take(0.6, -0.6), (1, -1));
        assert_eq!(a.take(2.0, 0.0), (2, 0));
    }
}
