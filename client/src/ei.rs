//! The injector: a libei sender on the socket the RemoteDesktop portal hands
//! out, on two threads of its own.
//!
//! The `inject` thread blocks on the commands and injects each batch as soon
//! as it arrives; the motion thread injects motion itself (see
//! `DirectMotion`). The `libei` thread sleeps in `poll` on the libei socket and
//! on the portal session's [`Wake`], so pings, device changes and the end of
//! the session are seen as they come. They share the devices and the screen
//! under a lock. Neither wakes up while nothing happens.

use std::collections::BTreeSet;
use std::os::fd::AsFd;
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

use crate::ClientError;
use crate::cliplink::ClipLink;
use crate::inject::{
    Cmd, CmdReceiver, Ignored, InputCost, MoveNow, Op, Pos, Rect, Screen, Shared, State,
    cmd_channel, coalesce,
};
use crate::portal;
use crate::session::{Event, InjectorHandle};

/// Longest wait for libei to offer an absolute pointer after the session starts.
const DEVICE_WAIT: Duration = Duration::from_secs(10);
const STATS_EVERY: Duration = Duration::from_secs(1);
/// How much later one more absolute move and frame before the newest of a
/// burst makes the newest (see [`crate::inject::STROKE_BUDGET`]). The
/// requests are only written, so it is not measured as it goes: taken as for
/// an X server, not measured on a compositor.
const MOVE_COST: InputCost = InputCost::new(Duration::from_micros(50));

fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Opens the portal session (which may wait for the user) and starts the
/// injector threads. The first screen layout arrives as [`Event::Screen`].
/// The returned thread ends when every command sender is dropped, after
/// applying what was queued, and once the `libei` thread has ended. Each
/// absolute move it injects is counted in `status`.
pub(crate) fn start(
    events: Sender<Event>,
    status: Arc<Status>,
) -> Result<(InjectorHandle, JoinHandle<()>), ClientError> {
    let token_file = portal::default_token_file();
    let (session, fd) =
        portal::open(token_file.as_deref(), |m| log(m)).map_err(ClientError::Injector)?;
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
            let stop = Arc::new(AtomicBool::new(false));
            let wake = session.waker();
            let (conn_tx, conn_rx) = mpsc::sync_channel(1);
            let (ei_ctx, ei_events, ei_core, ei_stop, ei_wake) = (
                ctx.clone(),
                events.clone(),
                core.clone(),
                stop.clone(),
                wake.clone(),
            );
            // The event converter stays on the thread that makes it.
            let reading = thread::Builder::new().name("libei".into()).spawn(move || {
                proto::prio::raise_current_thread("libei");
                let conv = EiEventConverter::new(&ei_ctx, resp);
                let _ = conn_tx.send(conv.connection().clone());
                let mut reader = Reader {
                    session,
                    ctx: ei_ctx,
                    conv,
                    core: ei_core,
                    sequence: 0,
                    events: ei_events,
                    started: Instant::now(),
                    stop: ei_stop,
                    wake: ei_wake,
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
                ctx,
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
    ctx: ei::Context,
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

/// The `libei` thread: reads the libei socket and watches the portal session.
struct Reader {
    session: portal::Session,
    ctx: ei::Context,
    conv: EiEventConverter,
    core: Arc<Mutex<Core>>,
    sequence: u32,
    events: Sender<Event>,
    started: Instant,
    /// Set by the `inject` thread, with a wake, when it ends.
    stop: Arc<AtomicBool>,
    wake: Arc<Wake>,
}

fn now_us() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1_000
}

impl Reader {
    /// Runs until the `inject` thread ends (`None`) or libei or the portal
    /// session cannot go on (`Some(why)`).
    fn run(&mut self) -> Option<String> {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return None;
            }
            if let Some(why) = self.session.closed() {
                return Some(why);
            }
            if let Err(why) = self.read_ei() {
                return Some(why);
            }
            let timeout = if lock(&self.core).state.is_none() {
                let left = DEVICE_WAIT.saturating_sub(self.started.elapsed());
                if left.is_zero() {
                    return Some("libei offered no absolute pointer with a region".into());
                }
                Some(left)
            } else {
                None
            };
            if let Err(e) = self.wake.wait(self.ctx.as_fd(), timeout) {
                return Some(format!("libei poll: {e}"));
            }
        }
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
        drop(core);
        let _ = self.ctx.flush();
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

    /// Sends `self.ops` to the devices that take them, a frame on each
    /// device used, and flushes (one write to the socket). Moves one after
    /// the other (a path) go in a frame each.
    fn send_ops(&mut self, core: &mut Core) {
        let ops = &self.ops;
        let touched = &mut self.touched;
        touched.clear();
        // A move is in the frame being filled; some frame was ended.
        let (mut moved, mut framed) = (false, false);
        for op in ops.iter() {
            let Some(i) = pick(&core.infos, op) else {
                if core.unroutable.insert(op_kind(op)) {
                    log(format!("no resumed {} device, dropping input", op_kind(op)));
                }
                continue;
            };
            let is_move = matches!(op, Op::MoveTo { .. });
            if is_move && moved {
                end_frame(&self.conn, core, touched);
                framed = true;
            }
            let dev = &core.devices[i].dev;
            let sent = match *op {
                Op::MoveTo { x, y } => {
                    self.moves += 1;
                    self.status.count_motion();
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
            if sent.is_some() {
                moved |= is_move;
                if !touched.contains(&i) {
                    touched.push(i);
                }
            }
        }
        if touched.is_empty() && !framed {
            return;
        }
        end_frame(&self.conn, core, touched);
        let _ = self.ctx.flush();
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
}
