//! File drag source in a Wayland session: transparent drop target strips
//! along the borders that lead to clients, taking `wl_data_device` drags.
//!
//! Where the compositor has the layer shell (KDE Plasma, wlroots) each border
//! gets an overlay layer surface `STRIP` pixels thick. Elsewhere (GNOME) a
//! client cannot place a window, so one transparent maximized toplevel holds
//! the strips in its input region along its own borders: those are the work
//! area's, so a strip lies next to the dock or the top bar rather than on the
//! screen edge behind them (a drag reaches it on the way to the edge, see
//! `LEAVE_GRACE`).
//!
//! When a drag that offers `text/uri-list` enters a strip, the list is read
//! (`receive`, before any drop and also while the input capture holds the
//! pointer) and its local paths go to the hub. A drop on a strip is never
//! taken: the offer is destroyed unfinished, so the drag source gets
//! `cancelled`. After the drag crossed to a client the strip declines it.
//! The compositor still holds that drag when the cursor comes back (the
//! button-up went to the client), so [`DragSource::end_drag`] makes the
//! surfaces take input everywhere for a while: the stale drag stays on Floe
//! and the next button-up ends it declined instead of dropping the files on
//! whatever is under the cursor. They shrink back as soon as that drag ends
//! or the plain pointer (no drag) shows up on them. KWin gives them no
//! button-up for it, so on the layer shell `drag_escape` ends it with Escape.

use std::fs::File;
use std::io::Read;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec};
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer, wl_output,
    wl_pointer, wl_region, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::Side;
use crate::drag::{DragSource, Edge, OnFiles};
use crate::drag_escape::DragEscape;
use crate::drag_x11::{STRIP, parse_uri_list};

const URI_LIST: &str = "text/uri-list";
/// Longest wait on the Wayland connection before commands are looked at.
const POLL: Duration = Duration::from_millis(20);
/// How long a drag that left a strip still counts as over it: on its way
/// to a screen edge behind the dock or a panel, it leaves the strip before
/// it reaches the edge where the capture starts.
const LEAVE_GRACE: Duration = Duration::from_millis(400);
/// Longest time the surfaces take input everywhere after `end_drag` while
/// no drag is over them.
const SWEEP_MAX: Duration = Duration::from_secs(30);
/// The longest `text/uri-list` read.
const LIST_MAX: u64 = 4 << 20;

/// What the hub asks of the source thread.
enum Cmd {
    Crossed,
    EndDrag,
}

/// The Wayland drag source; see the module comment.
pub(crate) struct WaylandSource {
    stop: Arc<AtomicBool>,
    cmds: Option<Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
}

impl WaylandSource {
    pub fn new() -> WaylandSource {
        WaylandSource {
            stop: Arc::new(AtomicBool::new(false)),
            cmds: None,
            thread: None,
        }
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.cmds {
            let _ = tx.send(cmd);
        }
    }
}

impl DragSource for WaylandSource {
    fn start(&mut self, edges: Vec<Edge>, on_files: OnFiles) -> Result<(), String> {
        self.stop();
        if edges.is_empty() {
            return Err("no screen border leads to a client".into());
        }
        let (conn, queue, st) = St::open(edges, on_files)?;
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        self.cmds = Some(tx);
        let thread = thread::Builder::new()
            .name("drag-wayland".into())
            .spawn(move || run(conn, queue, st, &stop, &rx))
            .map_err(|e| format!("cannot start the drag thread: {e}"))?;
        self.thread = Some(thread);
        Ok(())
    }

    fn crossed(&mut self) {
        self.send(Cmd::Crossed);
    }

    fn end_drag(&mut self) {
        self.send(Cmd::EndDrag);
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.cmds = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for WaylandSource {
    fn drop(&mut self) {
        self.stop();
    }
}

/// One drop target surface.
struct Strip {
    surface: wl_surface::WlSurface,
    /// The borders it covers: one for a layer surface, all for the
    /// toplevel.
    sides: Vec<Side>,
    layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    size: (i32, i32),
    configured: bool,
}

/// A drag over a strip.
struct Over {
    offer: wl_data_offer::WlDataOffer,
    serial: u32,
    /// Its paths went to the hub.
    reported: bool,
}

struct St {
    on_files: OnFiles,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    ddm: Option<wl_data_device_manager::WlDataDeviceManager>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    outputs: Vec<wl_output::WlOutput>,
    strips: Vec<Strip>,
    /// Mime types of the offers announced, by offer.
    offers: Vec<(wl_data_offer::WlDataOffer, Vec<String>)>,
    over: Option<Over>,
    /// A drag left a strip at this time, still counted as over it.
    left: Option<Instant>,
    /// From `crossed` until that drag ends here: declined everywhere.
    declining: bool,
    /// Since `end_drag`: the surfaces take input everywhere.
    sweeping: Option<Instant>,
    /// File lists read, from the reader threads: offer id and paths.
    lists_tx: Sender<(u32, Vec<PathBuf>)>,
    lists: Receiver<(u32, Vec<PathBuf>)>,
    errors: u32,
    /// Ends a stale drag with Escape (layer shell only).
    escape: DragEscape,
}

impl St {
    fn open(
        edges: Vec<Edge>,
        on_files: OnFiles,
    ) -> Result<(Connection, EventQueue<St>, St), String> {
        let conn = Connection::connect_to_env()
            .map_err(|e| format!("cannot connect to the Wayland display: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let (lists_tx, lists) = mpsc::channel();
        let mut st = St {
            on_files,
            compositor: None,
            shm: None,
            seat: None,
            ddm: None,
            wm: None,
            layer_shell: None,
            outputs: Vec::new(),
            strips: Vec::new(),
            offers: Vec::new(),
            over: None,
            left: None,
            declining: false,
            sweeping: None,
            lists_tx,
            lists,
            errors: 0,
            escape: DragEscape::default(),
        };
        queue.roundtrip(&mut st).map_err(|e| e.to_string())?;
        let (Some(compositor), Some(_), Some(seat), Some(ddm)) =
            (&st.compositor, &st.shm, &st.seat, &st.ddm)
        else {
            return Err(
                "the compositor lacks wl_compositor, wl_shm, wl_seat or the data device".into(),
            );
        };
        let compositor = compositor.clone();
        ddm.get_data_device(seat, &qh, ());
        seat.get_pointer(&qh, ());
        let mut sides: Vec<Side> = Vec::new();
        for e in &edges {
            if !sides.contains(&e.side) {
                sides.push(e.side);
            }
        }
        if let Some(shell) = st.layer_shell.clone() {
            st.escape = DragEscape::start();
            for e in &edges {
                let surface = compositor.create_surface(&qh, ());
                let output = e.server_monitor.and_then(|i| st.outputs.get(i));
                let layer = shell.get_layer_surface(
                    &surface,
                    output,
                    zwlr_layer_shell_v1::Layer::Overlay,
                    "floe-drag".into(),
                    &qh,
                    (),
                );
                set_layer_strip(&layer, e.side);
                surface.commit();
                st.strips.push(Strip {
                    surface,
                    sides: vec![e.side],
                    layer: Some(layer),
                    size: (0, 0),
                    configured: false,
                });
            }
        } else if let Some(wm) = st.wm.clone() {
            let surface = compositor.create_surface(&qh, ());
            let xs = wm.get_xdg_surface(&surface, &qh, ());
            let tl = xs.get_toplevel(&qh, ());
            tl.set_title("Floe".into());
            tl.set_app_id("floe-drag".into());
            tl.set_maximized();
            surface.commit();
            st.strips.push(Strip {
                surface,
                sides,
                layer: None,
                size: (0, 0),
                configured: false,
            });
        } else {
            return Err("the compositor has neither the layer shell nor xdg-shell".into());
        }
        queue.roundtrip(&mut st).map_err(|e| e.to_string())?;
        Ok((conn, queue, st))
    }

    /// Draws strip `i` (fully transparent) at its configured size and sets
    /// where it takes input.
    fn draw(&mut self, i: usize, qh: &QueueHandle<St>) {
        let (Some(shm), Some(compositor)) = (self.shm.clone(), self.compositor.clone()) else {
            return;
        };
        let s = &self.strips[i];
        let (w, h) = (s.size.0.max(1), s.size.1.max(1));
        let Some(buffer) = transparent_buffer(&shm, w, h, qh) else {
            self.errors += 1;
            return;
        };
        s.surface.attach(Some(&buffer), 0, 0);
        s.surface.damage_buffer(0, 0, w, h);
        let region = compositor.create_region(qh, ());
        if self.sweeping.is_some() {
            region.add(0, 0, w, h);
        } else {
            for side in &s.sides {
                let (x, y, rw, rh) = match side {
                    Side::Left => (0, 0, STRIP, h),
                    Side::Right => (w - STRIP, 0, STRIP, h),
                    Side::Top => (0, 0, w, STRIP),
                    Side::Bottom => (0, h - STRIP, w, STRIP),
                };
                region.add(x, y, rw, rh);
            }
        }
        s.surface.set_input_region(Some(&region));
        region.destroy();
        s.surface.commit();
    }

    /// Sweeps (input everywhere) or not, on every strip.
    fn sweep(&mut self, on: bool, qh: &QueueHandle<St>) {
        if self.sweeping.is_some() == on {
            return;
        }
        self.sweeping = on.then(Instant::now);
        for i in 0..self.strips.len() {
            if let Some(layer) = &self.strips[i].layer {
                if on {
                    layer.set_anchor(
                        zwlr_layer_surface_v1::Anchor::Top
                            | zwlr_layer_surface_v1::Anchor::Bottom
                            | zwlr_layer_surface_v1::Anchor::Left
                            | zwlr_layer_surface_v1::Anchor::Right,
                    );
                    layer.set_size(0, 0);
                } else if let Some(&side) = self.strips[i].sides.first() {
                    set_layer_strip(layer, side);
                }
                self.strips[i].surface.commit();
            } else if self.strips[i].configured {
                self.draw(i, qh);
            }
        }
    }

    /// Tells the hub the drag over the strips is gone, when it had files.
    fn forget(&mut self) {
        if let Some(o) = self.over.take() {
            if o.reported && !self.declining {
                (self.on_files)(Vec::new());
            }
            o.offer.destroy();
        }
        self.left = None;
    }

    fn mimes(&self, offer: &wl_data_offer::WlDataOffer) -> Vec<String> {
        self.offers
            .iter()
            .find(|(o, _)| o == offer)
            .map(|(_, m)| m.clone())
            .unwrap_or_default()
    }

    /// Starts reading the uri list of `offer` on a thread of its own.
    fn read_list(&self, offer: &wl_data_offer::WlDataOffer, conn: &Connection) {
        let Ok((r, w)) = std::io::pipe() else {
            return;
        };
        offer.receive(URI_LIST.into(), w.as_fd());
        let _ = conn.flush();
        drop(w);
        let id = offer.id().protocol_id();
        let tx = self.lists_tx.clone();
        let _ = thread::Builder::new()
            .name("drag-list".into())
            .spawn(move || {
                let mut data = Vec::new();
                if r.take(LIST_MAX).read_to_end(&mut data).is_ok() {
                    let _ = tx.send((id, parse_uri_list(&data)));
                }
            });
    }
}

/// Anchors `layer` as a strip along `side`, over panels.
fn set_layer_strip(layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, side: Side) {
    use zwlr_layer_surface_v1::Anchor;
    let (anchor, w, h) = match side {
        Side::Left => (Anchor::Left | Anchor::Top | Anchor::Bottom, STRIP, 0),
        Side::Right => (Anchor::Right | Anchor::Top | Anchor::Bottom, STRIP, 0),
        Side::Top => (Anchor::Top | Anchor::Left | Anchor::Right, 0, STRIP),
        Side::Bottom => (Anchor::Bottom | Anchor::Left | Anchor::Right, 0, STRIP),
    };
    layer.set_anchor(anchor);
    layer.set_size(w as u32, h as u32);
    layer.set_exclusive_zone(-1);
    layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
}

/// A `w` x `h` buffer of transparent pixels (a sparse file of zeros).
fn transparent_buffer(
    shm: &wl_shm::WlShm,
    w: i32,
    h: i32,
    qh: &QueueHandle<St>,
) -> Option<wl_buffer::WlBuffer> {
    let size = w.checked_mul(h)?.checked_mul(4)?;
    let fd = rustix::fs::memfd_create("floe-drag", rustix::fs::MemfdFlags::CLOEXEC).ok()?;
    let file = File::from(fd);
    file.set_len(size as u64).ok()?;
    let pool = shm.create_pool(file.as_fd(), size, qh, ());
    let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    Some(buffer)
}

fn run(
    conn: Connection,
    mut queue: EventQueue<St>,
    mut st: St,
    stop: &AtomicBool,
    cmds: &Receiver<Cmd>,
) {
    let qh = queue.handle();
    while !stop.load(Ordering::Relaxed) {
        loop {
            match cmds.try_recv() {
                Ok(Cmd::Crossed) => {
                    st.declining = true;
                    if let Some(o) = &mut st.over {
                        o.reported = false;
                        o.offer.accept(o.serial, None);
                        o.offer.set_actions(DndAction::empty(), DndAction::empty());
                    }
                }
                Ok(Cmd::EndDrag) => {
                    st.declining = true;
                    st.sweep(true, &qh);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        while let Ok((id, paths)) = st.lists.try_recv() {
            if let Some(o) = &mut st.over
                && o.offer.id().protocol_id() == id
                && !paths.is_empty()
                && !st.declining
            {
                o.reported = true;
                log!("file drag at the edge: {} item(s)", paths.len());
                (st.on_files)(paths);
            }
        }
        if st.left.is_some_and(|t| t.elapsed() >= LEAVE_GRACE) {
            st.forget();
        }
        // A stale drag on the surfaces keeps them up until it ends; with
        // none seen, they shrink back after a while.
        if st.over.is_none() && st.sweeping.is_some_and(|t| t.elapsed() >= SWEEP_MAX) {
            st.declining = false;
            st.sweep(false, &qh);
        }
        if let Err(e) = queue.dispatch_pending(&mut st) {
            log!("file drag: Wayland: {e}");
            return;
        }
        if conn.flush().is_err() {
            return;
        }
        if let Some(guard) = queue.prepare_read() {
            let mut fds = [PollFd::from_borrowed_fd(
                guard.connection_fd(),
                PollFlags::IN,
            )];
            let t = Timespec::try_from(POLL).unwrap_or(Timespec {
                tv_sec: 0,
                tv_nsec: 20_000_000,
            });
            let ready = rustix::event::poll(&mut fds, Some(&t)).unwrap_or(0) > 0;
            if ready && let Err(e) = guard.read() {
                log!("file drag: Wayland connection lost: {e}");
                return;
            }
        }
    }
    st.forget();
    for s in st.strips.drain(..) {
        if let Some(l) = s.layer {
            l.destroy();
        }
        s.surface.destroy();
    }
    let _ = conn.flush();
}

impl Dispatch<wl_registry::WlRegistry, ()> for St {
    fn event(
        st: &mut Self,
        reg: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = ev
        {
            match interface.as_str() {
                "wl_compositor" => st.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_shm" => st.shm = Some(reg.bind(name, 1, qh, ())),
                "wl_seat" if st.seat.is_none() => {
                    st.seat = Some(reg.bind(name, version.min(5), qh, ()))
                }
                "wl_data_device_manager" => st.ddm = Some(reg.bind(name, version.min(3), qh, ())),
                "xdg_wm_base" => st.wm = Some(reg.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" => {
                    st.layer_shell = Some(reg.bind(name, version.min(4), qh, ()))
                }
                "wl_output" => st.outputs.push(reg.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

macro_rules! ignore {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for St {
            fn event(_: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
ignore!(
    wl_compositor::WlCompositor,
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_buffer::WlBuffer,
    wl_surface::WlSurface,
    wl_region::WlRegion,
    wl_seat::WlSeat,
    wl_output::WlOutput,
    wl_data_device_manager::WlDataDeviceManager,
    zwlr_layer_shell_v1::ZwlrLayerShellV1
);

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for St {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        ev: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = ev {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for St {
    fn event(
        st: &mut Self,
        xs: &xdg_surface::XdgSurface,
        ev: xdg_surface::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = ev {
            xs.ack_configure(serial);
            if let Some(i) = st.strips.iter().position(|s| s.layer.is_none()) {
                st.strips[i].configured = true;
                st.draw(i, qh);
            }
        }
    }
}

// The toplevel's size comes before its xdg_surface configure.
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for St {
    fn event(
        st: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        ev: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = ev
            && width > 0
            && height > 0
            && let Some(s) = st.strips.iter_mut().find(|s| s.layer.is_none())
        {
            s.size = (width, height);
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for St {
    fn event(
        st: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        ev: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match ev {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                if let Some(i) = st
                    .strips
                    .iter()
                    .position(|s| s.layer.as_ref() == Some(layer))
                {
                    st.strips[i].size = (width as i32, height as i32);
                    st.strips[i].configured = true;
                    st.draw(i, qh);
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                st.strips.retain(|s| s.layer.as_ref() != Some(layer));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for St {
    fn event(
        st: &mut Self,
        _: &wl_pointer::WlPointer,
        ev: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // The plain pointer on a strip: no drag goes on. A sweep is over.
        if let wl_pointer::Event::Enter { .. } = ev
            && st.sweeping.is_some()
        {
            st.declining = false;
            st.sweep(false, qh);
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for St {
    fn event(
        st: &mut Self,
        offer: &wl_data_offer::WlDataOffer,
        ev: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = ev
            && let Some(e) = st.offers.iter_mut().find(|(o, _)| o == offer)
        {
            e.1.push(mime_type);
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for St {
    fn event(
        st: &mut Self,
        _: &wl_data_device::WlDataDevice,
        ev: wl_data_device::Event,
        _: &(),
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match ev {
            wl_data_device::Event::DataOffer { id } => {
                // Offers seen before and not entered with are stale.
                st.offers.retain(|(o, _)| o.is_alive());
                st.offers.push((id, Vec::new()));
            }
            wl_data_device::Event::Motion { .. } => st.escape.drag_seen(st.sweeping),
            wl_data_device::Event::Enter { serial, id, .. } => {
                st.escape.drag_seen(st.sweeping);
                let Some(offer) = id else {
                    return;
                };
                let files = st.mimes(&offer).iter().any(|m| m == URI_LIST);
                let same = st.over.as_ref().is_some_and(|o| o.offer == offer);
                if !same {
                    st.forget();
                }
                st.left = None;
                if st.declining || !files {
                    offer.accept(serial, None);
                    offer.set_actions(DndAction::empty(), DndAction::empty());
                } else {
                    offer.set_actions(DndAction::Copy | DndAction::Move, DndAction::Copy);
                    offer.accept(serial, Some(URI_LIST.into()));
                }
                match &mut st.over {
                    Some(o) if same => o.serial = serial,
                    _ => {
                        if files && !st.declining {
                            st.read_list(&offer, conn);
                        }
                        st.over = Some(Over {
                            offer,
                            serial,
                            reported: false,
                        });
                    }
                }
            }
            wl_data_device::Event::Leave => {
                if st.declining {
                    st.forget();
                    if st.sweeping.is_some() {
                        // The stale drag ended here (or left the screen).
                        st.declining = false;
                        st.sweep(false, qh);
                    }
                } else if st.over.is_some() {
                    st.left = Some(Instant::now());
                }
            }
            wl_data_device::Event::Drop => {
                // Never a drop here: the offer goes unfinished, the source
                // sees `cancelled`.
                st.forget();
                if st.sweeping.is_some() || st.declining {
                    st.declining = false;
                    st.sweep(false, qh);
                }
            }
            _ => {}
        }
    }

    event_created_child!(St, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}
