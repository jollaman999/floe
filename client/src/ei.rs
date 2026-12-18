//! The injector: a libei sender on the socket the RemoteDesktop portal hands
//! out, on a thread of its own.
//!
//! The thread waits for commands with a short timeout and reads the libei
//! socket in between, so pings, device pauses and region changes are seen
//! within `EI_POLL` while commands are injected as soon as they arrive.

use std::collections::BTreeSet;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use proto::status::Status;

use reis::PendingRequestResult;
use reis::ei;
use reis::enumflags2::BitFlags;
use reis::event::{DeviceCapability, EiEvent, EiEventConverter};

use crate::ClientError;
use crate::cliplink::ClipLink;
use crate::inject::{Cmd, Ignored, Op, Rect, Screen, State, coalesce};
use crate::portal;
use crate::session::{Event, InjectorHandle};

const EI_POLL: Duration = Duration::from_millis(10);
/// Longest wait for libei to offer an absolute pointer after the session starts.
const DEVICE_WAIT: Duration = Duration::from_secs(10);
const STATS_EVERY: Duration = Duration::from_secs(1);

fn log(msg: impl AsRef<str>) {
    eprintln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Opens the portal session (which may wait for the user) and starts the
/// injector thread. The first screen layout arrives as [`Event::Screen`].
/// The thread ends when every command sender is dropped, after applying what
/// was queued. Each absolute move it injects is counted in `status`.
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
    let (tx, rx) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("inject".into())
        .spawn(move || {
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
                    "not granted"
                }
            ));
            let conv = EiEventConverter::new(&ctx, resp);
            let mut inj = Injector {
                session,
                ctx,
                conv,
                devices: Vec::new(),
                sequence: 0,
                state: None,
                events,
                started: Instant::now(),
                unroutable: BTreeSet::new(),
                moves: 0,
                status,
                coalesced: 0,
                stats_at: Instant::now(),
                ignored_logged: Ignored::default(),
            };
            let why = inj.run(&rx);
            let _ = inj.events.send(Event::InjectorFailed(why));
        })?;
    Ok((InjectorHandle { cmds: tx, clip }, thread))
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

struct Injector {
    session: portal::Session,
    ctx: ei::Context,
    conv: EiEventConverter,
    devices: Vec<Device>,
    sequence: u32,
    /// `None` until libei offers an absolute pointer with regions.
    state: Option<State>,
    events: Sender<Event>,
    started: Instant,
    /// Operation kinds already logged as having no device.
    unroutable: BTreeSet<&'static str>,
    moves: u64,
    status: Arc<Status>,
    coalesced: u64,
    stats_at: Instant,
    ignored_logged: Ignored,
}

fn now_us() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1_000
}

impl Injector {
    /// Runs until the injector cannot go on; returns why.
    fn run(&mut self, rx: &Receiver<Cmd>) -> String {
        let bind = DeviceCapability::PointerAbsolute
            | DeviceCapability::Button
            | DeviceCapability::Scroll
            | DeviceCapability::Keyboard;
        let mut batch = Vec::new();
        loop {
            match rx.recv_timeout(EI_POLL) {
                Ok(c) => {
                    batch.push(c);
                    batch.extend(rx.try_iter());
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return "stopped".into(),
            }
            if let Some(why) = self.session.closed() {
                return why;
            }
            if let Err(why) = self.read_ei(bind) {
                return why;
            }
            if self.state.is_none() && self.started.elapsed() > DEVICE_WAIT {
                return "libei offered no absolute pointer with a region".into();
            }
            if !batch.is_empty() {
                self.apply(&mut batch);
                batch.clear();
            }
            self.log_stats();
        }
    }

    fn read_ei(&mut self, bind: BitFlags<DeviceCapability>) -> Result<(), String> {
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
        let mut changed = false;
        while let Some(ev) = self.conv.next_event() {
            match ev {
                EiEvent::SeatAdded(s) => {
                    s.seat.bind_capabilities(bind);
                }
                EiEvent::DeviceAdded(d) => {
                    let dev = Device::new(d.device);
                    log(format!("device added: {}", dev.describe()));
                    changed |= dev.info.abs;
                    self.devices.push(dev);
                }
                EiEvent::DeviceRemoved(d) => {
                    if let Some(i) = self.devices.iter().position(|x| x.dev == d.device) {
                        let dev = self.devices.remove(i);
                        log(format!("device removed: {}", dev.describe()));
                        changed |= dev.info.abs;
                    }
                }
                EiEvent::DeviceResumed(d) => {
                    if let Some(dev) = self.devices.iter_mut().find(|x| x.dev == d.device) {
                        dev.info.resumed = true;
                        dev.dev
                            .device()
                            .start_emulating(self.conv.connection().serial(), self.sequence);
                        self.sequence = self.sequence.wrapping_add(1);
                    }
                }
                EiEvent::DevicePaused(d) => {
                    if let Some(dev) = self.devices.iter_mut().find(|x| x.dev == d.device) {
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
        if changed {
            self.update_screen();
        }
        let _ = self.ctx.flush();
        Ok(())
    }

    fn update_screen(&mut self) {
        let regions: Vec<Rect> = self
            .devices
            .iter()
            .filter(|d| d.info.abs)
            .flat_map(|d| d.info.regions.iter().copied())
            .collect();
        let scale_pct = self
            .devices
            .iter()
            .filter(|d| d.info.abs)
            .map(|d| d.info.scale_pct)
            .max()
            .filter(|&p| p > 0)
            .unwrap_or(100);
        let Some(screen) = Screen::new(regions).map(|s| s.with_scale_pct(scale_pct)) else {
            if self.state.is_some() {
                log("no absolute pointer region left");
            }
            return;
        };
        match &mut self.state {
            Some(st) if *st.screen() == screen => return,
            Some(st) => st.set_screen(screen.clone()),
            None => self.state = Some(State::new(screen.clone())),
        }
        log(format!("absolute pointer area {screen}"));
        let _ = self.events.send(Event::Screen(screen));
    }

    fn apply(&mut self, batch: &mut Vec<Cmd>) {
        let Some(state) = &mut self.state else {
            return;
        };
        self.coalesced += coalesce(batch) as u64;
        let mut ops = Vec::new();
        let was = state.entered();
        for c in batch.iter() {
            state.handle(*c, &mut ops);
        }
        if was && !state.entered() && state.ignored != self.ignored_logged {
            log(format!("ignored so far: {:?}", state.ignored));
            self.ignored_logged = state.ignored;
        }
        let infos: Vec<DevInfo> = self.devices.iter().map(|d| d.info.clone()).collect();
        let mut touched = BTreeSet::new();
        for op in &ops {
            let Some(i) = pick(&infos, op) else {
                if self.unroutable.insert(op_kind(op)) {
                    log(format!("no resumed {} device, dropping input", op_kind(op)));
                }
                continue;
            };
            let dev = &self.devices[i].dev;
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
                touched.insert(i);
            }
        }
        if touched.is_empty() {
            return;
        }
        let (serial, t) = (self.conv.connection().serial(), now_us());
        for i in touched {
            self.devices[i].dev.device().frame(serial, t);
        }
        let _ = self.ctx.flush();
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
