//! Linux server on wlroots desktops (Sway, Hyprland, river, Wayfire): input
//! capture through the compositor's own Wayland protocols, as their portals
//! have no InputCapture, or have one that fails to open a session (Sway with
//! xdg-desktop-portal-hyprland installed).
//!
//! While a client is connected, a 1 pixel wide transparent layer-shell
//! surface (a strip) lies on each desktop edge with a client next to it, on
//! the overlay layer. The pointer entering a strip, or pushing outwards while
//! on one, is the edge reached. On entering, the pointer is locked where it is
//! (pointer constraints), its moves are read as relative motion (unaccelerated,
//! as Raw Input and XInput 2 give them elsewhere), the strip takes the
//! keyboard (exclusive keyboard interactivity), the compositor's shortcuts are
//! inhibited so they reach the client, and the cursor is hidden. Buttons,
//! wheel and keys (evdev codes) arrive on the strip and go through the same
//! [`Engine`] as on the other desktops. Leaving (edge back, Scroll Lock, the
//! client gone) unlocks the pointer, gives the keyboard back and puts the
//! cursor just inside the edge it left by: through a virtual pointer when the
//! compositor has one, and the lock's cursor hint otherwise.
//!
//! Which keys are down no protocol tells a client in the background. To cross
//! only while some are held, a strip that is reached first asks for the
//! keyboard: getting it comes with the keys down now, and it is given back at
//! once unless the cursor goes over. The hotkey to the next screen works
//! while the cursor is on a client, where the strip has the keyboard.
//!
//! The clipboard is shared through the compositor's data-control protocol
//! (`clip::wlr`).
//!
//! The capture thread sleeps in `poll` on the Wayland socket and on a
//! [`Wake`] that stopping it uses, with a time limit only while something is
//! due (see `State::due_in`).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clip::{ClipError, Clipboard};
use proto::status::Status;
use proto::wake::Wake;
use proto::{
    BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, Cross, Msg, SUBPIXELS,
};
use rustix::event::{PollFd, PollFlags, poll};
use wayland_client::backend::{ReadEventsGuard, WaylandError};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1, zwp_keyboard_shortcuts_inhibitor_v1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1, zwp_pointer_constraints_v1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1, zwp_relative_pointer_v1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

use crate::edge::Rect;
use crate::engine::{Engine, Out, key_bit};
use crate::layout::{self, Root};
use crate::mac_logic::{desktop, monitor_at, source_size};
use crate::{
    Capture, CaptureEnd, CaptureParams, Event, MotionOut, ServerConfig, ServerError, Side, serve,
    start_time,
};

const STATS_EVERY: Duration = Duration::from_secs(1);
/// How long after the monitors changed the strips are placed again: a change
/// comes as several events.
const SETTLE: Duration = Duration::from_millis(100);
/// The least time from placing the strips to placing them again.
const PLACE_EVERY: Duration = Duration::from_secs(1);
/// How long the keyboard may be away from a held strip before the capture
/// lets go: Sway takes it and gives it back at once when a keyboard is added
/// or configured again.
const KEYBOARD_GRACE: Duration = Duration::from_millis(250);
/// How long a strip that entered waits for the keyboard focus.
const KEYBOARD_WAIT: Duration = Duration::from_millis(500);
/// How often a strip may ask for the keyboard to see which keys are down.
const LOOK_EVERY: Duration = Duration::from_millis(250);
/// Smooth scrolling (touchpads) in `wl_pointer.axis` units per wheel notch:
/// a wheel notch is 15 there (libinput's degrees).
const SMOOTH_PER_NOTCH: f64 = 15.0;
const NOTCH: i32 = proto::WHEEL_DELTA;
/// What the strips are called to the compositor (`layer_shell` namespace).
const NAMESPACE: &str = "floe-edge";

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

/// The globals the capture cannot do without.
const REQUIRED: [&str; 3] = [
    "zwlr_layer_shell_v1",
    "zwp_pointer_constraints_v1",
    "zwp_relative_pointer_manager_v1",
];

/// What captures the input on a Wayland desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Backend {
    /// The wlroots protocols ([`run`]).
    Wlr,
    /// The InputCapture portal. With `fallback`, the wlroots protocols take
    /// over when it fails before capture starts (see [`fall_back`]).
    Portal { fallback: bool },
}

/// Picks the backend (see [`choose`]) and logs why.
pub(crate) fn backend() -> Backend {
    let portal = input_capture_portal();
    let missing = missing_globals();
    let backend = choose(portal, &missing);
    match (backend, &missing) {
        (Backend::Wlr, _) => {
            log!("no input capture portal; the compositor offers the wlroots protocols");
        }
        (Backend::Portal { fallback: true }, _) => log!(
            "input capture portal found; the compositor offers the wlroots protocols should it \
             fail to start"
        ),
        (Backend::Portal { fallback: false }, _) if portal => {}
        (Backend::Portal { .. }, Ok(missing)) => log!(
            "no input capture portal, and the compositor lacks {}",
            missing.join(", ")
        ),
        (Backend::Portal { .. }, Err(e)) => {
            log!("no input capture portal, and no Wayland compositor to ask: {e}");
        }
    }
    backend
}

/// Whether [`backend`] is the wlroots protocols alone.
pub(crate) fn without_portal() -> bool {
    choose(input_capture_portal(), &missing_globals()) == Backend::Wlr
}

/// The backend for a desktop whose portal has InputCapture (`portal`) and
/// whose compositor lacks the `missing` ones of [`REQUIRED`]: the portal when
/// there is one, with the wlroots protocols behind it when the compositor
/// offers them; the wlroots protocols when there is no portal. With neither,
/// the portal backend runs and says what is missing.
fn choose(portal: bool, missing: &Result<Vec<&str>, String>) -> Backend {
    let wlr = missing.as_ref().is_ok_and(|m| m.is_empty());
    if portal || !wlr {
        Backend::Portal {
            fallback: portal && wlr,
        }
    } else {
        Backend::Wlr
    }
}

/// Whether the wlroots protocols take over from the portal `backend` that
/// failed with `err` before capture started: when the compositor offers them
/// and the portal broke down (a session it would not create or start, no
/// answer), not when the user refused in its dialog.
pub(crate) fn fall_back(backend: Backend, err: &ServerError) -> bool {
    backend == Backend::Portal { fallback: true }
        && matches!(err, ServerError::Capture(e) if !crate::portal::cancelled(e))
}

/// Set while [`run`] runs, for the drag source: its capture edges are
/// layer-shell strips a drop target strip on top would cover.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Whether the wlroots backend is the one capturing.
pub(crate) fn running() -> bool {
    RUNNING.load(Ordering::Acquire)
}

/// Clears [`RUNNING`] when [`run`] returns.
struct Running;

impl Running {
    fn start() -> Running {
        RUNNING.store(true, Ordering::Release);
        Running
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::Release);
    }
}

/// Longest wait for the portal to say whether it has InputCapture: this
/// call may be the one that starts it.
const PORTAL_WAIT: Duration = Duration::from_secs(25);

/// Whether the desktop portal has the InputCapture interface.
fn input_capture_portal() -> bool {
    let bus = zbus::connection::Builder::session().method_timeout(PORTAL_WAIT);
    let Ok(conn) = proto::bus::Connection::open(bus) else {
        return false;
    };
    conn.call_method(
        Some("org.freedesktop.portal.Desktop"),
        "/org/freedesktop/portal/desktop",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.freedesktop.portal.InputCapture", "version"),
    )
    .is_ok()
}

/// The [`REQUIRED`] globals the compositor does not offer.
fn missing_globals() -> Result<Vec<&'static str>, String> {
    struct Probe;
    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Probe {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let (globals, _queue) = registry_queue_init::<Probe>(&conn).map_err(|e| e.to_string())?;
    Ok(globals.contents().with_list(|list| {
        REQUIRED
            .into_iter()
            .filter(|name| !list.iter().any(|g| g.interface == *name))
            .collect()
    }))
}

/// Runs the server until a fatal error or a quit request. Blocks.
pub(crate) fn run(
    cfg: ServerConfig,
    watch: Arc<layout::Watch>,
    status: Arc<Status>,
) -> Result<(), ServerError> {
    start_time();
    // Before listening: a compositor without the protocols ends the server here.
    let (conn, globals, queue) = connect().map_err(ServerError::Capture)?;
    let optional: Vec<&str> = [
        (
            "zwp_keyboard_shortcuts_inhibit_manager_v1",
            "shortcut inhibiting",
        ),
        ("wp_cursor_shape_manager_v1", "cursor shapes"),
        ("zwlr_virtual_pointer_manager_v1", "virtual pointer"),
        ("zxdg_output_manager_v1", "xdg output"),
    ]
    .into_iter()
    .filter(|(name, _)| {
        !globals
            .contents()
            .with_list(|l| l.iter().any(|g| g.interface == *name))
    })
    .map(|(_, what)| what)
    .collect();
    log!(
        "wlroots desktop: input capture through layer-shell edges, a pointer lock and relative \
         motion{}",
        if optional.is_empty() {
            String::new()
        } else {
            format!(" (the compositor has no {})", optional.join(", "))
        }
    );
    drop((queue, globals, conn));
    let _running = Running::start();
    let Some((listener, udp)) = crate::held_ports(cfg.listen, &status)? else {
        return Ok(());
    };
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
    Ok(Box::new(clip::wlr::WlrClipboard::new()?))
}

/// Connects to the compositor and checks for the [`REQUIRED`] globals.
fn connect() -> Result<(Connection, GlobalList, EventQueue<State>), String> {
    let conn =
        Connection::connect_to_env().map_err(|e| format!("cannot reach the compositor: {e}"))?;
    let (globals, queue) =
        registry_queue_init::<State>(&conn).map_err(|e| format!("Wayland registry: {e}"))?;
    let missing: Vec<&str> = globals.contents().with_list(|list| {
        REQUIRED
            .into_iter()
            .filter(|name| !list.iter().any(|g| g.interface == *name))
            .collect()
    });
    if !missing.is_empty() {
        return Err(format!(
            "the compositor lacks {}, which the input capture needs",
            missing.join(", ")
        ));
    }
    Ok((conn, globals, queue))
}

/// evdev button code to the protocol's `BUTTON_*`.
fn proto_button(code: u32) -> Option<u8> {
    Some(match code {
        BTN_LEFT => BUTTON_LEFT,
        BTN_RIGHT => BUTTON_RIGHT,
        BTN_MIDDLE => BUTTON_MIDDLE,
        BTN_SIDE => BUTTON_BACK,
        BTN_EXTRA => BUTTON_FORWARD,
        _ => return None,
    })
}

/// Whether a move of (dx, dy) pushes out of the desktop through `side`.
fn outward(side: Side, dx: f64, dy: f64) -> bool {
    match side {
        Side::Left => dx < 0.0,
        Side::Right => dx > 0.0,
        Side::Top => dy < 0.0,
        Side::Bottom => dy > 0.0,
    }
}

/// The monitors (by index) and sides that get a strip: the `side` edge of
/// every monitor on that border of the desktop, and the side of the monitor
/// a client is attached to.
fn strip_plan(roots: &[Root], monitors: &[Rect]) -> Vec<(usize, Side)> {
    let Some(desk) = desktop(monitors) else {
        return Vec::new();
    };
    let mut out: Vec<(usize, Side)> = Vec::new();
    for root in roots {
        for (i, m) in monitors.iter().enumerate() {
            let on_border = match root.side {
                Side::Left => m.left == desk.left,
                Side::Right => m.right == desk.right,
                Side::Top => m.top == desk.top,
                Side::Bottom => m.bottom == desk.bottom,
            };
            let wanted = match root.server_monitor {
                Some(n) => n == i,
                None => on_border,
            };
            if wanted && !out.contains(&(i, root.side)) {
                out.push((i, root.side));
            }
        }
    }
    out
}

/// Where a strip of `size` on the `side` edge of `mon` starts, in desktop
/// coordinates.
fn strip_origin(side: Side, mon: Rect, size: (i32, i32)) -> (i32, i32) {
    match side {
        Side::Left | Side::Top => (mon.left, mon.top),
        Side::Right => (mon.right - size.0, mon.top),
        Side::Bottom => (mon.left, mon.bottom - size.1),
    }
}

/// The wheel of one `wl_pointer` frame.
#[derive(Debug, Default, Clone, Copy)]
struct Wheel {
    /// High resolution steps (`axis_value120`, seat version 8).
    v120: Option<(i32, i32)>,
    /// Notches (`axis_discrete`, seat versions 5 to 7).
    discrete: Option<(i32, i32)>,
    smooth: (f64, f64),
    /// Smooth scrolling not turned into wheel units yet, across frames.
    rest: (f64, f64),
}

impl Wheel {
    fn add(slot: &mut Option<(i32, i32)>, horizontal: bool, v: i32) {
        let s = slot.get_or_insert((0, 0));
        if horizontal {
            s.0 += v;
        } else {
            s.1 += v;
        }
    }

    /// Ends the frame: its wheel in the protocol's units (positive dy = up,
    /// positive dx = right; Wayland's positive vertical axis is down).
    fn frame(&mut self) -> (i32, i32) {
        let (dx, dy) = if let Some(v) = self.v120.take() {
            v
        } else if let Some((x, y)) = self.discrete.take() {
            (x.saturating_mul(NOTCH), y.saturating_mul(NOTCH))
        } else {
            let per = SMOOTH_PER_NOTCH / f64::from(NOTCH);
            self.rest.0 += self.smooth.0 / per;
            self.rest.1 += self.smooth.1 / per;
            let (x, y) = (self.rest.0.trunc(), self.rest.1.trunc());
            self.rest.0 -= x;
            self.rest.1 -= y;
            (x as i32, y as i32)
        };
        self.v120 = None;
        self.discrete = None;
        self.smooth = (0.0, 0.0);
        (dx, dy.saturating_neg())
    }
}

/// Turns fractional motion into 1/[`SUBPIXELS`] of a pixel, keeping the
/// remainder.
#[derive(Debug, Default, Clone, Copy)]
struct Accum {
    x: f64,
    y: f64,
}

impl Accum {
    fn take(&mut self, dx: f64, dy: f64) -> (i32, i32) {
        self.x += dx * f64::from(SUBPIXELS);
        self.y += dy * f64::from(SUBPIXELS);
        let (ix, iy) = (self.x.trunc(), self.y.trunc());
        self.x -= ix;
        self.y -= iy;
        (ix as i32, iy as i32)
    }
}

/// Ends the capture thread: the flag, and what wakes it to look at it.
struct Stop {
    flag: AtomicBool,
    wake: Wake,
}

struct WlrCapture {
    stop: Arc<Stop>,
    thread: JoinHandle<()>,
}

impl Capture for WlrCapture {
    fn stop(self: Box<Self>) {
        self.stop.flag.store(true, Ordering::Release);
        self.stop.wake.wake();
        let _ = self.thread.join();
    }
}

fn start_capture(p: CaptureParams) -> Result<Box<dyn Capture>, ServerError> {
    let stop = Arc::new(Stop {
        flag: AtomicBool::new(false),
        wake: Wake::new()?,
    });
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let thread = {
        let stop = stop.clone();
        thread::Builder::new()
            .name("capture".into())
            .spawn(move || capture_thread(p, stop, ready_tx))?
    };
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(Box::new(WlrCapture { stop, thread })),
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

/// A transparent shared memory buffer.
struct Buffer {
    buffer: wl_buffer::WlBuffer,
    pool: wl_shm_pool::WlShmPool,
    _file: File,
    size: (i32, i32),
}

impl Buffer {
    fn new(
        shm: &wl_shm::WlShm,
        size: (i32, i32),
        qh: &QueueHandle<State>,
    ) -> Result<Buffer, String> {
        let (w, h) = (size.0.max(1), size.1.max(1));
        let stride = w.checked_mul(4).ok_or("strip too wide")?;
        let len = stride.checked_mul(h).ok_or("strip too large")?;
        let file = shm_file(len as u64).map_err(|e| format!("strip buffer: {e}"))?;
        let pool = shm.create_pool(file.as_fd(), len, qh, ());
        // Zeros: ARGB fully transparent.
        let buffer = pool.create_buffer(0, w, h, stride, wl_shm::Format::Argb8888, qh, ());
        Ok(Buffer {
            buffer,
            pool,
            _file: file,
            size: (w, h),
        })
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

/// A zero-filled file of `len` bytes with no name left on disk.
fn shm_file(len: u64) -> std::io::Result<File> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let mut n = 0u32;
    loop {
        let nanos = start_time().elapsed().as_nanos();
        let path = dir.join(format!("floe-edge-{}-{nanos}-{n}", std::process::id()));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(f) => {
                let _ = std::fs::remove_file(&path);
                f.set_len(len)?;
                return Ok(f);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            Err(e) => return Err(e),
        }
    }
}

/// A 1 pixel layer-shell surface on one monitor edge.
struct Strip {
    id: u32,
    side: Side,
    mon: Rect,
    surface: wl_surface::WlSurface,
    layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    buffer: Option<Buffer>,
}

impl Strip {
    /// Where the strip's surface pixel (0, 0) is on the desktop.
    fn origin(&self) -> (i32, i32) {
        let size = self.buffer.as_ref().map_or((1, 1), |b| b.size);
        strip_origin(self.side, self.mon, size)
    }

    fn global(&self, (sx, sy): (f64, f64)) -> (i32, i32) {
        let o = self.origin();
        (o.0 + sx.floor() as i32, o.1 + sy.floor() as i32)
    }
}

impl Drop for Strip {
    fn drop(&mut self) {
        self.layer.destroy();
        self.buffer = None;
        self.surface.destroy();
    }
}

/// A `wl_output` and where it lies on the desktop.
#[derive(Default)]
struct Output {
    name: u32,
    wl: Option<wl_output::WlOutput>,
    xdg: Option<zxdg_output_v1::ZxdgOutputV1>,
    /// From `xdg_output`: logical position and size.
    logical_pos: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
    /// From `wl_output`: position, current mode and scale.
    pos: (i32, i32),
    mode: Option<(i32, i32)>,
    scale: i32,
}

impl Output {
    fn rect(&self) -> Option<Rect> {
        let (left, top) = self.logical_pos.unwrap_or(self.pos);
        let (w, h) = match self.logical_size {
            Some(s) => s,
            None => {
                let (w, h) = self.mode?;
                let s = self.scale.max(1);
                (w / s, h / s)
            }
        };
        (w > 0 && h > 0).then_some(Rect {
            left,
            top,
            right: left + w,
            bottom: top + h,
        })
    }
}

/// The capture while remote: the lock and what else was taken on entering.
struct Held {
    strip: u32,
    lock: Option<zwp_locked_pointer_v1::ZwpLockedPointerV1>,
    inhibitor: Option<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1>,
    /// The strip got the keyboard: a later leave is the compositor taking it
    /// back, not the leave of an earlier hold.
    keyboard: bool,
    /// When the keyboard left the strip, until it comes back.
    keyboard_away: Option<Instant>,
    /// When the strip asked for the keyboard.
    since: Instant,
}

impl Held {
    /// When the keyboard being away, or never having come, ends the hold.
    fn keyboard_due(&self) -> Option<Instant> {
        keyboard_due(self.keyboard, self.keyboard_away, self.since)
    }
}

/// See [`Held::keyboard_due`] and the fields of [`Held`].
fn keyboard_due(keyboard: bool, away: Option<Instant>, since: Instant) -> Option<Instant> {
    let back = away.map(|t| t + KEYBOARD_GRACE);
    let come = (!keyboard).then(|| since + KEYBOARD_WAIT);
    [back, come].into_iter().flatten().min()
}

/// A strip asking for the keyboard to see which keys are down, before the
/// cursor may go over (`proto::Cross::Held`).
#[derive(Default)]
struct Look {
    /// The strip that asks, or has the keyboard for it.
    strip: Option<u32>,
    /// When it asked last.
    asked: Option<Instant>,
}

impl Look {
    /// Whether a strip may ask at `now`: each time takes the keyboard from
    /// the window in front for a moment.
    fn may_ask(&self, now: Instant) -> bool {
        self.strip.is_none() && self.asked.is_none_or(|t| now >= t + LOOK_EVERY)
    }

    /// When the keyboard counts as not given.
    fn due(&self) -> Option<Instant> {
        self.strip.and(self.asked).map(|t| t + KEYBOARD_WAIT)
    }
}

/// The keys of `wl_keyboard.enter`, an array of evdev codes, one bit for each
/// (`engine::key_bit`).
fn keys_of(array: &[u8]) -> u128 {
    let (codes, _) = array.as_chunks::<4>();
    codes
        .iter()
        .fold(0, |keys, c| keys | key_bit(u32::from_ne_bytes(*c)))
}

/// When the strips are placed again after a change at `changed`, last placed
/// at `placed`.
fn place_at(changed: Instant, placed: Option<Instant>) -> Instant {
    let settled = changed + SETTLE;
    placed.map_or(settled, |t| settled.max(t + PLACE_EVERY))
}

#[derive(Default)]
struct Stats {
    moves: u64,
    keys: u64,
    buttons: u64,
    motions_logged: u64,
    errors_logged: u64,
}

/// Everything the Wayland event handlers work on.
struct State {
    qh: QueueHandle<State>,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1,
    constraints: zwp_pointer_constraints_v1::ZwpPointerConstraintsV1,
    relative_mgr: zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
    inhibit_mgr:
        Option<zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1>,
    shape_mgr: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    xdg_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    vptr: Option<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    relative: Option<zwp_relative_pointer_v1::ZwpRelativePointerV1>,
    shape: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    outputs: Vec<Output>,
    /// The monitors the strips were placed for.
    monitors: Vec<Rect>,
    strips: Vec<Strip>,
    next_strip: u32,
    /// A strip closed by the compositor: place them again.
    replace: bool,
    /// When an output or a strip changed since the strips were placed.
    changed: Option<Instant>,
    /// When the strips were placed.
    placed: Option<Instant>,
    /// The strip under the pointer, where on it, and the serial of entering it.
    focus: Option<u32>,
    at: (f64, f64),
    serial: u32,
    held: Option<Held>,
    /// The keyboard was asked for to see which keys are down.
    look: Look,
    roots: Vec<Root>,
    engine: Engine,
    motion: MotionOut,
    events: mpsc::Sender<Event>,
    out: Vec<Out>,
    moves: Accum,
    wheel: Wheel,
    stats: Stats,
    failed: Option<String>,
    /// Tells the hub that the capture is over, unless the hub stopped it.
    end: CaptureEnd,
}

impl State {
    fn strip(&self, id: u32) -> Option<&Strip> {
        self.strips.iter().find(|s| s.id == id)
    }

    fn current_monitors(&self) -> Vec<Rect> {
        self.outputs.iter().filter_map(Output::rect).collect()
    }

    /// Puts strips on the edges with a client next to them.
    fn place_strips(&mut self) {
        self.strips.clear();
        self.focus = None;
        self.replace = false;
        self.changed = None;
        self.placed = Some(Instant::now());
        self.monitors = self.current_monitors();
        self.engine.set_monitors(&self.monitors);
        self.look.strip = None;
        let rects: Vec<(Rect, wl_output::WlOutput)> = self
            .outputs
            .iter()
            .filter_map(|o| Some((o.rect()?, o.wl.clone()?)))
            .collect();
        for (i, side) in strip_plan(&self.roots, &self.monitors) {
            let Some((mon, output)) = rects.get(i).cloned() else {
                continue;
            };
            let id = self.next_strip;
            self.next_strip += 1;
            let surface = self.compositor.create_surface(&self.qh, ());
            let layer = self.layer_shell.get_layer_surface(
                &surface,
                Some(&output),
                zwlr_layer_shell_v1::Layer::Overlay,
                NAMESPACE.into(),
                &self.qh,
                id,
            );
            use zwlr_layer_surface_v1::Anchor;
            let (anchor, w, h) = match side {
                Side::Left => (Anchor::Left | Anchor::Top | Anchor::Bottom, 1, 0),
                Side::Right => (Anchor::Right | Anchor::Top | Anchor::Bottom, 1, 0),
                Side::Top => (Anchor::Top | Anchor::Left | Anchor::Right, 0, 1),
                Side::Bottom => (Anchor::Bottom | Anchor::Left | Anchor::Right, 0, 1),
            };
            layer.set_anchor(anchor);
            layer.set_size(w, h);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            // The first commit, without a buffer, asks for a configure.
            surface.commit();
            log!(
                "edge strip {id} on the {side} of monitor ({}, {}) {}x{}",
                mon.left,
                mon.top,
                mon.width(),
                mon.height()
            );
            self.strips.push(Strip {
                id,
                side,
                mon,
                surface,
                layer,
                buffer: None,
            });
        }
        if self.strips.is_empty() {
            log!(
                "no monitor edge next to a client ({:?}), nothing to capture at",
                self.monitors
            );
        }
    }

    /// The pointer is on strip `id` at `at` while local: enters the client
    /// there, if there is one. Where that takes keys held, the strip asks for
    /// the keyboard first.
    fn try_enter(&mut self) {
        if !matches!(self.engine.crossing().cross, Cross::Held(_)) {
            self.enter();
            return;
        }
        let now = Instant::now();
        if !self.look.may_ask(now) {
            return;
        }
        let Some(s) = self.focus.and_then(|id| self.strip(id)) else {
            return;
        };
        s.layer
            .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
        s.surface.commit();
        self.look = Look {
            strip: Some(s.id),
            asked: Some(now),
        };
    }

    /// The strip that looks has the keyboard, with `keys` down: the cursor
    /// goes over, or the keyboard back.
    fn looked(&mut self, keys: u128) {
        self.engine.sync_keys(u128::MAX, keys);
        self.enter();
        self.flush();
        if let Some(h) = &mut self.held {
            self.look.strip = None;
            h.keyboard = true;
            self.lock();
        } else {
            self.stop_looking();
        }
    }

    /// Gives the keyboard back that was asked for to look.
    fn stop_looking(&mut self) {
        if let Some(s) = self.look.strip.take().and_then(|id| self.strip(id)) {
            s.layer
                .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            s.surface.commit();
        }
    }

    /// See [`State::try_enter`].
    fn enter(&mut self) {
        let Some(s) = self.focus.and_then(|id| self.strip(id)) else {
            return;
        };
        let pt = s.global(self.at);
        let Some(desk) = desktop(&self.monitors) else {
            return;
        };
        let monitors = &self.monitors;
        let hits = layout::probe(&self.roots, pt, desk, monitors, || monitor_at(monitors, pt));
        self.engine.on_local_move(&hits, &mut self.out);
    }

    /// Locks the pointer on the strip under it, takes the keyboard and hides
    /// the cursor.
    fn hold(&mut self) -> Result<(), String> {
        let id = self.focus.ok_or("the pointer is on no edge strip")?;
        let pointer = self.pointer.clone().ok_or("no pointer")?;
        let s = self.strip(id).ok_or("the edge strip is gone")?;
        let inhibitor = match (&self.inhibit_mgr, &self.seat) {
            (Some(m), Some(seat)) => Some(m.inhibit_shortcuts(&s.surface, seat, &self.qh, ())),
            _ => None,
        };
        // The pointer is locked once the strip has the keyboard (see
        // `lock`).
        s.layer
            .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
        s.surface.commit();
        pointer.set_cursor(self.serial, None, 0, 0);
        self.held = Some(Held {
            strip: id,
            lock: None,
            inhibitor,
            keyboard: false,
            keyboard_away: None,
            since: Instant::now(),
        });
        self.moves = Accum::default();
        self.wheel = Wheel::default();
        Ok(())
    }

    /// Locks the pointer where it is on the held strip, once the strip has
    /// the keyboard: Sway turns on a lock of a layer surface only when it is
    /// made while that surface has the keyboard focus.
    fn lock(&mut self) {
        let (Some(h), Some(pointer)) = (&self.held, &self.pointer) else {
            return;
        };
        if h.lock.is_some() {
            return;
        }
        let Some(s) = self.strip(h.strip) else {
            return;
        };
        let lock = self.constraints.lock_pointer(
            &s.surface,
            pointer,
            None,
            zwp_pointer_constraints_v1::Lifetime::Oneshot,
            &self.qh,
            (),
        );
        if let Some(h) = &mut self.held {
            h.lock = Some(lock);
        }
    }

    /// Unlocks the pointer, gives the keyboard and the shortcuts back, shows
    /// the cursor and puts it at `to`.
    fn let_go(&mut self, to: (i32, i32)) {
        if let Some(h) = self.held.take() {
            if let Some(s) = self.strip(h.strip) {
                let o = s.origin();
                if let Some(lock) = &h.lock {
                    lock.set_cursor_position_hint(f64::from(to.0 - o.0), f64::from(to.1 - o.1));
                }
                s.layer
                    .set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
                s.surface.commit();
            }
            if let Some(lock) = h.lock {
                lock.destroy();
            }
            if let Some(i) = h.inhibitor {
                i.destroy();
            }
        }
        if let Some(shape) = &self.shape {
            shape.set_shape(self.serial, wp_cursor_shape_device_v1::Shape::Default);
        }
        if let (Some(vptr), Some(desk)) = (&self.vptr, desktop(&self.monitors)) {
            let (x, y) = desk.clamp(to.0, to.1);
            vptr.motion_absolute(
                start_time().elapsed().as_millis() as u32,
                (x - desk.left) as u32,
                (y - desk.top) as u32,
                desk.width() as u32,
                desk.height() as u32,
            );
            vptr.frame();
        }
    }

    /// Carries out queued outputs.
    fn flush(&mut self) {
        let mut i = 0;
        while i < self.out.len() {
            let out = self.out[i].clone();
            i += 1;
            if !matches!(out, Out::Motion(..)) {
                // Motion so far goes out before what follows it.
                self.motion.flush();
            }
            match out {
                Out::Send(msg) => {
                    let _ = self.events.send(Event::Send(self.motion.place(msg)));
                }
                Out::Motion(x, y, frac) => self.motion.send(x, y, frac),
                Out::Target(id) => {
                    let _ = self.events.send(Event::Target(id));
                    self.motion.select(id);
                }
                Out::Entered { client, server } => {
                    let _ = self.events.send(Event::Send(self.motion.place(Msg::Enter {
                        x: client.0,
                        y: client.1,
                    })));
                    log!(
                        "enter: server ({}, {}) -> client ({}, {})",
                        server.0,
                        server.1,
                        client.0,
                        client.1
                    );
                    if let Some((w, h)) = source_size(&self.monitors, server) {
                        self.engine.set_source_size(w, h);
                    }
                    if let Err(e) = self.hold() {
                        log!("cannot hold the pointer: {e}, staying here");
                        self.engine.release(&mut self.out);
                    }
                }
                Out::Left { reason, warp } => {
                    let _ = self.events.send(Event::Send(Msg::Leave));
                    log!(
                        "leave ({reason:?}): server cursor at ({}, {})",
                        warp.0,
                        warp.1
                    );
                    self.let_go(warp);
                }
                Out::SinkStart { .. } | Out::SinkUp(_) => {}
            }
        }
        self.out.clear();
    }

    /// The compositor took back what entering took: back to local.
    fn lost(&mut self, what: &str) {
        if self.engine.is_remote() {
            log!("{what}: input released");
            self.engine.release(&mut self.out);
            self.flush();
        }
    }

    /// Places the strips again if the monitors changed or a strip closed, once
    /// that settled ([`place_at`]) and while local.
    fn replace_strips(&mut self) {
        let Some(changed) = self.changed else {
            return;
        };
        if self.engine.is_remote() || Instant::now() < place_at(changed, self.placed) {
            return;
        }
        if self.replace || self.current_monitors() != self.monitors {
            log!("the monitors changed: placing the edge strips again");
            self.place_strips();
        } else {
            self.changed = None;
        }
    }

    /// How long until something is to be done without an event: the strips
    /// placed again, the keyboard given up on, or the statistics logged.
    /// `None` while there is nothing, as when idle.
    fn due_in(&self, stats: Instant) -> Option<Duration> {
        let place = self
            .changed
            .filter(|_| !self.engine.is_remote())
            .map(|t| place_at(t, self.placed));
        let keyboard = (self.held.as_ref())
            .and_then(Held::keyboard_due)
            .or(self.look.due());
        let stats = (proto::status::verbose() && self.stats_pending()).then_some(stats);
        let due = [place, keyboard, stats].into_iter().flatten().min()?;
        Some(due.saturating_duration_since(Instant::now()))
    }

    fn stats_pending(&self) -> bool {
        let s = &self.stats;
        (s.moves | s.keys | s.buttons) != 0
            || self.motion.sent() != s.motions_logged
            || self.motion.send_errors() != s.errors_logged
    }

    /// At most one line per second, only while something happens and only
    /// when verbose logging is on.
    fn log_stats(&mut self) {
        let motions = self.motion.sent() - self.stats.motions_logged;
        let errors = self.motion.send_errors() - self.stats.errors_logged;
        let s = std::mem::replace(
            &mut self.stats,
            Stats {
                motions_logged: self.motion.sent(),
                errors_logged: self.motion.send_errors(),
                ..Stats::default()
            },
        );
        if (motions | s.moves | s.keys | s.buttons | errors) == 0 || !proto::status::verbose() {
            return;
        }
        log!(
            "current rate {motions} Hz (relative motion events {}/s, {} keys, {} buttons, send \
             errors {errors})",
            s.moves,
            s.keys,
            s.buttons
        );
    }
}

fn capture_thread(p: CaptureParams, stop: Arc<Stop>, ready: mpsc::SyncSender<Result<(), String>>) {
    proto::prio::raise_current_thread("capture");
    let (conn, globals, mut queue) = match connect() {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let qh = queue.handle();
    let mut state = match new_state(&globals, &qh, p) {
        Ok(s) => s,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    // This loop reads the input itself: positions go out from here.
    state.motion.set_direct();
    // Seat capabilities and output geometry, then the configures of the strips.
    for _ in 0..2 {
        if let Err(e) = queue.roundtrip(&mut state) {
            let _ = ready.send(Err(format!("Wayland: {e}")));
            return;
        }
    }
    if state.pointer.is_none() {
        let _ = ready.send(Err("the seat has no pointer".into()));
        return;
    }
    state.place_strips();
    if state.engine.crossing().next_screen.is_some() {
        log!("this desktop tells no hotkey: it works while the cursor is on a client only");
    }
    if let Err(e) = queue.roundtrip(&mut state) {
        let _ = ready.send(Err(format!("Wayland: {e}")));
        return;
    }
    let _ = ready.send(Ok(()));
    log!("input capture started");

    let mut next = Instant::now() + STATS_EVERY;
    let mut broken = None;
    while !stop.flag.load(Ordering::Acquire) {
        // Before the wait: it may have failed while the strips were first
        // placed, and no event may follow.
        if let Some(e) = state.failed.take() {
            broken = Some(e);
            break;
        }
        if Instant::now() >= next {
            next = Instant::now() + STATS_EVERY;
            state.log_stats();
        }
        state.replace_strips();
        if let Err(e) = wait(&conn, &mut queue, &mut state, &stop.wake, next) {
            broken = Some(e);
            break;
        }
        if state
            .held
            .as_ref()
            .and_then(|h| h.keyboard_away)
            .is_some_and(|t| t.elapsed() >= KEYBOARD_GRACE)
        {
            state.lost("the compositor took the keyboard");
        }
        if state
            .held
            .as_ref()
            .is_some_and(|h| !h.keyboard && h.since.elapsed() >= KEYBOARD_WAIT)
        {
            state.lost("the compositor did not give the edge the keyboard");
        }
        if state.look.due().is_some_and(|t| Instant::now() >= t) {
            log!("the compositor did not give the edge the keyboard to see the keys held");
            state.stop_looking();
        }
    }

    let was_remote = state.engine.is_remote();
    state.engine.release(&mut state.out);
    state.flush();
    state.strips.clear();
    // The compositor has the unlock and the warp before the connection closes.
    let _ = queue.roundtrip(&mut state);
    match broken {
        Some(e) => {
            log!("input capture ended, Wayland: {e}");
            state
                .end
                .because(ServerError::Capture(format!("Wayland: {e}")));
        }
        None if was_remote => log!("input capture stopped while remote, local input released"),
        None => log!("input capture stopped"),
    }
}

/// How often [`send_all`] may find room on a socket without getting all sent
/// before the connection counts as stuck. Far more than a capture queues has
/// gone by then.
const STUCK: u32 = 10;

/// Sends all that is queued. On a full socket it waits for room, or until
/// `wake` was woken, and returns `true`: events that came meanwhile were
/// read, but not handled, as that would queue more. libwayland before 1.23
/// never sends again once its 4 KiB of requests ran over on a full socket,
/// and only says that the socket is full: that is an error.
fn send_all(conn: &Connection, wake: &Wake) -> Result<bool, String> {
    let (mut waited, mut stuck) = (false, 0);
    loop {
        match conn.flush() {
            Ok(()) => return Ok(waited),
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.to_string()),
        }
        if stuck >= STUCK {
            return Err("the connection sends nothing more".into());
        }
        waited = true;
        // None while events that were read wait for their turn.
        let guard = conn.prepare_read();
        let backend = conn.backend();
        let fd = backend.poll_fd();
        let wanted = match guard {
            Some(_) => PollFlags::IN | PollFlags::OUT,
            None => PollFlags::OUT,
        };
        let mut fds = [PollFd::new(&fd, wanted), PollFd::new(wake, PollFlags::IN)];
        match poll(&mut fds, None) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(format!("poll: {e}")),
        }
        let ready = fds[0].revents();
        // Not used up: the next wait sees it too.
        if !fds[1].revents().is_empty() {
            return Ok(true);
        }
        if ready.contains(PollFlags::OUT) {
            stuck += 1;
        }
        if let Some(guard) = guard
            && !(ready - PollFlags::OUT).is_empty()
        {
            read(guard)?;
        }
    }
}

fn read(guard: ReadEventsGuard) -> Result<(), String> {
    match guard.read() {
        Ok(_) => Ok(()),
        Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Sends what is queued, waits until the socket is readable, `wake` was woken
/// or something is due ([`State::due_in`]), and handles what arrived. The
/// newest position goes out each time the events read so far are handled.
fn wait(
    conn: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    wake: &Wake,
    stats: Instant,
) -> Result<(), String> {
    queue.dispatch_pending(state).map_err(|e| e.to_string())?;
    if state.failed.is_some() {
        return Ok(());
    }
    state.motion.flush();
    if send_all(conn, wake)? {
        // What it read is to be handled before another wait.
        return Ok(());
    }
    if let Some(guard) = queue.prepare_read() {
        let readable = wake
            .wait(guard.connection_fd(), state.due_in(stats))
            .map_err(|e| format!("poll: {e}"))?;
        if readable {
            read(guard)?;
        }
    }
    queue.dispatch_pending(state).map_err(|e| e.to_string())?;
    state.motion.flush();
    send_all(conn, wake).map(|_| ())
}

fn new_state(
    globals: &GlobalList,
    qh: &QueueHandle<State>,
    p: CaptureParams,
) -> Result<State, String> {
    let bind_err = |what: &str| {
        let what = what.to_string();
        move |e| format!("{what}: {e}")
    };
    let compositor = globals
        .bind::<wl_compositor::WlCompositor, _, _>(qh, 4..=6, ())
        .map_err(bind_err("wl_compositor"))?;
    let shm = globals
        .bind::<wl_shm::WlShm, _, _>(qh, 1..=1, ())
        .map_err(bind_err("wl_shm"))?;
    let layer_shell = globals
        .bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(qh, 1..=4, ())
        .map_err(bind_err("zwlr_layer_shell_v1"))?;
    let constraints = globals
        .bind::<zwp_pointer_constraints_v1::ZwpPointerConstraintsV1, _, _>(qh, 1..=1, ())
        .map_err(bind_err("zwp_pointer_constraints_v1"))?;
    let relative_mgr = globals
        .bind::<zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1, _, _>(qh, 1..=1, ())
        .map_err(bind_err("zwp_relative_pointer_manager_v1"))?;
    let inhibit_mgr = globals.bind(qh, 1..=1, ()).ok();
    let shape_mgr = globals.bind(qh, 1..=1, ()).ok();
    let xdg_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1> =
        globals.bind(qh, 1..=3, ()).ok();
    let seat: Option<wl_seat::WlSeat> = globals.bind(qh, 5..=8, ()).ok();
    let vptr = globals
        .bind::<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, _, _>(qh, 1..=2, ())
        .ok()
        .map(|m| m.create_virtual_pointer(seat.as_ref(), qh, ()));
    let mut outputs = Vec::new();
    globals.contents().with_list(|list| {
        for g in list
            .iter()
            .filter(|g| g.interface == wl_output::WlOutput::interface().name)
        {
            outputs.push(new_output(
                globals.registry(),
                g.name,
                g.version,
                xdg_mgr.as_ref(),
                qh,
            ));
        }
    });
    let roots = p.engine.roots();
    Ok(State {
        qh: qh.clone(),
        compositor,
        shm,
        layer_shell,
        constraints,
        relative_mgr,
        inhibit_mgr,
        shape_mgr,
        xdg_mgr,
        vptr,
        seat,
        pointer: None,
        keyboard: None,
        relative: None,
        shape: None,
        outputs,
        monitors: Vec::new(),
        strips: Vec::new(),
        next_strip: 1,
        replace: false,
        changed: None,
        placed: None,
        focus: None,
        at: (0.0, 0.0),
        serial: 0,
        held: None,
        look: Look::default(),
        roots,
        engine: p.engine,
        motion: p.motion,
        events: p.events,
        out: Vec::new(),
        moves: Accum::default(),
        wheel: Wheel::default(),
        stats: Stats::default(),
        failed: None,
        end: p.end,
    })
}

fn new_output(
    registry: &wl_registry::WlRegistry,
    name: u32,
    version: u32,
    xdg_mgr: Option<&zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    qh: &QueueHandle<State>,
) -> Output {
    let wl: wl_output::WlOutput = registry.bind(name, version.min(4), qh, name);
    let xdg = xdg_mgr.map(|m| m.get_xdg_output(&wl, qh, name));
    Output {
        name,
        wl: Some(wl),
        xdg,
        scale: 1,
        ..Output::default()
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Some(x) = self.xdg.take() {
            x.destroy();
        }
        if let Some(o) = self.wl.take()
            && o.version() >= 3
        {
            o.release();
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == wl_output::WlOutput::interface().name => {
                let o = new_output(registry, name, version, state.xdg_mgr.as_ref(), qh);
                state.outputs.push(o);
                state.changed = Some(Instant::now());
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.outputs.retain(|o| o.name != name);
                state.changed = Some(Instant::now());
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.outputs.iter_mut().find(|o| o.name == *name) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } => o.pos = (x, y),
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => o.mode = Some((width, height)),
            wl_output::Event::Scale { factor } => o.scale = factor,
            _ => return,
        }
        state.changed = Some(Instant::now());
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.outputs.iter_mut().find(|o| o.name == *name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => o.logical_pos = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                o.logical_size = Some((width, height));
            }
            _ => return,
        }
        state.changed = Some(Instant::now());
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        else {
            return;
        };
        if caps.contains(wl_seat::Capability::Pointer) {
            if state.pointer.is_none() {
                let pointer = seat.get_pointer(qh, ());
                state.relative = Some(state.relative_mgr.get_relative_pointer(&pointer, qh, ()));
                state.shape = state
                    .shape_mgr
                    .as_ref()
                    .map(|m| m.get_pointer(&pointer, qh, ()));
                state.pointer = Some(pointer);
            }
        } else if let Some(p) = state.pointer.take() {
            state.lost("the seat lost its pointer");
            if let Some(r) = state.relative.take() {
                r.destroy();
            }
            if let Some(s) = state.shape.take() {
                s.destroy();
            }
            p.release();
        }
        if caps.contains(wl_seat::Capability::Keyboard) {
            if state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        } else if let Some(k) = state.keyboard.take() {
            k.release();
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_pointer::{Axis, Event as E};
        match event {
            E::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                state.serial = serial;
                state.focus = state
                    .strips
                    .iter()
                    .find(|s| s.surface == surface)
                    .map(|s| s.id);
                state.at = (surface_x, surface_y);
                if !state.engine.is_remote() {
                    state.try_enter();
                }
            }
            E::Leave { .. } => {
                state.focus = None;
                state.stop_looking();
                state.lost("the pointer left the edge");
            }
            E::Motion {
                surface_x,
                surface_y,
                ..
            } => state.at = (surface_x, surface_y),
            E::Button {
                button,
                state: WEnum::Value(s),
                ..
            } => {
                if let Some(b) = proto_button(button) {
                    state.stats.buttons += 1;
                    let down = s == wl_pointer::ButtonState::Pressed;
                    state.engine.on_button(b, down, &mut state.out);
                }
            }
            E::Axis {
                axis: WEnum::Value(axis),
                value,
                ..
            } => {
                let w = &mut state.wheel;
                match axis {
                    Axis::HorizontalScroll => w.smooth.0 += value,
                    _ => w.smooth.1 += value,
                }
            }
            E::AxisDiscrete {
                axis: WEnum::Value(axis),
                discrete,
            } => Wheel::add(
                &mut state.wheel.discrete,
                axis == Axis::HorizontalScroll,
                discrete,
            ),
            E::AxisValue120 {
                axis: WEnum::Value(axis),
                value120,
            } => Wheel::add(
                &mut state.wheel.v120,
                axis == Axis::HorizontalScroll,
                value120,
            ),
            E::Frame => {
                let (dx, dy) = state.wheel.frame();
                if (dx != 0 || dy != 0) && state.engine.is_remote() {
                    state.engine.on_wheel(dx, dy, &mut state.out);
                }
            }
            _ => {}
        }
        state.flush();
    }
}

impl Dispatch<zwp_relative_pointer_v1::ZwpRelativePointerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_relative_pointer_v1::ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let zwp_relative_pointer_v1::Event::RelativeMotion {
            dx_unaccel,
            dy_unaccel,
            ..
        } = event
        else {
            return;
        };
        if state.engine.is_remote() {
            state.stats.moves += 1;
            let (dx, dy) = state.moves.take(dx_unaccel, dy_unaccel);
            if dx != 0 || dy != 0 {
                state.engine.on_fine_motion(dx, dy, &mut state.out);
            }
        } else if let Some(s) = state.focus.and_then(|id| state.strip(id))
            && outward(s.side, dx_unaccel, dy_unaccel)
        {
            // Pushing against the edge while on it.
            state.try_enter();
        }
        state.flush();
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(s),
                ..
            } => {
                if state.held.is_some() {
                    state.stats.keys += 1;
                    let down = s != wl_keyboard::KeyState::Released;
                    // Wayland keys are evdev codes, which `Msg::Key` carries as is.
                    state.engine.on_evdev_key(key, down, &mut state.out);
                }
            }
            wl_keyboard::Event::Enter { surface, keys, .. } => {
                let id = state
                    .strips
                    .iter()
                    .find(|s| s.surface == surface)
                    .map(|s| s.id);
                if let Some(h) = &mut state.held
                    && Some(h.strip) == id
                {
                    if !h.keyboard {
                        state.engine.sync_keys(u128::MAX, keys_of(&keys));
                    }
                    h.keyboard = true;
                    h.keyboard_away = None;
                    state.lock();
                } else if id.is_some() && state.look.strip == id {
                    state.looked(keys_of(&keys));
                }
            }
            wl_keyboard::Event::Leave { .. } => {
                if let Some(h) = &mut state.held
                    && h.keyboard
                {
                    h.keyboard_away.get_or_insert_with(Instant::now);
                }
            }
            _ => {}
        }
        state.flush();
    }
}

impl Dispatch<zwp_locked_pointer_v1::ZwpLockedPointerV1, ()> for State {
    fn event(
        state: &mut Self,
        lock: &zwp_locked_pointer_v1::ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let current = state
            .held
            .as_ref()
            .is_some_and(|h| h.lock.as_ref() == Some(lock));
        match event {
            zwp_locked_pointer_v1::Event::Locked => {
                if current && proto::status::verbose() {
                    log!("pointer locked");
                }
            }
            zwp_locked_pointer_v1::Event::Unlocked if current => {
                state.lost("the compositor unlocked the pointer");
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1, ()> for State {
    fn event(
        state: &mut Self,
        inhibitor: &zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
        event: zwp_keyboard_shortcuts_inhibitor_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let current = state
            .held
            .as_ref()
            .is_some_and(|h| h.inhibitor.as_ref() == Some(inhibitor));
        if !current {
            return;
        }
        match event {
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Active => {
                if proto::status::verbose() {
                    log!("compositor shortcuts inhibited");
                }
            }
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Inactive => {
                log!("the compositor does not inhibit its shortcuts: they act here");
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, u32> for State {
    fn event(
        state: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        id: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                let shm = state.shm.clone();
                let Some(s) = state.strips.iter_mut().find(|s| s.id == *id) else {
                    return;
                };
                let size = (
                    i32::try_from(width).unwrap_or(1).max(1),
                    i32::try_from(height).unwrap_or(1).max(1),
                );
                if s.buffer.as_ref().is_none_or(|b| b.size != size) {
                    match Buffer::new(&shm, size, qh) {
                        Ok(b) => {
                            s.surface.attach(Some(&b.buffer), 0, 0);
                            s.surface.damage_buffer(0, 0, b.size.0, b.size.1);
                            s.buffer = Some(b);
                        }
                        Err(e) => {
                            state.failed = Some(e);
                            return;
                        }
                    }
                }
                s.surface.commit();
            }
            zwlr_layer_surface_v1::Event::Closed => {
                log!("the compositor closed edge strip {id}");
                if state.held.as_ref().is_some_and(|h| h.strip == *id) {
                    state.lost("the edge strip closed");
                }
                state.replace = true;
                state.changed = Some(Instant::now());
            }
            _ => {}
        }
    }
}

delegate_noop!(State: wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(State: zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(State: zwp_pointer_constraints_v1::ZwpPointerConstraintsV1);
delegate_noop!(State: zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1);
delegate_noop!(State: zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(State: wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(State: wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
delegate_noop!(State: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(State: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    fn rect(left: i32, top: i32, w: i32, h: i32) -> Rect {
        Rect {
            left,
            top,
            right: left + w,
            bottom: top + h,
        }
    }

    fn root(side: Side, server_monitor: Option<usize>) -> Root {
        Root {
            slot: 0,
            side,
            server_monitor,
        }
    }

    struct Nothing;
    delegate_noop!(Nothing: ignore wayland_client::protocol::wl_callback::WlCallback);

    /// A connection whose socket is full, the other end of that, and how much
    /// is in it. `None` without libwayland, where the client uses that.
    fn full_connection() -> Option<(Connection, UnixStream, usize)> {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let mut filler = ours.try_clone().unwrap();
        let conn = Connection::from_socket(ours).ok()?;
        let mut sent = 0;
        for chunk in [4096, 1] {
            while let Ok(n) = filler.write(&vec![0; chunk]) {
                sent += n;
            }
        }
        Some((conn, theirs, sent))
    }

    /// Queues `n` requests of [`SYNC`] bytes.
    fn sync(conn: &Connection, n: usize) {
        let queue = conn.new_event_queue::<Nothing>();
        for _ in 0..n {
            conn.display().sync(&queue.handle(), ());
        }
    }
    const SYNC: usize = 12;

    #[test]
    fn a_strip_looks_at_the_keys_now_and_then() {
        let now = Instant::now();
        let mut look = Look::default();
        assert!(look.may_ask(now) && look.due().is_none());
        look = Look {
            strip: Some(1),
            asked: Some(now),
        };
        assert!(!look.may_ask(now + LOOK_EVERY));
        assert_eq!(look.due(), Some(now + KEYBOARD_WAIT));
        look.strip = None;
        assert!(!look.may_ask(now));
        assert!(look.may_ask(now + LOOK_EVERY) && look.due().is_none());
    }

    #[test]
    fn the_keys_down_are_read_from_the_array() {
        let array: Vec<u8> = [29u32, 106].iter().flat_map(|k| k.to_ne_bytes()).collect();
        assert_eq!(keys_of(&array), 1 << 29 | 1 << 106);
        assert_eq!(keys_of(&[]), 0);
    }

    #[test]
    fn what_a_full_socket_did_not_take_goes_out_once_it_has_room() {
        let Some((conn, mut theirs, sent)) = full_connection() else {
            return;
        };
        let wake = Wake::new().unwrap();
        sync(&conn, 3);
        // A stop does not wait for room, and is there for the next wait too.
        wake.wake();
        assert_eq!(send_all(&conn, &wake), Ok(true));
        assert_eq!(send_all(&conn, &wake), Ok(true));
        let (idle, _other) = UnixStream::pair().unwrap();
        assert!(!wake.wait(idle.as_fd(), None).unwrap());

        let (told, done) = mpsc::channel();
        let sender = thread::spawn(move || {
            told.send(send_all(&conn, &wake)).unwrap();
            conn
        });
        assert!(
            done.recv_timeout(Duration::from_millis(100)).is_err(),
            "it is full"
        );
        let mut got = vec![0; sent + 3 * SYNC];
        theirs.read_exact(&mut got).unwrap();
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(Ok(true)));
        // wl_display (1), sync (0) and its length.
        let head = [1u32.to_ne_bytes(), ((SYNC as u32) << 16).to_ne_bytes()].concat();
        for sync in got[sent..].chunks(SYNC) {
            assert_eq!(sync[..8], head);
        }
        let conn = sender.join().unwrap();
        assert_eq!(send_all(&conn, &Wake::new().unwrap()), Ok(false));
    }

    #[test]
    fn a_connection_that_ran_over_on_a_full_socket_sends_all_or_fails() {
        let Some((conn, mut theirs, sent)) = full_connection() else {
            return;
        };
        // More than the 4 KiB some clients hold.
        let n = 1000;
        sync(&conn, n);
        let (told, done) = mpsc::channel();
        thread::spawn(move || {
            let r = send_all(&conn, &Wake::new().unwrap());
            // Hangs up after this.
            drop(conn);
            told.send(r).unwrap();
        });
        // It finds the socket full first.
        thread::sleep(Duration::from_millis(100));
        let mut got = Vec::new();
        theirs
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        theirs.read_to_end(&mut got).unwrap();
        match done.recv_timeout(Duration::from_secs(5)).unwrap() {
            Ok(waited) => {
                assert!(waited);
                assert_eq!(got.len(), sent + n * SYNC);
            }
            Err(e) => {
                println!("{e}");
                assert!(got.len() < sent + n * SYNC);
            }
        }
    }

    #[test]
    fn the_portal_goes_first_with_the_wlroots_protocols_behind_it() {
        let all: Result<Vec<&str>, String> = Ok(Vec::new());
        let lacking = Ok(vec!["zwlr_layer_shell_v1"]);
        let no_wayland = Err("no WAYLAND_DISPLAY".to_string());
        assert_eq!(choose(false, &all), Backend::Wlr);
        assert_eq!(choose(true, &all), Backend::Portal { fallback: true });
        // GNOME: the portal alone.
        assert_eq!(choose(true, &lacking), Backend::Portal { fallback: false });
        assert_eq!(
            choose(true, &no_wayland),
            Backend::Portal { fallback: false }
        );
        // Neither: the portal backend says what is missing.
        assert_eq!(choose(false, &lacking), Backend::Portal { fallback: false });
        assert_eq!(
            choose(false, &no_wayland),
            Backend::Portal { fallback: false }
        );
    }

    #[test]
    fn a_portal_that_fails_to_start_falls_back_unless_the_user_refused() {
        let behind = Backend::Portal { fallback: true };
        let alone = Backend::Portal { fallback: false };
        let capture = |m: &str| ServerError::Capture(m.into());
        // Sway with xdg-desktop-portal-hyprland: the request ends with 2.
        let broke = capture("CreateSession: the portal ended the request (2)");
        assert!(fall_back(behind, &broke));
        assert!(fall_back(
            behind,
            &capture("CreateSession2: org.freedesktop.DBus.Error.UnknownMethod: no such method")
        ));
        assert!(fall_back(behind, &capture("no answer from the portal")));
        assert!(!fall_back(alone, &broke), "no wlroots protocols");
        assert!(!fall_back(Backend::Wlr, &broke));
        assert!(
            !fall_back(behind, &capture("Start: cancelled by the user")),
            "the user said no"
        );
        assert!(
            !fall_back(
                behind,
                &ServerError::Io(std::io::ErrorKind::AddrInUse.into())
            ),
            "not the portal"
        );
    }

    #[test]
    fn strips_are_placed_again_once_settled_and_at_most_once_a_second() {
        let t = Instant::now();
        assert_eq!(place_at(t, None), t + SETTLE);
        assert_eq!(place_at(t + PLACE_EVERY, Some(t)), t + PLACE_EVERY + SETTLE);
        assert_eq!(place_at(t, Some(t)), t + PLACE_EVERY);
    }

    #[test]
    fn a_hold_waits_on_a_timer_only_while_the_keyboard_is_missing() {
        let t = Instant::now();
        assert_eq!(keyboard_due(true, None, t), None);
        assert_eq!(keyboard_due(false, None, t), Some(t + KEYBOARD_WAIT));
        let away = t + Duration::from_secs(9);
        assert_eq!(
            keyboard_due(true, Some(away), t),
            Some(away + KEYBOARD_GRACE)
        );
    }

    #[test]
    fn evdev_buttons_map_to_protocol_buttons() {
        assert_eq!(proto_button(BTN_LEFT), Some(BUTTON_LEFT));
        assert_eq!(proto_button(BTN_RIGHT), Some(BUTTON_RIGHT));
        assert_eq!(proto_button(BTN_MIDDLE), Some(BUTTON_MIDDLE));
        assert_eq!(proto_button(BTN_SIDE), Some(BUTTON_BACK));
        assert_eq!(proto_button(BTN_EXTRA), Some(BUTTON_FORWARD));
        assert_eq!(proto_button(0x115), None);
    }

    #[test]
    fn strips_go_on_the_desktop_border_or_the_attached_monitor() {
        // Two monitors side by side, the right one lower and shorter.
        let mons = [rect(0, 0, 1920, 1080), rect(1920, 200, 1280, 720)];
        assert_eq!(
            strip_plan(&[root(Side::Right, None)], &mons),
            vec![(1, Side::Right)]
        );
        assert_eq!(
            strip_plan(&[root(Side::Left, None)], &mons),
            vec![(0, Side::Left)]
        );
        // Both reach the bottom? No: only the left one does.
        assert_eq!(
            strip_plan(&[root(Side::Top, None)], &mons),
            vec![(0, Side::Top)]
        );
        // Attached to monitor 0's right side, between the two.
        assert_eq!(
            strip_plan(&[root(Side::Right, Some(0))], &mons),
            vec![(0, Side::Right)]
        );
        // The same edge twice is one strip; no monitors, no strips.
        assert_eq!(
            strip_plan(&[root(Side::Right, None), root(Side::Right, None)], &mons),
            vec![(1, Side::Right)]
        );
        assert!(strip_plan(&[root(Side::Right, None)], &[]).is_empty());
    }

    #[test]
    fn strip_pixels_lie_on_the_monitor_edge() {
        let m = rect(1920, 200, 1280, 720);
        assert_eq!(strip_origin(Side::Right, m, (1, 720)), (3199, 200));
        assert_eq!(strip_origin(Side::Left, m, (1, 720)), (1920, 200));
        assert_eq!(strip_origin(Side::Top, m, (1280, 1)), (1920, 200));
        assert_eq!(strip_origin(Side::Bottom, m, (1280, 1)), (1920, 919));
        assert!(crate::edge::at_edge(Side::Right, 3199, 300, m));
        assert!(crate::edge::at_edge(Side::Bottom, 2000, 919, m));
    }

    #[test]
    fn only_a_push_out_of_the_desktop_counts() {
        assert!(outward(Side::Right, 0.5, 0.0));
        assert!(!outward(Side::Right, -3.0, 4.0));
        assert!(outward(Side::Left, -1.0, 0.0));
        assert!(outward(Side::Top, 0.0, -2.0));
        assert!(outward(Side::Bottom, 0.0, 2.0));
        assert!(!outward(Side::Bottom, 5.0, 0.0));
    }

    #[test]
    fn wheel_frames_prefer_high_resolution_then_notches_then_smooth() {
        let mut w = Wheel::default();
        // Down one notch in Wayland is down (negative) in the protocol.
        Wheel::add(&mut w.v120, false, 120);
        Wheel::add(&mut w.discrete, false, 1);
        w.smooth.1 = 15.0;
        assert_eq!(w.frame(), (0, -120));
        Wheel::add(&mut w.discrete, true, -2);
        w.smooth.0 = -30.0;
        assert_eq!(w.frame(), (-240, 0));
        // Touchpad: 15 units are one notch, the rest carries over.
        w.smooth.1 = -10.0;
        assert_eq!(w.frame(), (0, 80));
        w.smooth.1 = -5.0;
        assert_eq!(w.frame(), (0, 40));
        assert_eq!(w.frame(), (0, 0));
    }

    #[test]
    fn fractions_add_up_to_256ths_of_a_pixel() {
        let mut a = Accum::default();
        assert_eq!(a.take(0.5, -0.25), (128, -64));
        assert_eq!(a.take(0.001, 0.0), (0, 0));
        assert_eq!(a.take(0.003, 0.0), (1, 0));
        assert_eq!(a.take(2.0, 0.0), (512, 0));
    }
}
