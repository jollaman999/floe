//! The injector: a libei sender on the socket the RemoteDesktop portal hands
//! out, on two threads of its own.
//!
//! The `inject` thread blocks on the commands and injects each batch as soon
//! as it arrives; the motion thread injects motion itself (see
//! `DirectMotion`). The `libei` thread sleeps in `poll` on the libei socket and
//! on the portal session's [`Wake`], so pings, device changes and the end of
//! the session are seen as they come; while the socket is full it waits for
//! room there too, and sends what was left, of moves in a row the newest
//! alone. They share the devices and the screen under a lock. Neither wakes
//! up while nothing happens.

use std::collections::BTreeSet;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use proto::status::Status;
use proto::wake::Wake;

use reis::PendingRequestResult;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent, EiEventConverter};
use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::ClientError;
use crate::cliplink::ClipLink;
use crate::inject::{
    Cmd, CmdReceiver, Ignored, InputCost, MoveNow, Op, Pos, Rect, Screen, Shared, State,
    cmd_channel, coalesce,
};
use crate::portal;
use crate::session::{Event, InjectorHandle};

/// How long after the session starts libei has to offer an absolute pointer
/// before the user is told there is none.
const DEVICE_WAIT: Duration = Duration::from_secs(10);
/// Told then.
const NO_SCREEN: &str = "libei offered no absolute pointer with a region";
const STATS_EVERY: Duration = Duration::from_secs(1);
/// Longest wait, once the `inject` thread has ended, for a compositor that
/// does not read to take the last input (the release of what is held).
const LAST_WAIT: Duration = Duration::from_secs(1);
/// How much later one more absolute move and frame before the newest of a
/// burst makes the newest (see [`crate::inject::STROKE_BUDGET`]). The
/// requests are only written, so it is not measured as it goes: taken as for
/// an X server, not measured on a compositor.
const MOVE_COST: InputCost = InputCost::new(Duration::from_micros(50));
/// The send buffer asked for on the socket the input goes out on. The kernel
/// doubles it and counts some 800 bytes for a move sent on its own, so it is
/// full with about 30 moves that were not read, and has room again once
/// three quarters of that were. The usual one takes some 280: a compositor or
/// X server that was busy for a moment went through all of them before the
/// newest. Not smaller, so that one that reads once a frame (16 moves at
/// 1000 a second and 60 Hz) does not find it full.
const SEND_BUFFER: usize = 12 * 1024;

/// Has `socket`, a Unix one, take no more than [`SEND_BUFFER`] says. Where
/// that fails the input still goes in, later when the other side is busy.
pub(crate) fn keep_queue_short(socket: impl AsFd) {
    if let Err(e) = rustix::net::sockopt::set_socket_send_buffer_size(socket, SEND_BUFFER) {
        log(format!("input socket buffer: {e}"));
    }
}

fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Opens the portal session (which may wait for the user, until a quit
/// request in `status`) and starts the
/// injector threads. The first screen layout arrives as [`Event::Screen`].
/// The returned thread ends when every command sender is dropped, after
/// applying what was queued, and once the `libei` thread has ended. Each
/// absolute move it injects is counted in `status`.
pub(crate) fn start(
    events: Sender<Event>,
    status: Arc<Status>,
) -> Result<(InjectorHandle, JoinHandle<()>), ClientError> {
    let token_file = portal::default_token_file();
    let (session, fd) = portal::open(
        token_file.as_deref(),
        |m| log(m),
        || status.quit_requested(),
    )
    .map_err(ClientError::Injector)?;
    let clip = if session.clipboard_enabled() {
        join_clipboard(&session)
    } else {
        None
    };
    let ctx = ei::Context::new(UnixStream::from(fd))?;
    let (tx, rx) = cmd_channel();
    // Empty until the libei handshake is done; motion is queued until then.
    let shared: Arc<Shared<Option<Injector>>> = Arc::new(Shared::new(None, &rx));
    let direct = shared.clone();
    let thread = thread::Builder::new()
        .name("inject".into())
        .spawn(move || {
            proto::prio::raise_current_thread("inject");
            let resp = match reis::handshake::ei_handshake_blocking(
                &ctx,
                crate::APP,
                ei::handshake::ContextType::Sender,
            ) {
                Ok(r) => r,
                Err(e) => {
                    let _ = events.send(Event::InjectorFailed(format!("libei handshake: {e}")));
                    return;
                }
            };
            log(format!(
                "libei connected, clipboard access {}",
                if session.clipboard_enabled() {
                    "granted"
                } else {
                    "not granted: copies are not shared with the server either way"
                }
            ));
            let core = Arc::new(Mutex::new(Core::default()));
            let shown = status.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let wake = session.waker();
            let out = Out::new(ctx.clone(), wake.clone());
            let (conn_tx, conn_rx) = mpsc::sync_channel(1);
            let (ei_ctx, ei_events, ei_core, ei_stop, ei_out) =
                (ctx, events.clone(), core.clone(), stop.clone(), out.clone());
            // The event converter stays on the thread that makes it.
            let reading = thread::Builder::new().name("libei".into()).spawn(move || {
                proto::prio::raise_current_thread("libei");
                let conv = EiEventConverter::new(&ei_ctx, resp);
                let _ = conn_tx.send(conv.connection().clone());
                let mut reader = Reader {
                    closed: Box::new(move || session.closed()),
                    ctx: ei_ctx,
                    conv,
                    core: ei_core,
                    sequence: 0,
                    events: ei_events,
                    status: shown,
                    tell_at: Some(Instant::now() + DEVICE_WAIT),
                    stop: ei_stop,
                    out: ei_out,
                };
                if let Some(why) = reader.run() {
                    let _ = reader.events.send(Event::InjectorFailed(why));
                }
            });
            let reading = match reading {
                Ok(t) => t,
                Err(e) => {
                    let _ = events.send(Event::InjectorFailed(format!("libei thread: {e}")));
                    return;
                }
            };
            let Ok(conn) = conn_rx.recv() else {
                let _ = reading.join();
                return;
            };
            *shared.lock() = Some(Injector {
                out,
                conn,
                core,
                moves: 0,
                status,
                coalesced: 0,
                stats_at: Instant::now(),
                ops: Vec::new(),
                touched: Vec::new(),
                places: Vec::new(),
            });
            run(&shared, &rx);
            stop.store(true, Ordering::Release);
            wake.wake();
            let _ = reading.join();
            let _ = events.send(Event::InjectorFailed("stopped".into()));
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

/// The clipboard of `session`, on its connection; `None` (logged) when it
/// cannot be joined. It stops working when the session closes.
fn join_clipboard(session: &portal::Session) -> Option<Arc<ClipLink>> {
    let attached =
        clip::portal::PortalClipboard::attach(session.connection().clone(), session.path());
    let link = attached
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

/// What routing needs to know about a libei device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DevInfo {
    abs: bool,
    button: bool,
    scroll: bool,
    keyboard: bool,
    resumed: bool,
    regions: Vec<Rect>,
    /// Largest physical scale of its regions, in percent.
    scale_pct: u16,
}

/// Which device an operation goes to: a resumed one with the capability;
/// for buttons and wheel the absolute pointer is preferred, for a move the one
/// whose region holds the point.
fn pick(devs: &[DevInfo], op: &Op) -> Option<usize> {
    let live = || devs.iter().enumerate().filter(|(_, d)| d.resumed);
    match *op {
        Op::MoveTo { x, y } => {
            let (x, y) = (x as i64, y as i64);
            live()
                .filter(|(_, d)| d.abs)
                .find(|(_, d)| {
                    d.regions.iter().any(|r| {
                        x >= i64::from(r.x)
                            && x < i64::from(r.x) + i64::from(r.w)
                            && y >= i64::from(r.y)
                            && y < i64::from(r.y) + i64::from(r.h)
                    })
                })
                .or_else(|| live().find(|(_, d)| d.abs))
                .map(|(i, _)| i)
        }
        Op::Button { .. } => live()
            .filter(|(_, d)| d.button)
            .max_by_key(|(i, d)| (d.abs, std::cmp::Reverse(*i)))
            .map(|(i, _)| i),
        Op::Scroll { .. } => live()
            .filter(|(_, d)| d.scroll)
            .max_by_key(|(i, d)| (d.abs, std::cmp::Reverse(*i)))
            .map(|(i, _)| i),
        Op::Key { .. } => live().find(|(_, d)| d.keyboard).map(|(i, _)| i),
    }
}

fn op_kind(op: &Op) -> &'static str {
    match op {
        Op::MoveTo { .. } => "absolute pointer",
        Op::Button { .. } => "button",
        Op::Scroll { .. } => "scroll",
        Op::Key { .. } => "keyboard",
    }
}

struct Device {
    dev: reis::event::Device,
    info: DevInfo,
}

impl Device {
    fn new(dev: reis::event::Device) -> Device {
        let info = DevInfo {
            abs: dev.has_capability(DeviceCapability::PointerAbsolute),
            button: dev.has_capability(DeviceCapability::Button),
            scroll: dev.has_capability(DeviceCapability::Scroll),
            keyboard: dev.has_capability(DeviceCapability::Keyboard),
            resumed: false,
            regions: dev
                .regions()
                .iter()
                .map(|r| Rect {
                    x: r.x as i32,
                    y: r.y as i32,
                    w: r.width,
                    h: r.height,
                })
                .collect(),
            scale_pct: dev
                .regions()
                .iter()
                .map(|r| (r.scale * 100.0).round() as u16)
                .max()
                .unwrap_or(100),
        };
        Device { dev, info }
    }

    fn describe(&self) -> String {
        let i = &self.info;
        let mut caps = Vec::new();
        for (on, name) in [
            (i.abs, "absolute"),
            (i.button, "button"),
            (i.scroll, "scroll"),
            (i.keyboard, "keyboard"),
        ] {
            if on {
                caps.push(name);
            }
        }
        let regions: Vec<String> = i.regions.iter().map(|r| r.to_string()).collect();
        format!(
            "\"{}\" [{}]{}",
            self.dev.name().unwrap_or("?"),
            caps.join(" "),
            if regions.is_empty() {
                String::new()
            } else {
                format!(" regions {}", regions.join(" "))
            }
        )
    }
}

/// What both threads use: the devices libei offers and the screen they make.
#[derive(Default)]
struct Core {
    devices: Vec<Device>,
    /// The `info` of each of `devices`, kept in step, for routing.
    infos: Vec<DevInfo>,
    /// `None` until libei offers an absolute pointer with regions.
    state: Option<State>,
    /// What came while the socket was full, for the `libei` thread to send
    /// (see [`queue_op`]).
    waiting: Vec<Op>,
    /// Operation kinds already logged as having no device.
    unroutable: BTreeSet<&'static str>,
    ignored_logged: Ignored,
}

impl Core {
    fn devices_changed(&mut self) {
        self.infos.clear();
        self.infos
            .extend(self.devices.iter().map(|d| d.info.clone()));
    }
}

fn lock(core: &Mutex<Core>) -> MutexGuard<'_, Core> {
    core.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the `inject` thread applies the commands with, shared with the
/// motion thread.
struct Injector {
    out: Out,
    conn: reis::event::Connection,
    core: Arc<Mutex<Core>>,
    moves: u64,
    status: Arc<Status>,
    coalesced: u64,
    stats_at: Instant,
    /// Kept from batch to batch, so a batch allocates nothing.
    ops: Vec<Op>,
    touched: Vec<usize>,
    places: Vec<Pos>,
}

/// Queues `op` behind what waits for room in the socket: every key, button
/// and wheel notch, but a move in place of the one right before it, so the
/// newest is not held up by those before it. Whether it took one's place.
fn queue_op(waiting: &mut Vec<Op>, op: Op) -> bool {
    if matches!(op, Op::MoveTo { .. })
        && let Some(last @ Op::MoveTo { .. }) = waiting.last_mut()
    {
        *last = op;
        return true;
    }
    waiting.push(op);
    false
}

/// Sends what either thread wrote to the libei socket, with [`Core`] locked.
#[derive(Clone)]
struct Out {
    ctx: ei::Context,
    /// The socket had no room for all of it: the `libei` thread sends the
    /// rest once there is.
    full: Arc<AtomicBool>,
    /// Wakes the `libei` thread.
    wake: Arc<Wake>,
}

impl Out {
    fn new(ctx: ei::Context, wake: Arc<Wake>) -> Out {
        keep_queue_short(&ctx);
        Out {
            ctx,
            full: Arc::default(),
            wake,
        }
    }

    /// Hands what is written to libei, without waiting. reis keeps what a
    /// full socket does not take: the `libei` thread is woken to wait for
    /// room, once until it looks.
    fn flush(&self) {
        if self.is_full_after_flush() && !self.full.swap(true, Ordering::AcqRel) {
            self.wake.wake();
        }
    }

    /// [`Out::flush`] on the `libei` thread itself: whether it is to wait
    /// for room.
    fn flush_rest(&self) -> bool {
        // Before the flush: one that finds the socket full after it wakes
        // this thread again.
        self.full.store(false, Ordering::Release);
        let full = self.is_full_after_flush();
        if full {
            self.full.store(true, Ordering::Release);
        }
        full
    }

    /// Any other error is the connection's end, which reading it tells.
    fn is_full_after_flush(&self) -> bool {
        self.ctx.flush() == Err(rustix::io::Errno::WOULDBLOCK)
    }
}

/// Blocks until `fd` is readable (or hung up), a wake came, `timeout` passed
/// (`None`: no limit) or, with `room`, `fd` takes more.
fn wait(
    fd: BorrowedFd<'_>,
    wake: &Wake,
    room: bool,
    timeout: Option<Duration>,
) -> std::io::Result<()> {
    if !room {
        return wake.wait(fd, timeout).map(|_| ());
    }
    let mut fds = [
        PollFd::new(&fd, PollFlags::IN | PollFlags::OUT),
        PollFd::new(wake, PollFlags::IN),
    ];
    let timeout = timeout.and_then(|d| Timespec::try_from(d).ok());
    match poll(&mut fds, timeout.as_ref()) {
        Ok(_) | Err(rustix::io::Errno::INTR) => {}
        Err(e) => return Err(e.into()),
    }
    // Uses up a wake that came.
    wake.wait(fd, Some(Duration::ZERO)).map(|_| ())
}

/// The `libei` thread: reads the libei socket and watches the portal session.
struct Reader {
    /// Why the portal session ended, once it did.
    closed: Box<dyn Fn() -> Option<String> + Send>,
    ctx: ei::Context,
    conv: EiEventConverter,
    core: Arc<Mutex<Core>>,
    sequence: u32,
    events: Sender<Event>,
    status: Arc<Status>,
    /// When to tell that there is no absolute pointer; `None` once told.
    tell_at: Option<Instant>,
    /// Set by the `inject` thread, with a wake, when it ends.
    stop: Arc<AtomicBool>,
    out: Out,
}

fn now_us() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1_000
}

impl Reader {
    /// Runs until the `inject` thread ends (`None`) or libei or the portal
    /// session cannot go on (`Some(why)`). With no absolute pointer, as while
    /// no monitor is on, it waits for one with the session open: the desktop
    /// offers it as soon as there is a monitor, and opening the session again
    /// may ask the user again.
    fn run(&mut self) -> Option<String> {
        let mut give_up = None;
        loop {
            let mut last = None;
            if self.stop.load(Ordering::Acquire) {
                let at = *give_up.get_or_insert_with(|| Instant::now() + LAST_WAIT);
                let left = at.saturating_duration_since(Instant::now());
                if left.is_zero() || !self.send_rest() {
                    return None;
                }
                last = Some(left);
            }
            if let Some(why) = (self.closed)() {
                return Some(why);
            }
            if let Err(why) = self.read_ei() {
                return Some(why);
            }
            let full = self.send_rest();
            let timeout = match self.tell_at {
                Some(at) if lock(&self.core).state.is_none() => {
                    let left = at.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        self.tell_at = None;
                        log(format!("{NO_SCREEN}: waiting for a monitor"));
                        self.status.set_error(NO_SCREEN);
                        None
                    } else {
                        Some(left)
                    }
                }
                _ => None,
            };
            if let Err(e) = wait(self.ctx.as_fd(), &self.out.wake, full, last.or(timeout)) {
                return Some(format!("libei poll: {e}"));
            }
        }
    }

    /// Sends what the socket did not take and then what came since, each
    /// in a frame of its own: a press and release in one frame may count as
    /// neither. Whether this is to wait for room.
    fn send_rest(&self) -> bool {
        let mut core = lock(&self.core);
        if self.out.flush_rest() {
            return true;
        }
        if core.waiting.is_empty() {
            return false;
        }
        let mut touched = Vec::new();
        for op in std::mem::take(&mut core.waiting) {
            let conn = self.conv.connection();
            core.write_ops(&[op], conn, &self.status, &mut touched);
        }
        self.out.flush_rest()
    }

    fn read_ei(&mut self) -> Result<(), String> {
        let bind = DeviceCapability::PointerAbsolute
            | DeviceCapability::Button
            | DeviceCapability::Scroll
            | DeviceCapability::Keyboard;
        // Ok(0) is "nothing to read"; the end of the socket is an error.
        self.ctx.read().map_err(|e| format!("libei: {e}"))?;
        while let Some(r) = self.ctx.pending_event() {
            match r {
                PendingRequestResult::Request(ev) => self
                    .conv
                    .handle_event(ev)
                    .map_err(|e| format!("libei protocol: {e}"))?,
                PendingRequestResult::ParseError(e) => return Err(format!("libei parse: {e}")),
                PendingRequestResult::InvalidObject(_) => {}
            }
        }
        let core = self.core.clone();
        let mut core = lock(&core);
        let mut changed = false;
        let mut devices = false;
        while let Some(ev) = self.conv.next_event() {
            devices |= matches!(
                ev,
                EiEvent::DeviceAdded(_)
                    | EiEvent::DeviceRemoved(_)
                    | EiEvent::DeviceResumed(_)
                    | EiEvent::DevicePaused(_)
            );
            match ev {
                EiEvent::SeatAdded(s) => {
                    s.seat.bind_capabilities(bind);
                }
                EiEvent::DeviceAdded(d) => {
                    let dev = Device::new(d.device);
                    log(format!("device added: {}", dev.describe()));
                    changed |= dev.info.abs;
                    core.devices.push(dev);
                }
                EiEvent::DeviceRemoved(d) => {
                    if let Some(i) = core.devices.iter().position(|x| x.dev == d.device) {
                        let dev = core.devices.remove(i);
                        log(format!("device removed: {}", dev.describe()));
                        changed |= dev.info.abs;
                    }
                }
                EiEvent::DeviceResumed(d) => {
                    if let Some(dev) = core.devices.iter_mut().find(|x| x.dev == d.device) {
                        dev.info.resumed = true;
                        dev.dev
                            .device()
                            .start_emulating(self.conv.connection().serial(), self.sequence);
                        self.sequence = self.sequence.wrapping_add(1);
                    }
                }
                EiEvent::DevicePaused(d) => {
                    if let Some(dev) = core.devices.iter_mut().find(|x| x.dev == d.device) {
                        dev.info.resumed = false;
                        log(format!("device paused: {}", dev.describe()));
                    }
                }
                EiEvent::Disconnected(d) => {
                    return Err(format!(
                        "libei disconnected: {:?}{}",
                        d.reason,
                        d.explanation.map(|e| format!(" ({e})")).unwrap_or_default()
                    ));
                }
                _ => {}
            }
        }
        if devices {
            core.devices_changed();
        }
        if changed {
            update_screen(&mut core, &self.events);
        }
        Ok(())
    }
}

fn update_screen(core: &mut Core, events: &Sender<Event>) {
    let regions: Vec<Rect> = core
        .devices
        .iter()
        .filter(|d| d.info.abs)
        .flat_map(|d| d.info.regions.iter().copied())
        .collect();
    let scale_pct = core
        .devices
        .iter()
        .filter(|d| d.info.abs)
        .map(|d| d.info.scale_pct)
        .max()
        .filter(|&p| p > 0)
        .unwrap_or(100);
    let Some(screen) = Screen::new(regions).map(|s| s.with_scale_pct(scale_pct)) else {
        if core.state.is_some() {
            log("no absolute pointer region left");
        }
        return;
    };
    match &mut core.state {
        Some(st) if *st.screen() == screen => return,
        Some(st) => st.set_screen(screen.clone()),
        None => core.state = Some(State::new(screen.clone())),
    }
    log(format!("absolute pointer area {screen}"));
    let _ = events.send(Event::Screen(screen));
}

/// The `inject` thread: runs until every command sender is gone, after
/// applying what was queued.
fn run(shared: &Shared<Option<Injector>>, rx: &CmdReceiver) {
    let mut batch = Vec::new();
    loop {
        // Waits without limit unless a rate line is due.
        let due = shared.lock().as_ref().and_then(Injector::stats_due);
        let first = match due {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(left) => rx.recv_timeout(left),
        };
        match first {
            Ok(c) => {
                batch.push(c);
                batch.extend(rx.try_iter());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let mut inj = shared.lock();
        let Some(inj) = inj.as_mut() else {
            return;
        };
        inj.start_window();
        if !batch.is_empty() {
            let received = batch.len();
            inj.apply(&mut batch);
            rx.applied(received);
            batch.clear();
        }
        inj.log_stats();
    }
}

impl Injector {
    /// The window of the next rate starts with its first move.
    fn start_window(&mut self) {
        if self.moves == 0 {
            self.stats_at = Instant::now();
            self.coalesced = 0;
        }
    }

    fn apply(&mut self, batch: &mut Vec<Cmd>) {
        let core = self.core.clone();
        let mut core = lock(&core);
        let core = &mut *core;
        let Some(state) = &mut core.state else {
            return;
        };
        self.coalesced += coalesce(batch, state, MOVE_COST.keep()) as u64;
        let ops = &mut self.ops;
        ops.clear();
        let was = state.entered();
        for c in batch.iter() {
            state.handle(*c, ops);
        }
        if was && !state.entered() && state.ignored != core.ignored_logged {
            log(format!("ignored so far: {:?}", state.ignored));
            core.ignored_logged = state.ignored;
        }
        self.send_ops(core);
    }

    /// Sends `self.ops` (one write to the socket), or queues them while the
    /// socket is full.
    fn send_ops(&mut self, core: &mut Core) {
        if self.out.full.load(Ordering::Acquire) {
            for &op in &self.ops {
                if queue_op(&mut core.waiting, op) {
                    self.coalesced += 1;
                } else if matches!(op, Op::MoveTo { .. }) {
                    self.moves += 1;
                }
            }
            return;
        }
        self.moves += core.write_ops(&self.ops, &self.conn, &self.status, &mut self.touched);
        self.out.flush();
    }
}

impl Core {
    /// Writes `ops` for the devices that take them, a frame on each device
    /// used, to be flushed. What libei takes once in a frame (see [`again`])
    /// starts another one the second time: the moves of a path go in a frame
    /// each. Returns how many moves there were.
    fn write_ops(
        &mut self,
        ops: &[Op],
        conn: &reis::event::Connection,
        status: &Status,
        touched: &mut Vec<usize>,
    ) -> u64 {
        touched.clear();
        let mut moves = 0;
        // Where in `ops` the frame being filled starts.
        let mut frame = 0;
        for (n, op) in ops.iter().enumerate() {
            if ops[frame..n].iter().any(|o| again(o, op)) {
                end_frame(conn, self, touched);
                frame = n;
            }
            let Some(i) = pick(&self.infos, op) else {
                if self.unroutable.insert(op_kind(op)) {
                    log(format!("no resumed {} device, dropping input", op_kind(op)));
                }
                continue;
            };
            let dev = &self.devices[i].dev;
            let sent = match *op {
                Op::MoveTo { x, y } => {
                    moves += 1;
                    status.count_motion();
                    dev.interface::<ei::PointerAbsolute>()
                        .map(|p| p.motion_absolute(x, y))
                }
                Op::Button { code, down } => dev.interface::<ei::Button>().map(|b| {
                    b.button(
                        code,
                        if down {
                            ei::button::ButtonState::Press
                        } else {
                            ei::button::ButtonState::Released
                        },
                    )
                }),
                Op::Scroll { dx, dy } => dev
                    .interface::<ei::Scroll>()
                    .map(|s| s.scroll_discrete(dx, dy)),
                Op::Key { code, down } => dev.interface::<ei::Keyboard>().map(|k| {
                    k.key(
                        code,
                        if down {
                            ei::keyboard::KeyState::Press
                        } else {
                            ei::keyboard::KeyState::Released
                        },
                    )
                }),
            };
            if sent.is_some() && !touched.contains(&i) {
                touched.push(i);
            }
        }
        end_frame(conn, self, touched);
        moves
    }
}

/// Whether `b` may not go in the frame `a` is in: libei takes one move, one
/// turn of the wheel and one change of each key and button in a frame, and a
/// compositor may drop them all when there are more.
fn again(a: &Op, b: &Op) -> bool {
    match (a, b) {
        (Op::MoveTo { .. }, Op::MoveTo { .. }) | (Op::Scroll { .. }, Op::Scroll { .. }) => true,
        (Op::Button { code: a, .. }, Op::Button { code: b, .. })
        | (Op::Key { code: a, .. }, Op::Key { code: b, .. }) => a == b,
        _ => false,
    }
}

/// Ends the frame on each device in `touched`, which is emptied.
fn end_frame(conn: &reis::event::Connection, core: &Core, touched: &mut Vec<usize>) {
    let (serial, t) = (conn.serial(), now_us());
    for i in touched.drain(..) {
        core.devices[i].dev.device().frame(serial, t);
    }
}

impl MoveNow for Injector {
    /// libei takes absolute positions as floats.
    const FRACTIONS: bool = true;

    fn cmds_now(&mut self, cmds: &mut Vec<Cmd>) -> bool {
        self.start_window();
        self.apply(cmds);
        true
    }

    /// `apply` for a lone motion, with no allocation.
    fn move_now(&mut self, p: Pos) -> bool {
        let core = self.core.clone();
        let mut core = lock(&core);
        let core = &mut *core;
        let Some(state) = &mut core.state else {
            // No screen yet: the injector thread drops it.
            return false;
        };
        let Some(p) = state.motion(p) else {
            return true;
        };
        self.start_window();
        self.ops.clear();
        self.ops.push(p.move_to());
        self.send_ops(core);
        self.log_stats();
        true
    }

    /// A move in a frame of its own for each place [`State::path`] keeps,
    /// and one flush.
    fn path_now(&mut self, points: &[Pos]) -> bool {
        let core = self.core.clone();
        let mut core = lock(&core);
        let core = &mut *core;
        let Some(state) = &mut core.state else {
            // No screen yet: the injector thread drops it.
            return false;
        };
        let mut places = std::mem::take(&mut self.places);
        state.path(points, MOVE_COST.keep(), &mut places);
        if !places.is_empty() {
            self.start_window();
            self.ops.clear();
            self.ops.extend(places.iter().map(|p| p.move_to()));
            self.send_ops(core);
            self.log_stats();
        }
        self.places = places;
        true
    }
}

impl Injector {
    /// How long until the rate line is due, while there is one to log.
    fn stats_due(&self) -> Option<Duration> {
        (self.moves > 0 && proto::status::verbose())
            .then(|| STATS_EVERY.saturating_sub(self.stats_at.elapsed()))
    }

    fn log_stats(&mut self) {
        let elapsed = self.stats_at.elapsed();
        if self.moves == 0 || elapsed < STATS_EVERY {
            return;
        }
        if proto::status::verbose() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use reis::eis;
    use reis::handshake::EisHandshaker;
    use reis::request::{DeviceCapability as Has, EisRequest, EisRequestConverter};

    fn r(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    #[test]
    fn routes_each_op_to_a_resumed_device_with_the_capability() {
        let rel = DevInfo {
            button: true,
            scroll: true,
            resumed: true,
            ..Default::default()
        };
        let left = DevInfo {
            abs: true,
            button: true,
            scroll: true,
            resumed: true,
            regions: vec![r(0, 0, 1920, 1080)],
            ..Default::default()
        };
        let right = DevInfo {
            abs: true,
            resumed: true,
            regions: vec![r(1920, 0, 1280, 1024)],
            ..Default::default()
        };
        let kbd = DevInfo {
            keyboard: true,
            resumed: true,
            ..Default::default()
        };
        let devs = vec![rel.clone(), left.clone(), right.clone(), kbd.clone()];
        assert_eq!(pick(&devs, &Op::MoveTo { x: 2000.0, y: 5.0 }), Some(2));
        assert_eq!(pick(&devs, &Op::MoveTo { x: 10.0, y: 5.0 }), Some(1));
        assert_eq!(pick(&devs, &Op::MoveTo { x: -10.0, y: 5.0 }), Some(1));
        assert_eq!(
            pick(
                &devs,
                &Op::Button {
                    code: 0x110,
                    down: true
                }
            ),
            Some(1)
        );
        assert_eq!(pick(&devs, &Op::Scroll { dx: 0, dy: 120 }), Some(1));
        assert_eq!(
            pick(
                &devs,
                &Op::Key {
                    code: 30,
                    down: true
                }
            ),
            Some(3)
        );

        let paused = DevInfo {
            resumed: false,
            ..left
        };
        let devs = vec![
            rel,
            paused,
            right,
            DevInfo {
                resumed: false,
                ..kbd
            },
        ];
        assert_eq!(pick(&devs, &Op::MoveTo { x: 10.0, y: 5.0 }), Some(2));
        assert_eq!(
            pick(
                &devs,
                &Op::Button {
                    code: 0x110,
                    down: true
                }
            ),
            Some(0)
        );
        assert_eq!(
            pick(
                &devs,
                &Op::Key {
                    code: 30,
                    down: true
                }
            ),
            None
        );
    }

    /// The other end of the libei socket, with one device for everything,
    /// on a thread of its own.
    struct Compositor {
        ctx: eis::Context,
        conv: Option<EisRequestConverter>,
        hello: EisHandshaker,
        device: Option<reis::request::Device>,
        keys: Vec<(u32, bool)>,
        /// All the input, in order.
        seen: Vec<Op>,
        /// How much of `seen` had come at the end of each frame.
        frames: Vec<usize>,
    }

    impl Compositor {
        fn new(socket: UnixStream) -> Compositor {
            let ctx = eis::Context::new(socket).unwrap();
            Compositor {
                hello: EisHandshaker::new(&ctx, 1),
                ctx,
                conv: None,
                device: None,
                keys: Vec::new(),
                seen: Vec::new(),
                frames: Vec::new(),
            }
        }

        /// Reads what comes within `wait`, and answers it.
        fn read(&mut self, wait: Duration) {
            if !proto::wake::readable(self.ctx.as_fd(), Some(wait)).unwrap() {
                return;
            }
            self.ctx.read().unwrap();
            while let Some(r) = self.ctx.pending_request() {
                let PendingRequestResult::Request(r) = r else {
                    panic!("{r:?}");
                };
                let Some(conv) = &mut self.conv else {
                    if let Some(resp) = self.hello.handle_request(r).unwrap() {
                        let conv = EisRequestConverter::new(&self.ctx, resp, 1);
                        let _ = conv.handle().add_seat(
                            Some("seat"),
                            Has::PointerAbsolute | Has::Button | Has::Scroll | Has::Keyboard,
                        );
                        self.conv = Some(conv);
                    }
                    continue;
                };
                conv.handle_request(r).unwrap();
                while let Some(r) = conv.next_request() {
                    match r {
                        EisRequest::Bind(b) if self.device.is_none() => {
                            let device = b.seat.add_device(
                                Some("all"),
                                eis::device::DeviceType::Virtual,
                                b.capabilities,
                                |d| d.device().region(0, 0, 1920, 1080, 1.0),
                            );
                            device.resumed();
                            self.device = Some(device);
                        }
                        EisRequest::KeyboardKey(k) => {
                            let down = k.state == eis::keyboard::KeyState::Press;
                            self.keys.push((k.key, down));
                            self.seen.push(Op::Key { code: k.key, down });
                        }
                        EisRequest::PointerMotionAbsolute(m) => self.seen.push(Op::MoveTo {
                            x: m.dx_absolute,
                            y: m.dy_absolute,
                        }),
                        EisRequest::Button(b) => self.seen.push(Op::Button {
                            code: b.button,
                            down: b.state == eis::button::ButtonState::Press,
                        }),
                        EisRequest::ScrollDiscrete(s) => self.seen.push(Op::Scroll {
                            dx: s.discrete_dx,
                            dy: s.discrete_dy,
                        }),
                        EisRequest::Frame(_) => self.frames.push(self.seen.len()),
                        _ => {}
                    }
                }
            }
            self.ctx.flush().unwrap();
        }
    }

    /// An injector and its `libei` thread, on a compositor that offered its
    /// device; `turns` counts how often that thread woke up.
    struct Running {
        inj: Injector,
        comp: Compositor,
        turns: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: JoinHandle<Option<String>>,
    }

    impl Running {
        fn new() -> Running {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let ready = Arc::new(AtomicBool::new(false));
            let ready2 = ready.clone();
            let answering = thread::spawn(move || {
                let mut c = Compositor::new(theirs);
                while !ready2.load(Ordering::Acquire) {
                    c.read(Duration::from_millis(10));
                }
                c
            });
            let ctx = ei::Context::new(ours).unwrap();
            let resp = reis::handshake::ei_handshake_blocking(
                &ctx,
                "test",
                ei::handshake::ContextType::Sender,
            )
            .unwrap();
            let core = Arc::new(Mutex::new(Core::default()));
            let stop = Arc::new(AtomicBool::new(false));
            let turns = Arc::new(AtomicUsize::new(0));
            let out = Out::new(ctx.clone(), Arc::new(Wake::new().unwrap()));
            let (conn_tx, conn_rx) = mpsc::channel();
            let (events, screens) = mpsc::channel();
            let (core2, stop2, turns2, out2) =
                (core.clone(), stop.clone(), turns.clone(), out.clone());
            let thread = thread::spawn(move || {
                let conv = EiEventConverter::new(&ctx, resp);
                conn_tx.send(conv.connection().clone()).unwrap();
                Reader {
                    closed: Box::new(move || {
                        turns2.fetch_add(1, Ordering::Relaxed);
                        None
                    }),
                    ctx,
                    conv,
                    core: core2,
                    sequence: 0,
                    events,
                    status: Arc::new(Status::new()),
                    tell_at: Some(Instant::now() + DEVICE_WAIT),
                    stop: stop2,
                    out: out2,
                }
                .run()
            });
            let conn = conn_rx.recv().unwrap();
            let end = Instant::now() + Duration::from_secs(30);
            while !lock(&core).infos.iter().any(|i| i.resumed) || lock(&core).state.is_none() {
                assert!(Instant::now() < end, "no device came");
                thread::sleep(Duration::from_millis(1));
            }
            ready.store(true, Ordering::Release);
            let comp = answering.join().unwrap();
            assert!(matches!(screens.recv().unwrap(), Event::Screen(_)));
            let inj = Injector {
                out,
                conn,
                core,
                moves: 0,
                status: Arc::new(Status::new()),
                coalesced: 0,
                stats_at: Instant::now(),
                ops: Vec::new(),
                touched: Vec::new(),
                places: Vec::new(),
            };
            Running {
                inj,
                comp,
                turns,
                stop,
                thread,
            }
        }

        fn send(&mut self, op: Op) {
            let core = self.inj.core.clone();
            self.inj.ops.clear();
            self.inj.ops.push(op);
            self.inj.send_ops(&mut lock(&core));
        }

        fn key(&mut self, down: bool) {
            self.send(Op::Key { code: 30, down });
        }

        fn end(self) {
            self.stop.store(true, Ordering::Release);
            self.inj.out.wake.wake();
            assert_eq!(self.thread.join().unwrap(), None);
        }
    }

    /// The last input sent while the compositor does not read gets there
    /// once it does, with no input after it: a key let go stayed held.
    #[test]
    fn what_a_full_socket_did_not_take_goes_out_once_there_is_room() {
        const MOVES: usize = 20_000;
        let mut r = Running::new();
        r.key(true);
        let at = |i: usize| Op::MoveTo {
            x: (i % 1920) as f32,
            y: 5.0,
        };
        for i in 0..MOVES {
            r.send(at(i));
        }
        r.key(false);
        // The `libei` thread sleeps while there is no room.
        thread::sleep(Duration::from_millis(100));
        let before = r.turns.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(300));
        let woke = r.turns.load(Ordering::Relaxed) - before;
        let end = Instant::now() + Duration::from_secs(10);
        while r.comp.keys.len() < 2 && Instant::now() < end {
            r.comp.read(Duration::from_millis(20));
        }
        assert_eq!(r.comp.keys, [(30, true), (30, false)]);
        let up = Op::Key {
            code: 30,
            down: false,
        };
        assert!(r.comp.seen.ends_with(&[at(MOVES - 1), up]));
        assert!(woke <= 2, "woke up {woke} times with nothing to do");
        // Room again: it no longer waits for that.
        thread::sleep(Duration::from_millis(50));
        let before = r.turns.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(200));
        let woke = r.turns.load(Ordering::Relaxed) - before;
        assert!(woke <= 2, "woke up {woke} times with nothing to do");
        r.end();
    }

    /// While the compositor does not read, the newest move takes the place of
    /// the one that waits, a button held or not, so the cursor is where it is
    /// to be as soon as the compositor reads again. Keys, buttons and wheel
    /// notches all get there, in order, each where the cursor was.
    #[test]
    fn only_the_newest_move_waits_for_a_compositor_that_does_not_read() {
        let mut r = Running::new();
        let mut presses = Vec::new();
        for i in 0..3000 {
            let at = Op::MoveTo {
                x: (i % 1920) as f32,
                y: (i / 1920) as f32,
            };
            r.send(at);
            let press = match i {
                // One while the socket still takes all.
                2 | 1000 | 2000 | 2500 => Op::Button {
                    code: 0x110,
                    down: i % 1000 != 500 && i != 1000,
                },
                1500 | 1501 => Op::Scroll { dx: 0, dy: 120 },
                1700 | 1701 => Op::Key {
                    code: 30,
                    down: i == 1700,
                },
                _ => continue,
            };
            r.send(press);
            presses.push((at, press));
        }
        let last = Op::MoveTo {
            x: (2999 % 1920) as f32,
            y: 1.0,
        };
        let end = Instant::now() + Duration::from_secs(10);
        while r.comp.seen.last() != Some(&last) && Instant::now() < end {
            r.comp.read(Duration::from_millis(20));
        }
        let seen = &r.comp.seen;
        assert_eq!(seen.last(), Some(&last));
        let is_move = |op: &Op| matches!(op, Op::MoveTo { .. });
        let got: Vec<_> = seen
            .windows(2)
            .filter(|w| !is_move(&w[1]))
            .map(|w| (w[0], w[1]))
            .collect();
        assert_eq!(got, presses);
        let moves = seen.iter().filter(|op| is_move(op)).count();
        assert!(moves <= 64, "{moves} moves came late");
        r.end();
    }

    /// What is held is let go though the session ends in a stall.
    #[test]
    fn the_last_input_gets_there_when_the_end_comes_with_the_socket_full() {
        let mut r = Running::new();
        r.key(true);
        for x in 0..1000 {
            r.send(Op::MoveTo {
                x: x as f32,
                y: 5.0,
            });
        }
        r.key(false);
        r.stop.store(true, Ordering::Release);
        r.inj.out.wake.wake();
        thread::sleep(Duration::from_millis(100));
        let end = Instant::now() + Duration::from_secs(2);
        while r.comp.keys.len() < 2 && Instant::now() < end {
            r.comp.read(Duration::from_millis(20));
        }
        assert_eq!(r.comp.keys, [(30, true), (30, false)]);
        r.end();
    }

    /// A click or a key pressed and let go in one batch is not in one frame,
    /// where a compositor may take it for nothing.
    #[test]
    fn a_frame_has_one_change_of_each_key_and_button_at_most() {
        let mut r = Running::new();
        let at = |x| Op::MoveTo { x, y: 5.0 };
        let button = |code, down| Op::Button { code, down };
        let key = |code, down| Op::Key { code, down };
        let wheel = Op::Scroll { dx: 0, dy: 120 };
        let frames: [&[Op]; 5] = [
            &[at(1.0), button(0x110, true), key(30, true), key(31, true)],
            &[button(0x110, false), key(30, false)],
            &[key(30, true), key(31, false), wheel],
            &[wheel, at(2.0)],
            &[at(3.0), key(30, false)],
        ];
        let ops = frames.concat();
        let core = r.inj.core.clone();
        r.inj.ops.clone_from(&ops);
        r.inj.send_ops(&mut lock(&core));
        let end = Instant::now() + Duration::from_secs(10);
        while r.comp.frames.last() != Some(&ops.len()) && Instant::now() < end {
            r.comp.read(Duration::from_millis(20));
        }
        assert_eq!(r.comp.seen, ops);
        assert_eq!(r.comp.frames, [4, 6, 9, 11, 13]);
        r.end();
    }

    /// Input that fits does not wake the `libei` thread.
    #[test]
    fn input_that_fits_goes_out_without_the_other_thread() {
        let mut r = Running::new();
        thread::sleep(Duration::from_millis(50));
        let before = r.turns.load(Ordering::Relaxed);
        for down in [true, false] {
            r.key(down);
            let end = Instant::now() + Duration::from_secs(10);
            while r.comp.keys.last() != Some(&(30, down)) && Instant::now() < end {
                r.comp.read(Duration::from_millis(20));
            }
        }
        assert_eq!(r.comp.keys, [(30, true), (30, false)]);
        assert_eq!(r.turns.load(Ordering::Relaxed), before);
        r.end();
    }

    /// The desktop's end of `socket`: offers a seat with no device, as with
    /// every monitor off, then a pointer on `monitor` once told to.
    fn desktop(socket: UnixStream, on: mpsc::Receiver<()>, monitor: Rect) {
        use reis::eis;
        use reis::handshake::EisHandshaker;
        use reis::request::EisRequestConverter;
        let ctx = eis::Context::new(socket).unwrap();
        let mut shaking = EisHandshaker::new(&ctx, 1);
        let mut conv: Option<EisRequestConverter> = None;
        let mut seat = None;
        let mut offered = false;
        loop {
            proto::wake::readable(ctx.as_fd(), Some(Duration::from_millis(10))).unwrap();
            // The client is gone: the test is over.
            if ctx.read().is_err() {
                return;
            }
            while let Some(r) = ctx.pending_request() {
                let PendingRequestResult::Request(r) = r else {
                    panic!("a broken request");
                };
                if let Some(conv) = &mut conv {
                    conv.handle_request(r).unwrap();
                } else if let Some(resp) = shaking.handle_request(r).unwrap() {
                    let c = conv.insert(EisRequestConverter::new(&ctx, resp, 1));
                    seat = Some(c.handle().add_seat(
                        Some("seat"),
                        DeviceCapability::PointerAbsolute | DeviceCapability::Button,
                    ));
                }
            }
            if let Some(seat) = &seat
                && !offered
                && on.try_recv().is_ok()
            {
                offered = true;
                seat.add_device(
                    Some("pointer"),
                    eis::device::DeviceType::Virtual,
                    DeviceCapability::PointerAbsolute | DeviceCapability::Button,
                    |d| {
                        d.device().region(
                            monitor.x as u32,
                            monitor.y as u32,
                            monitor.w,
                            monitor.h,
                            1.0,
                        )
                    },
                )
                .resumed();
            }
            let _ = ctx.flush();
        }
    }

    #[test]
    fn with_no_monitor_it_waits_with_the_session_open_and_goes_on_once_one_is_there() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (on, monitor_on) = mpsc::channel();
        let monitor = r(0, 0, 1920, 1080);
        let desktop = thread::spawn(move || desktop(theirs, monitor_on, monitor));
        let (events, got) = mpsc::channel();
        let status = Arc::new(Status::new());
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Wake::new().unwrap());
        let reading = {
            let (status, stop, wake) = (status.clone(), stop.clone(), wake.clone());
            thread::spawn(move || {
                let ctx = ei::Context::new(ours).unwrap();
                let resp = reis::handshake::ei_handshake_blocking(
                    &ctx,
                    crate::APP,
                    ei::handshake::ContextType::Sender,
                )
                .unwrap();
                let mut reader = Reader {
                    closed: Box::new(|| None),
                    conv: EiEventConverter::new(&ctx, resp),
                    out: Out::new(ctx.clone(), wake),
                    ctx,
                    core: Arc::default(),
                    sequence: 0,
                    events,
                    status,
                    tell_at: Some(Instant::now() + Duration::from_millis(100)),
                    stop,
                };
                reader.run()
            })
        };
        // Told, and the session goes on.
        let deadline = Instant::now() + Duration::from_secs(10);
        while status.snapshot().error.is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(status.snapshot().error, NO_SCREEN);
        thread::sleep(Duration::from_millis(300));
        assert!(!reading.is_finished(), "it gave the session up");
        // The monitor comes on.
        let at = Instant::now();
        on.send(()).unwrap();
        match got.recv_timeout(Duration::from_secs(10)) {
            Ok(Event::Screen(s)) => assert_eq!(s, Screen::new(vec![monitor]).unwrap()),
            e => panic!("{e:?}"),
        }
        assert!(at.elapsed() < Duration::from_secs(2), "{:?}", at.elapsed());
        stop.store(true, Ordering::Release);
        wake.wake();
        assert_eq!(reading.join().unwrap(), None);
        desktop.join().unwrap();
    }
}
