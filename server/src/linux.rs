//! Linux server (GNOME on Wayland): input capture through the InputCapture
//! portal and libei.
//!
//! One portal session lasts as long as the server: it is opened (and GNOME
//! may ask for permission) before the server listens. While a client is
//! connected, pointer barriers lie on the configured edge of the desktop.
//! When the pointer pushes against one, the portal reports `Activated` and
//! from then on the compositor sends the local mouse and keyboard to the libei
//! socket instead of the desktop. Relative moves, buttons, wheel and keys go
//! through the same [`Engine`] as on Windows. When the virtual cursor crosses
//! back (or on Scroll Lock) the capture is released with the cursor put just
//! inside the edge it left by.
//!
//! The clipboard joins the same portal session when the portal grants it
//! (InputCapture version 2, GNOME 51 and later).
//!
//! Right after the input capture's session the server opens a RemoteDesktop
//! session (`remote_desktop`, one more dialog the first time) to put in the
//! press that starts a drop here of files dragged over from a client. The
//! release of that drag goes to the compositor, not to the capture: the
//! sink tells when its drag is over (`ServerSink::on_release`), and the
//! engine gets the release then.
//!
//! The capture thread sleeps in `poll` on the libei socket and on a [`Wake`]
//! that the portal's signals and the commands from other threads use, so it
//! does not wake up while nothing happens.

use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clip::portal::{PortalClipboard, Refresh};
use clip::{ClipError, Clipboard};
use proto::status::Status;
use proto::wake::Wake;
use proto::{
    BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, Msg, SUBPIXELS,
};
use reis::PendingRequestResult;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent, EiEventConverter};
use zbus::blocking::Connection;
use zbus::zvariant::OwnedObjectPath;

use crate::edge::Rect;
use crate::engine::{Engine, Out};
use crate::layout::{self, Root};
use crate::mac_logic::source_size;
use crate::portal::{self, Barrier, Portal, Signal};
use crate::{
    Capture, CaptureParams, Event, MotionOut, ServerConfig, ServerError, Side, SinkSlot, serve,
    start_time,
};

/// How long input that arrives before the portal's `Activated` waits for it.
const ACTIVATION_WAIT: Duration = Duration::from_millis(50);
/// Smooth scrolling (touchpads) in libei units per wheel notch.
const SCROLL_PER_NOTCH: f32 = 10.0;
const WHEEL_NOTCH: i32 = proto::WHEEL_DELTA;
const STATS_EVERY: Duration = Duration::from_secs(5);

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

/// Runs the server until a fatal error or a quit request. Blocks.
pub(crate) fn run(
    cfg: ServerConfig,
    watch: Arc<layout::Watch>,
    status: Arc<Status>,
) -> Result<(), ServerError> {
    start_time();
    let backend = Arc::new(Backend::open()?);
    let (listener, udp) = crate::held_ports(cfg.listen)?;
    log!("listening on {} (tcp+udp)", listener.local_addr()?);
    let (b1, b2) = (backend.clone(), backend);
    serve(
        listener,
        udp,
        &cfg,
        watch,
        status,
        move |p| b1.start_capture(p),
        move || b2.open_clipboard(),
    )
}

enum Cmd {
    Start(CaptureParams, SyncSender<Result<(), String>>),
    Stop(SyncSender<()>),
}

/// The capture thread's commands, with what wakes it for them.
#[derive(Clone)]
struct Cmds {
    tx: Sender<Cmd>,
    wake: Arc<Wake>,
}

impl Cmds {
    fn send(&self, c: Cmd) -> Result<(), ()> {
        self.tx.send(c).map_err(|_| ())?;
        self.wake.wake();
        Ok(())
    }
}

/// The portal session and the thread that reads its libei socket.
struct Backend {
    cmds: Option<Cmds>,
    thread: Option<JoinHandle<String>>,
    /// The connection and session the clipboard joins, when granted.
    clipboard: Option<(Connection, OwnedObjectPath)>,
    /// Reads the clipboard again when a capture starts.
    refresh: Arc<Mutex<Option<Refresh>>>,
}

impl Backend {
    fn open() -> Result<Backend, ServerError> {
        let token_file = portal::default_token_file();
        let portal =
            Portal::open(token_file.as_deref(), |m| log!("{m}")).map_err(ServerError::Capture)?;
        log!(
            "input capture portal version {}, clipboard access {}",
            portal.version(),
            if portal.clipboard_enabled() {
                "granted"
            } else {
                "not granted"
            }
        );
        let clipboard = portal
            .clipboard_enabled()
            .then(|| (portal.connection().clone(), portal.path()));
        let fd = portal.connect_to_eis().map_err(ServerError::Capture)?;
        // Nothing is captured until a client is connected.
        let _ = portal.disable();
        crate::remote_desktop::open();
        let refresh: Arc<Mutex<Option<Refresh>>> = Arc::default();
        let wake = portal.waker();
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let refreshed = refresh.clone();
        let woken = wake.clone();
        let thread = thread::Builder::new()
            .name("capture".into())
            .spawn(move || {
                proto::prio::raise_current_thread("capture");
                let connected = ei::Context::new(UnixStream::from(fd))
                    .map_err(|e| format!("libei: {e}"))
                    .and_then(|ctx| {
                        let resp = reis::handshake::ei_handshake_blocking(
                            &ctx,
                            "floe",
                            ei::handshake::ContextType::Receiver,
                        )
                        .map_err(|e| format!("libei handshake: {e}"))?;
                        Ok((ctx, resp))
                    });
                let (ctx, resp) = match connected {
                    Ok(c) => {
                        let _ = ready_tx.send(Ok(()));
                        c
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.clone()));
                        return e;
                    }
                };
                let conv = EiEventConverter::new(&ctx, resp);
                let mut c = Capturer::new(portal, ctx, conv, refreshed);
                let why = c.run(&rx, &woken);
                log!("input capture ended: {why}");
                why
            })?;
        match ready_rx.recv() {
            Ok(Ok(())) => log!("libei connected"),
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(ServerError::Capture(e));
            }
            Err(_) => {
                let _ = thread.join();
                return Err(ServerError::Capture(
                    "the input capture thread ended".into(),
                ));
            }
        }
        Ok(Backend {
            cmds: Some(Cmds { tx, wake }),
            thread: Some(thread),
            clipboard,
            refresh,
        })
    }

    /// Why the capture thread ended, once it has.
    fn failed(&mut self) -> Option<String> {
        if self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
            return None;
        }
        let why = self.thread.take().and_then(|t| t.join().ok());
        Some(why.unwrap_or_else(|| "the input capture thread ended".into()))
    }

    fn start_capture(&self, p: CaptureParams) -> Result<Box<dyn Capture>, ServerError> {
        let cmds = self.cmds.clone().expect("set until drop");
        let (tx, rx) = mpsc::sync_channel(1);
        cmds.send(Cmd::Start(p, tx))
            .map_err(|_| ServerError::Capture("the input capture thread ended".into()))?;
        match rx.recv() {
            Ok(Ok(())) => Ok(Box::new(LinuxCapture { cmds })),
            Ok(Err(e)) => Err(ServerError::Capture(e)),
            Err(_) => Err(ServerError::Capture(
                "the input capture thread ended".into(),
            )),
        }
    }

    fn open_clipboard(&self) -> Result<Box<dyn Clipboard + Send>, ClipError> {
        let Some((conn, path)) = &self.clipboard else {
            return Err(ClipError::Portal(
                "the input capture session has no clipboard access".into(),
            ));
        };
        let cb = PortalClipboard::attach(conn.clone(), path.clone())?;
        *self.refresh.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb.refresher());
        Ok(Box::new(cb))
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        // The capture thread stops once it sees the commands end.
        if let Some(c) = self.cmds.take() {
            let wake = c.wake.clone();
            drop(c);
            wake.wake();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct LinuxCapture {
    cmds: Cmds,
}

impl Capture for LinuxCapture {
    fn stop(self: Box<Self>) {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.cmds.send(Cmd::Stop(tx)).is_ok() {
            let _ = rx.recv();
        }
    }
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

/// The buttons whose bits are set in `buttons` (bit `n`: button `n`).
fn held(buttons: u32) -> impl Iterator<Item = u8> {
    (0..u32::BITS as u8).filter(move |b| buttons & (1u32 << b) != 0)
}

/// Turns fractional libei amounts into whole units, keeping the remainder.
#[derive(Debug, Default, Clone, Copy)]
struct Accum {
    x: f32,
    y: f32,
}

impl Accum {
    /// Adds (dx, dy) scaled by `per_unit` and takes out the whole units.
    fn take(&mut self, dx: f32, dy: f32, per_unit: f32) -> (i32, i32) {
        self.x += dx / per_unit;
        self.y += dy / per_unit;
        let (ix, iy) = (self.x.trunc(), self.y.trunc());
        self.x -= ix;
        self.y -= iy;
        (ix as i32, iy as i32)
    }
}

/// libei scroll (positive = down/right, 120 per notch) to the protocol's
/// wheel (positive dy = up, positive dx = right).
fn proto_wheel(discrete_dx: i32, discrete_dy: i32) -> (i32, i32) {
    (discrete_dx, discrete_dy.saturating_neg())
}

/// The client connected now and what the capture keeps for it.
struct Active {
    engine: Engine,
    motion: MotionOut,
    events: Sender<Event>,
    /// The clients next to the server, and the monitors (zones) as the
    /// portal gave them when the barriers were placed.
    roots: Vec<Root>,
    zones: Vec<Rect>,
    barriers: Vec<Barrier>,
    /// The capture the portal reported last, while the engine is remote.
    activation: Option<u32>,
    moves: Accum,
    scroll: Accum,
    /// The current libei frame had a discrete scroll; its smooth scroll is
    /// the same wheel turn and is dropped.
    frame_discrete: bool,
    frame_scroll: (f32, f32),
    /// Where a file drag that comes over from a client is dropped.
    sink: SinkSlot,
    /// Bit `n`: button `n` holds a drag of the sink, whose release the
    /// capture does not see.
    sink_buttons: u32,
}

#[derive(Default)]
struct Stats {
    moves: u64,
    keys: u64,
    buttons: u64,
    early: u64,
}

impl Stats {
    fn is_empty(&self) -> bool {
        (self.moves | self.keys | self.buttons | self.early) == 0
    }
}

struct Capturer {
    portal: Portal,
    ctx: ei::Context,
    conv: EiEventConverter,
    active: Option<Active>,
    out: Vec<Out>,
    stats: Stats,
    stats_at: Instant,
    /// The portal lets the session read the clipboard only while it
    /// captures, so a change made before is read again on entering.
    refresh: Arc<Mutex<Option<Refresh>>>,
    /// How the sink's drags ended (see `ServerSink::on_release`), and
    /// where the sink tells it.
    released: Receiver<bool>,
    released_tx: Sender<bool>,
}

impl Capturer {
    fn new(
        portal: Portal,
        ctx: ei::Context,
        conv: EiEventConverter,
        refresh: Arc<Mutex<Option<Refresh>>>,
    ) -> Capturer {
        let (released_tx, released) = mpsc::channel();
        Capturer {
            portal,
            ctx,
            conv,
            refresh,
            released,
            released_tx,
            active: None,
            out: Vec::new(),
            stats: Stats::default(),
            stats_at: Instant::now(),
        }
    }

    /// Runs until the commands end or the portal or libei fails; returns why.
    /// Sleeps on the libei socket and `wake`, which the portal's signals
    /// and the commands wake.
    fn run(&mut self, cmds: &Receiver<Cmd>, wake: &Wake) -> String {
        loop {
            loop {
                match cmds.try_recv() {
                    Ok(Cmd::Start(p, reply)) => {
                        let r = self.start(p);
                        let _ = reply.send(r);
                    }
                    Ok(Cmd::Stop(reply)) => {
                        self.stop();
                        let _ = reply.send(());
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.stop();
                        return "stopped".into();
                    }
                }
            }
            if let Err(why) = self.signals(Duration::ZERO) {
                self.stop();
                return why;
            }
            while let Ok(dropped) = self.released.try_recv() {
                self.sink_released(dropped);
            }
            if self.stats.is_empty() {
                // The window of the next statistics starts with their first input.
                self.stats_at = Instant::now();
            }
            if let Err(why) = self.read_ei() {
                self.stop();
                return why;
            }
            // The newest position goes out once the input read so far is handled.
            if let Some(a) = &mut self.active {
                a.motion.flush();
            }
            self.log_stats();
            let timeout = (!self.stats.is_empty() && proto::status::verbose())
                .then(|| STATS_EVERY.saturating_sub(self.stats_at.elapsed()));
            if let Err(e) = wake.wait(self.ctx.as_fd(), timeout) {
                self.stop();
                return format!("libei poll: {e}");
            }
        }
    }

    fn start(&mut self, p: CaptureParams) -> Result<(), String> {
        self.stop();
        let roots = p.engine.roots();
        let mut motion = p.motion;
        // This loop reads the input itself: positions go out from here.
        motion.set_direct();
        if let Some(sink) = crate::lock(&p.sink).clone() {
            let tx = self.released_tx.clone();
            let wake = self.portal.waker();
            sink.on_release(Box::new(move |dropped| {
                let _ = tx.send(dropped);
                wake.wake();
            }));
        }
        let mut a = Active {
            engine: p.engine,
            motion,
            events: p.events,
            sink: p.sink,
            sink_buttons: 0,
            roots,
            zones: Vec::new(),
            barriers: Vec::new(),
            activation: None,
            moves: Accum::default(),
            scroll: Accum::default(),
            frame_discrete: false,
            frame_scroll: (0.0, 0.0),
        };
        (a.zones, a.barriers) = self.place_barriers(&a.roots)?;
        log!("input capture started");
        self.active = Some(a);
        Ok(())
    }

    /// Puts barriers on the desktop edges the clients in `roots` are next to
    /// and enables the capture. Returns the zones and the barriers placed.
    fn place_barriers(&mut self, roots: &[Root]) -> Result<(Vec<Rect>, Vec<Barrier>), String> {
        let (zones, zone_set) = self.portal.zones()?;
        let mut sides: Vec<Side> = roots.iter().map(|r| r.side).collect();
        sides.dedup();
        let mut barriers: Vec<Barrier> = Vec::new();
        for side in sides {
            for mut b in portal::barriers_for(side, &zones) {
                if barriers.iter().any(|o| o.position == b.position) {
                    continue;
                }
                b.id = barriers.len() as u32 + 1;
                barriers.push(b);
            }
        }
        if barriers.is_empty() {
            return Err(format!("no monitor edge next to a client ({zones:?})"));
        }
        let failed = self.portal.set_barriers(&barriers, zone_set)?;
        barriers.retain(|b| !failed.contains(&b.id));
        if barriers.is_empty() {
            return Err(format!("the portal refused every barrier ({failed:?})"));
        }
        for z in &zones {
            log!(
                "monitor ({}, {}) {}x{}",
                z.left,
                z.top,
                z.width(),
                z.height()
            );
        }
        for b in &barriers {
            log!("barrier {} at {:?}", b.id, b.position);
        }
        if !failed.is_empty() {
            log!("the portal refused barriers {failed:?}");
        }
        self.portal.enable()?;
        Ok((zones, barriers))
    }

    /// Leaves remote mode, if in it, and disables the capture.
    fn stop(&mut self) {
        let Some(a) = &mut self.active else {
            return;
        };
        let was_remote = a.engine.is_remote();
        a.engine.release(&mut self.out);
        self.flush();
        if let Some(a) = &self.active
            && let Some(sink) = crate::lock(&a.sink).clone()
        {
            sink.stop();
        }
        if let Err(e) = self.portal.disable() {
            log!("disabling the input capture: {e}");
        }
        self.active = None;
        if was_remote {
            log!("input capture stopped while remote, local input released");
        } else {
            log!("input capture stopped");
        }
    }

    /// Handles the portal's signals, waiting at most `wait` for the first one.
    fn signals(&mut self, mut wait: Duration) -> Result<(), String> {
        while let Some(s) = self.portal.next_signal(wait)? {
            wait = Duration::ZERO;
            self.signal(s)?;
        }
        Ok(())
    }

    fn signal(&mut self, s: Signal) -> Result<(), String> {
        let Some(a) = &mut self.active else {
            if let Signal::Activated { id, .. } = s {
                // No client: give the pointer back at once.
                let _ = self.portal.release(id, None);
            }
            if s == Signal::Closed {
                return Err("the portal closed the input capture session".into());
            }
            return Ok(());
        };
        match s {
            Signal::Activated {
                id,
                cursor,
                barrier,
            } => {
                let b = barrier
                    .and_then(|n| a.barriers.iter().find(|b| b.id == n))
                    .or(a.barriers.first())
                    .copied();
                let Some(b) = b else {
                    let _ = self.portal.release(id, None);
                    return Ok(());
                };
                let (x, y) = cursor.map_or_else(
                    || {
                        let p = b.position;
                        ((p.0 + p.2) / 2, (p.1 + p.3) / 2)
                    },
                    |(x, y)| (x.round() as i32, y.round() as i32),
                );
                a.moves = Accum::default();
                a.scroll = Accum::default();
                if a.engine.is_remote() {
                    a.activation = id;
                    return Ok(());
                }
                // Onto the edge of the barrier's monitor, where the probe
                // looks for a border with a client next to it.
                let z = b.zone;
                let pt = (x.clamp(z.left, z.right - 1), y.clamp(z.top, z.bottom - 1));
                let desk = a.zones.iter().fold(z, |d, m| Rect {
                    left: d.left.min(m.left),
                    top: d.top.min(m.top),
                    right: d.right.max(m.right),
                    bottom: d.bottom.max(m.bottom),
                });
                let hits = layout::probe(&a.roots, pt, desk, &a.zones, || Some(z));
                let entered = a.engine.on_local_move(&hits, &mut self.out);
                if entered {
                    a.activation = id;
                    self.flush();
                } else {
                    self.out.clear();
                    let _ = self.portal.release(id, None);
                }
            }
            Signal::Deactivated { id } => {
                if a.engine.is_remote() && (id.is_none() || id == a.activation) {
                    // The compositor ended the capture on its own.
                    a.activation = None;
                    log!("the compositor ended the capture");
                    a.engine.release(&mut self.out);
                    self.flush();
                }
            }
            Signal::Disabled | Signal::ZonesChanged => {
                log!("{s:?}: placing the barriers again");
                let roots = a.roots.clone();
                if a.engine.is_remote() {
                    a.engine.release(&mut self.out);
                    self.flush();
                }
                let (zones, barriers) = self.place_barriers(&roots)?;
                if let Some(a) = &mut self.active {
                    a.zones = zones;
                    a.barriers = barriers;
                }
            }
            Signal::Closed => return Err("the portal closed the input capture session".into()),
        }
        Ok(())
    }

    /// The sink's drag is over (see `ServerSink::on_release`): its
    /// buttons went up where the capture does not see them. Called off
    /// first when it did not drop.
    fn sink_released(&mut self, dropped: bool) {
        let Some(a) = &mut self.active else {
            return;
        };
        let buttons = std::mem::take(&mut a.sink_buttons);
        if buttons == 0 {
            return;
        }
        let sink = crate::lock(&a.sink).clone();
        if !dropped && let Some(sink) = &sink {
            sink.escape();
        }
        for button in held(buttons) {
            if a.engine.is_remote() {
                // The cursor left: the sink only lets go of the press.
                if let Some(sink) = &sink {
                    sink.up(button);
                }
            } else {
                a.engine.on_button(button, false, &mut self.out);
            }
        }
        self.flush();
    }

    /// Carries out queued outputs.
    fn flush(&mut self) {
        let Some(a) = &mut self.active else {
            self.out.clear();
            return;
        };
        let mut unsunk = false;
        for out in self.out.drain(..) {
            if !matches!(out, Out::Motion(..)) {
                // Motion so far goes out before what follows it.
                a.motion.flush();
            }
            match out {
                Out::Send(msg) => {
                    let _ = a.events.send(Event::Send(msg));
                }
                Out::Motion(x, y, frac) => a.motion.send(x, y, frac),
                Out::Target(id) => {
                    let _ = a.events.send(Event::Target(id));
                    a.motion.select(id);
                }
                Out::Entered { client, server } => {
                    let _ = a.events.send(Event::Send(Msg::Enter {
                        x: client.0,
                        y: client.1,
                    }));
                    log!(
                        "enter: server ({}, {}) -> client ({}, {})",
                        server.0,
                        server.1,
                        client.0,
                        client.1
                    );
                    if let Some((w, h)) = source_size(&a.zones, server) {
                        a.engine.set_source_size(w, h);
                    }
                    if let Some(r) = &*self.refresh.lock().unwrap_or_else(|e| e.into_inner()) {
                        r.refresh();
                    }
                    // A drop the sink still holds would land on the server
                    // wherever the cursor is when its files come.
                    if let Some(sink) = crate::lock(&a.sink).clone() {
                        sink.leave();
                    }
                }
                Out::Left { reason, warp } => {
                    let _ = a.events.send(Event::Send(Msg::Leave));
                    log!(
                        "leave ({reason:?}): server cursor at ({}, {})",
                        warp.0,
                        warp.1
                    );
                    // After Deactivated the activation is gone already.
                    if let Some(id) = a.activation.take()
                        && let Err(e) = self
                            .portal
                            .release(Some(id), Some((f64::from(warp.0), f64::from(warp.1))))
                    {
                        log!("releasing the capture: {e}");
                    }
                }
                Out::SinkStart { id, names, buttons } => {
                    // The compositor counts these down (their presses came
                    // while captured): KWin keeps the pointer where it was
                    // until they go up, and the sink's press lands on its
                    // drag surface only after. GNOME ignores a release of
                    // a button this session never pressed.
                    for button in held(buttons) {
                        let _ = crate::remote_desktop::button(button, false);
                    }
                    a.sink_buttons |= buttons;
                    match crate::lock(&a.sink).clone() {
                        Some(sink) => sink.start(id, names, buttons),
                        None => unsunk = true,
                    }
                }
                Out::SinkUp(button) => {
                    // Let go of here already: the cursor went over to a
                    // client with it held.
                    a.sink_buttons &= !(1u32 << button);
                    if let Some(sink) = crate::lock(&a.sink).clone() {
                        sink.up(button);
                    }
                }
            }
        }
        if unsunk {
            // Nothing drops here: the buttons count as up at once.
            self.sink_released(false);
        }
    }

    fn read_ei(&mut self) -> Result<(), String> {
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
        while let Some(ev) = self.conv.next_event() {
            self.ei_event(ev)?;
        }
        let _ = self.ctx.flush();
        Ok(())
    }

    /// Input that comes before the portal's `Activated` was seen waits a
    /// little for it, so the first moves of a capture are not lost.
    fn await_activation(&mut self) -> Result<(), String> {
        let waiting = self.active.as_ref().is_some_and(|a| !a.engine.is_remote());
        if !waiting {
            return Ok(());
        }
        self.stats.early += 1;
        let deadline = Instant::now() + ACTIVATION_WAIT;
        while self.active.as_ref().is_some_and(|a| !a.engine.is_remote()) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match self.portal.next_signal(left)? {
                Some(s) => self.signal(s)?,
                None => break,
            }
        }
        Ok(())
    }

    fn ei_event(&mut self, ev: EiEvent) -> Result<(), String> {
        let input = matches!(
            ev,
            EiEvent::PointerMotion(_)
                | EiEvent::Button(_)
                | EiEvent::ScrollDelta(_)
                | EiEvent::ScrollDiscrete(_)
                | EiEvent::KeyboardKey(_)
        );
        if input {
            self.await_activation()?;
        }
        match ev {
            EiEvent::SeatAdded(s) => {
                s.seat.bind_capabilities(
                    DeviceCapability::Pointer
                        | DeviceCapability::PointerAbsolute
                        | DeviceCapability::Button
                        | DeviceCapability::Scroll
                        | DeviceCapability::Keyboard,
                );
            }
            EiEvent::DeviceAdded(d) => {
                let dev = &d.device;
                let caps: Vec<&str> = [
                    (DeviceCapability::Pointer, "pointer"),
                    (DeviceCapability::PointerAbsolute, "absolute"),
                    (DeviceCapability::Button, "button"),
                    (DeviceCapability::Scroll, "scroll"),
                    (DeviceCapability::Keyboard, "keyboard"),
                ]
                .into_iter()
                .filter(|(c, _)| dev.has_capability(*c))
                .map(|(_, n)| n)
                .collect();
                log!(
                    "libei device \"{}\" [{}]",
                    dev.name().unwrap_or("?"),
                    caps.join(" ")
                );
            }
            EiEvent::Disconnected(d) => {
                return Err(format!(
                    "libei disconnected: {:?}{}",
                    d.reason,
                    d.explanation.map(|e| format!(" ({e})")).unwrap_or_default()
                ));
            }
            EiEvent::PointerMotion(m) => {
                if let Some(a) = &mut self.active {
                    let (dx, dy) = a.moves.take(m.dx, m.dy, 1.0 / SUBPIXELS as f32);
                    if dx != 0 || dy != 0 {
                        self.stats.moves += 1;
                        a.engine.on_fine_motion(dx, dy, &mut self.out);
                    }
                }
            }
            EiEvent::Button(b) => {
                if let Some(a) = &mut self.active
                    && let Some(button) = proto_button(b.button)
                {
                    self.stats.buttons += 1;
                    let down = b.state == ei::button::ButtonState::Press;
                    a.engine.on_button(button, down, &mut self.out);
                }
            }
            EiEvent::ScrollDiscrete(s) => {
                if let Some(a) = &mut self.active {
                    a.frame_discrete = true;
                    let (dx, dy) = proto_wheel(s.discrete_dx, s.discrete_dy);
                    a.engine.on_wheel(dx, dy, &mut self.out);
                }
            }
            EiEvent::ScrollDelta(s) => {
                if let Some(a) = &mut self.active {
                    a.frame_scroll.0 += s.dx;
                    a.frame_scroll.1 += s.dy;
                }
            }
            EiEvent::Frame(_) => {
                if let Some(a) = &mut self.active {
                    let (sx, sy) = std::mem::take(&mut a.frame_scroll);
                    if !std::mem::take(&mut a.frame_discrete) && (sx != 0.0 || sy != 0.0) {
                        let notch = SCROLL_PER_NOTCH / WHEEL_NOTCH as f32;
                        let (dx, dy) = a.scroll.take(sx, sy, notch);
                        let (dx, dy) = proto_wheel(dx, dy);
                        if dx != 0 || dy != 0 {
                            a.engine.on_wheel(dx, dy, &mut self.out);
                        }
                    }
                }
            }
            EiEvent::KeyboardKey(k) => {
                if let Some(a) = &mut self.active {
                    self.stats.keys += 1;
                    let down = k.state == ei::keyboard::KeyState::Press;
                    // libei keys are evdev codes, which `Msg::Key` carries as is.
                    a.engine.on_evdev_key(k.key, down, &mut self.out);
                }
            }
            _ => {}
        }
        self.flush();
        Ok(())
    }

    fn log_stats(&mut self) {
        if self.stats_at.elapsed() < STATS_EVERY {
            return;
        }
        let s = std::mem::take(&mut self.stats);
        if (s.moves | s.keys | s.buttons) != 0 && proto::status::verbose() {
            log!(
                "captured: {} moves, {} keys, {} buttons, {} before activation",
                s.moves,
                s.keys,
                s.buttons,
                s.early
            );
        }
        self.stats_at = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn held_buttons_are_read_off_their_bits() {
        assert_eq!(held(0).count(), 0);
        let b: Vec<u8> = held((1 << BUTTON_LEFT) | (1 << BUTTON_FORWARD)).collect();
        assert_eq!(b, [BUTTON_LEFT, BUTTON_FORWARD]);
        assert_eq!(held(1 << 31).collect::<Vec<_>>(), [31]);
    }

    #[test]
    fn wheel_down_in_libei_is_negative_in_the_protocol() {
        assert_eq!(proto_wheel(0, 120), (0, -120));
        assert_eq!(proto_wheel(-120, -240), (-120, 240));
    }

    #[test]
    fn fractions_add_up_to_whole_units() {
        let mut a = Accum::default();
        assert_eq!(a.take(0.4, -0.4, 1.0), (0, 0));
        assert_eq!(a.take(0.4, -0.4, 1.0), (0, 0));
        assert_eq!(a.take(0.4, -0.4, 1.0), (1, -1));
        assert_eq!(a.take(2.5, 0.0, 1.0), (2, 0));
        // 10 smooth units are one notch of 120.
        let mut s = Accum::default();
        let per = SCROLL_PER_NOTCH / WHEEL_NOTCH as f32;
        assert_eq!(s.take(0.0, 10.0, per), (0, 120));
        assert_eq!(s.take(0.0, -5.0, per), (0, -60));
    }
}
