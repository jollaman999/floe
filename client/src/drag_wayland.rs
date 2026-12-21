//! File drag sink in a Wayland session: a `wl_data_device` drag of Floe's
//! own.
//!
//! A Wayland drag starts from a button press on the client's own surface
//! (`start_drag` takes that press's serial), so [`WaylandSink::begin`] puts
//! a fully transparent surface under the cursor and returns once the
//! pointer is over it; the drag's button-down is injected after that
//! (`press_after_begin`) and lands on it. With the layer shell (KDE Plasma,
//! wlroots) it is an overlay layer surface over the whole output; elsewhere
//! (GNOME) a maximized toplevel, which covers the work area (not the top bar
//! or the dock). On the press the drag starts with a `text/uri-list` of the
//! paths and the surface is unmapped, so the window under the cursor gets
//! the drag. The injected button-up drops it; the target reads the list and
//! `dnd_finished` ends it (a `cancelled` right after is the compositor
//! retiring the source). [`WaylandSink::cancel`] destroys the data source,
//! which ends the drag without a drop. A copy still coming in drops at
//! once (`begin_streamed`) as in the X11 sink. The lease on the copy
//! ([`DragSink::keep`]) is let go of once the drag thread is done, when
//! other programs have seen the last of the drag.

use std::fs::File;
use std::io::Write;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec};
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, event_created_child,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use dnd::sink::{DragSink, Lease};
use dnd::sink_x11::format_uri_list;
use dnd::stream::Feed;
use dnd::stream_linux::Mount;

const URI_LIST: &str = "text/uri-list";
/// Longest wait for the surface to be under the cursor.
const READY_WAIT: Duration = Duration::from_secs(1);
/// Longest wait for the button-down after `begin`.
const PRESS_WAIT: Duration = Duration::from_secs(5);
/// Longest a drag may last before it is given up.
const DRAG_MAX: Duration = Duration::from_secs(600);
/// Longest wait on the Wayland connection before commands are looked at.
const POLL: Duration = Duration::from_millis(20);
/// evdev codes of the left, right and middle buttons.
const BUTTONS: [u32; 3] = [0x110, 0x111, 0x112];

fn log(msg: impl AsRef<str>) {
    eprintln!("{} client: {}", crate::APP, msg.as_ref());
}

/// What `cancel` tells the drag thread.
enum Cmd {
    Cancel,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where a drag thread holds the lease of its drag: whether the thread is
/// done, and the lease until it is.
#[derive(Default)]
struct Kept(Mutex<(bool, Option<Lease>)>);

impl Kept {
    fn keep(&self, lease: Lease) {
        let mut k = lock(&self.0);
        if k.0 {
            drop(k);
            drop(lease);
        } else {
            k.1 = Some(lease);
        }
    }

    fn done(&self) {
        let lease = {
            let mut k = lock(&self.0);
            k.0 = true;
            k.1.take()
        };
        drop(lease);
    }
}

/// The Wayland drag sink; see the module comment.
pub(crate) struct WaylandSink {
    cmds: Option<Sender<Cmd>>,
    /// Where the thread of the drag begun last keeps its lease.
    kept: Option<Arc<Kept>>,
    /// Copies still coming in can be mounted to drop at once.
    streams: bool,
}

impl WaylandSink {
    pub fn new() -> WaylandSink {
        WaylandSink {
            cmds: None,
            kept: None,
            streams: dnd::stream_linux::ready(|args| log(args.to_string())),
        }
    }
}

impl DragSink for WaylandSink {
    fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
        if paths.is_empty() {
            return Err("no files to drag".into());
        }
        let list = format_uri_list(&paths);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (tx, rx) = mpsc::channel();
        let kept = Arc::new(Kept::default());
        let done = kept.clone();
        thread::Builder::new()
            .name("drag-wayland".into())
            .spawn(move || {
                match St::open(list) {
                    Ok((conn, queue, st)) => run(conn, queue, st, &ready_tx, &rx),
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
                done.done();
            })
            .map_err(|e| format!("cannot start the drag thread: {e}"))?;
        match ready_rx.recv_timeout(READY_WAIT + Duration::from_millis(500)) {
            Ok(Ok(())) => {
                self.cmds = Some(tx);
                self.kept = Some(kept);
                Ok(())
            }
            Ok(Err(e)) => Err(e),
            Err(_) => {
                let _ = tx.send(Cmd::Cancel);
                Err("the drag surface did not come up under the cursor".into())
            }
        }
    }

    fn cancel(&mut self) {
        if let Some(tx) = self.cmds.take() {
            let _ = tx.send(Cmd::Cancel);
        }
    }

    fn dropped(&mut self) {
        self.cmds = None;
    }

    fn streams(&self) -> bool {
        self.streams
    }

    fn begin_streamed(&mut self, paths: Vec<PathBuf>, feed: Arc<Feed>) -> Result<(), String> {
        let mount = Mount::new(&paths, feed)?;
        self.begin(mount.paths().to_vec())?;
        mount.keep(|args| log(args.to_string()));
        Ok(())
    }

    fn press_after_begin(&self) -> bool {
        true
    }

    fn keep(&mut self, lease: Lease) {
        match self.kept.take() {
            Some(k) => k.keep(lease),
            None => drop(lease),
        }
    }
}

/// Where the drag is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for the surface to be mapped and under the pointer.
    Mapping,
    /// Under the pointer, waiting for the button-down.
    Armed,
    /// The drag runs.
    Dragging,
    /// Over: finished, cancelled or given up.
    Done,
}

struct St {
    list: String,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    ddm: Option<wl_data_device_manager::WlDataDeviceManager>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    device: Option<wl_data_device::WlDataDevice>,
    surface: Option<wl_surface::WlSurface>,
    layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    toplevel: Option<(xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel)>,
    size: (i32, i32),
    source: Option<wl_data_source::WlDataSource>,
    phase: Phase,
    /// The drop happened (`dnd_drop_performed`).
    dropped: bool,
    /// The target took it (`dnd_finished`).
    finished: bool,
}

impl St {
    fn open(list: String) -> Result<(Connection, EventQueue<St>, St), String> {
        let conn = Connection::connect_to_env()
            .map_err(|e| format!("cannot connect to the Wayland display: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut st = St {
            list,
            compositor: None,
            shm: None,
            seat: None,
            ddm: None,
            wm: None,
            layer_shell: None,
            device: None,
            surface: None,
            layer: None,
            toplevel: None,
            size: (0, 0),
            source: None,
            phase: Phase::Mapping,
            dropped: false,
            finished: false,
        };
        queue.roundtrip(&mut st).map_err(|e| e.to_string())?;
        let (Some(compositor), Some(_), Some(seat), Some(ddm)) = (
            st.compositor.clone(),
            &st.shm,
            st.seat.clone(),
            st.ddm.clone(),
        ) else {
            return Err(
                "the compositor lacks wl_compositor, wl_shm, wl_seat or the data device".into(),
            );
        };
        st.device = Some(ddm.get_data_device(&seat, &qh, ()));
        seat.get_pointer(&qh, ());
        let surface = compositor.create_surface(&qh, ());
        if let Some(shell) = st.layer_shell.clone() {
            use zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity};
            let layer = shell.get_layer_surface(
                &surface,
                None,
                zwlr_layer_shell_v1::Layer::Overlay,
                "floe-drag".into(),
                &qh,
                (),
            );
            layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
            layer.set_size(0, 0);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            st.layer = Some(layer);
        } else if let Some(wm) = st.wm.clone() {
            let xs = wm.get_xdg_surface(&surface, &qh, ());
            let tl = xs.get_toplevel(&qh, ());
            tl.set_title("Floe".into());
            tl.set_app_id("floe-drag".into());
            tl.set_maximized();
            st.toplevel = Some((xs, tl));
        } else {
            return Err("the compositor has neither the layer shell nor xdg-shell".into());
        }
        surface.commit();
        st.surface = Some(surface);
        Ok((conn, queue, st))
    }

    /// Attaches a transparent buffer of the configured size.
    fn draw(&mut self, qh: &QueueHandle<St>) {
        let (Some(shm), Some(surface)) = (self.shm.clone(), self.surface.clone()) else {
            return;
        };
        let (w, h) = (self.size.0.max(1), self.size.1.max(1));
        let Some(size) = w.checked_mul(h).and_then(|v| v.checked_mul(4)) else {
            return;
        };
        let Ok(fd) = rustix::fs::memfd_create("floe-drag", rustix::fs::MemfdFlags::CLOEXEC) else {
            return;
        };
        let file = File::from(fd);
        if file.set_len(size as u64).is_err() {
            return;
        }
        let pool = shm.create_pool(file.as_fd(), size, qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, qh, ());
        pool.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, w, h);
        surface.commit();
    }

    /// The press landed on the surface: starts the drag with its serial and
    /// gets the surface out of the way.
    fn start(&mut self, serial: u32, qh: &QueueHandle<St>) {
        let (Some(ddm), Some(device), Some(surface)) =
            (self.ddm.clone(), self.device.clone(), self.surface.clone())
        else {
            return;
        };
        let source = ddm.create_data_source(qh, ());
        source.offer(URI_LIST.into());
        source.set_actions(DndAction::Copy | DndAction::Move);
        device.start_drag(Some(&source), &surface, None, serial);
        surface.attach(None, 0, 0);
        surface.commit();
        self.source = Some(source);
        self.phase = Phase::Dragging;
    }

    fn cancel(&mut self) {
        if let Some(s) = self.source.take() {
            // A destroyed source ends its drag without a drop.
            s.destroy();
        }
        self.phase = Phase::Done;
    }
}

fn run(
    conn: Connection,
    mut queue: EventQueue<St>,
    mut st: St,
    ready: &SyncSender<Result<(), String>>,
    cmds: &Receiver<Cmd>,
) {
    let started = Instant::now();
    let mut armed_at = None;
    let mut told = false;
    loop {
        match cmds.try_recv() {
            Ok(Cmd::Cancel) => st.cancel(),
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => {}
        }
        if st.phase == Phase::Armed && armed_at.is_none() {
            armed_at = Some(Instant::now());
            told = true;
            let _ = ready.send(Ok(()));
        }
        if !told && started.elapsed() >= READY_WAIT {
            let _ = ready.send(Err(
                "the drag surface is not under the cursor (on a panel or the dock?)".into(),
            ));
            break;
        }
        if armed_at.is_some_and(|t| t.elapsed() >= PRESS_WAIT) && st.phase == Phase::Armed {
            log("drag: the button-down did not come; drag called off");
            break;
        }
        if st.phase == Phase::Dragging && started.elapsed() >= DRAG_MAX {
            log("drag: still going after 10 minutes; called off");
            st.cancel();
        }
        if st.phase == Phase::Done {
            break;
        }
        if let Err(e) = queue.dispatch_pending(&mut st) {
            log(format!("drag: Wayland: {e}"));
            break;
        }
        if conn.flush().is_err() {
            break;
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
            if ready && guard.read().is_err() {
                break;
            }
        }
    }
    if let Some(s) = st.source.take() {
        s.destroy();
    }
    if let Some(l) = st.layer.take() {
        l.destroy();
    }
    if let Some((xs, tl)) = st.toplevel.take() {
        tl.destroy();
        xs.destroy();
    }
    if let Some(s) = st.surface.take() {
        s.destroy();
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
    wl_seat::WlSeat,
    wl_data_device_manager::WlDataDeviceManager,
    wl_data_offer::WlDataOffer,
    zwlr_layer_shell_v1::ZwlrLayerShellV1
);

impl Dispatch<wl_data_device::WlDataDevice, ()> for St {
    fn event(
        _: &mut Self,
        _: &wl_data_device::WlDataDevice,
        ev: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Offers made to Floe itself (its own drag passing over the surface
        // before it is unmapped, the clipboard) are not taken.
        if let wl_data_device::Event::DataOffer { id } = ev {
            id.destroy();
        }
    }

    event_created_child!(St, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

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
            if st.phase != Phase::Dragging && st.phase != Phase::Done {
                st.draw(qh);
            }
        }
    }
}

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
        {
            st.size = (width, height);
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
                st.size = (width as i32, height as i32);
                if st.phase != Phase::Dragging && st.phase != Phase::Done {
                    st.draw(qh);
                }
            }
            zwlr_layer_surface_v1::Event::Closed => st.cancel(),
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
        match ev {
            wl_pointer::Event::Enter { surface, .. }
                if st.phase == Phase::Mapping && st.surface.as_ref() == Some(&surface) =>
            {
                st.phase = Phase::Armed;
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } if st.phase == Phase::Armed && BUTTONS.contains(&button) => st.start(serial, qh),
            _ => {}
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for St {
    fn event(
        st: &mut Self,
        source: &wl_data_source::WlDataSource,
        ev: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            wl_data_source::Event::Send { mime_type, fd } => {
                if mime_type == URI_LIST {
                    let list = st.list.clone();
                    // A slow reader must not hold up the drag.
                    let _ = thread::Builder::new()
                        .name("drag-send".into())
                        .spawn(move || {
                            let _ = File::from(fd).write_all(list.as_bytes());
                        });
                }
            }
            wl_data_source::Event::DndDropPerformed => st.dropped = true,
            wl_data_source::Event::DndFinished => {
                st.finished = true;
                log("drag: dropped; the target took it");
                source.destroy();
                st.source = None;
                st.phase = Phase::Done;
            }
            wl_data_source::Event::Cancelled => {
                if !st.finished {
                    log(if st.dropped {
                        "drag: the drop target declined it"
                    } else {
                        "drag: let go where nothing takes files; no drop"
                    });
                }
                source.destroy();
                st.source = None;
                st.phase = Phase::Done;
            }
            _ => {}
        }
    }
}
