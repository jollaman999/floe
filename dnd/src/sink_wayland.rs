//! File drag sink in a Wayland session: a `wl_data_device` drag of Floe's
//! own.
//!
//! A Wayland drag starts from a button press on the client's own surface
//! (`start_drag` takes that press's serial), so [`WaylandSink::begin`] puts
//! a fully transparent surface under the cursor and returns once the
//! pointer is over it; the drag's button-down is injected after that
//! (`press_after_begin`) and lands on it. A busy compositor may take a while
//! to show the surface, so the wait for the pointer counts from its first
//! frame ([`SHOW_WAIT`], then [`READY_WAIT`]). With the layer shell (KDE Plasma,
//! wlroots) it is an overlay layer surface over the whole output; elsewhere
//! (GNOME) a maximized toplevel, which covers the work area (not the top bar
//! or the dock). On the press the drag starts with a `text/uri-list` of the
//! paths and the surface is unmapped, so the window under the cursor gets
//! the drag; the toplevel's roles are destroyed then, as GNOME shows a
//! toplevel in the dock until it goes, unmapped or not. The injected
//! button-up drops it; the target reads the list and `dnd_finished` ends it
//! (a `cancelled` right after is the compositor retiring the source).
//! The source's `target` and `action` events tell whether the window under
//! the cursor takes the drop ([`DragSink::taking`]).
//! [`WaylandSink::cancel`] destroys the data source, which ends the drag
//! without a drop. A copy still coming in drops at once (`begin_streamed`)
//! as in the X11 sink. The lease on the copy ([`DragSink::keep`]) is let
//! go of once the drag thread is done, when other programs have seen the
//! last of the drag.
//!
//! On a client ([`WaylandSink::repressing`]) a press that does not reach
//! the surface in [`CLICK_AFTER`] goes in again, up and down: the press
//! that came first closed a menu open there (KWin gives such a press to the
//! menu's grab, which takes it).
//!
//! A drag of a button that is up by the time the compositor hears of it does
//! not start, and only KWin says so: a drag thrown at a client, say, let go
//! of before it came there. A button-up the surface gets before the compositor
//! answered after the start is such a drag's: a new surface comes under the
//! cursor, the button goes in down again on it, and the drag starts with
//! that press and lets go of it over its target ([`Grip`]).
//!
//! A target may decline a drag only because it has not read the list yet
//! (Files of GNOME, with GTK 4 as with GTK 3), and looks again at the next
//! motion. None comes while the cursor rests, as after a throw at a client:
//! the sink has the cursor moved to where it is then ([`Stir`]), while the
//! target has yet to take the drag it just got, or the list ([`Settles`]).
//! The buttons wait until it does when they come right after the drag's
//! press ([`DragSink::starting`]).
//!
//! On a server ([`WaylandSink::held`]) the drag's button is down already
//! when the drag begins: the input capture swallowed its press while the
//! cursor was on a client, and the compositor gets the real button-up. The
//! press the server puts in (through the RemoteDesktop portal) starts the
//! drag as above on KWin (the server lets that button go first: KWin keeps
//! the pointer where it was while it counts a button down). GNOME counts
//! the real button down and drops a second press of it, so when no press
//! comes for [`CLICK_AFTER`] the sink asks for a click of another button
//! ([`Held::click`]) and starts the drag with the serial of its release:
//! GNOME takes the serial of the last button event on the surface while a
//! button is down. The user may have let go by then, which GNOME does not
//! tell while it counts the put in press down: the button-up shows as that
//! press is let go of (or the press itself reaches the surface). Then the
//! drag starts with the button put in down ([`Held::press`]), as above.
//! Either way the real button-up drops the drag, whatever
//! the core holds back. So the server learns of the drop from the
//! compositor ([`Held::ended`]), and for a copy that is not all in then,
//! requests for the `text/uri-list` are answered once the files are in
//! ([`DragSink::files_in`], or the core letting the drop go,
//! [`DragSink::dropped`]), and closed unanswered when the drag is called
//! off; how long a target waits for that is its own. GTK 4 asks as the
//! drag comes over and holds the drop until the answer comes; Qt gives up
//! a read after a second. The drag also offers [`OWN`], so that Floe's own
//! drop target strips leave it alone. On GNOME the toplevel is full
//! screen: the cursor comes back at the screen edge, where the dock or the
//! top bar may be.
//!
//! On KWin the server's capture goes on until the surface is under the
//! cursor, and the press goes in as the capture ends (`Kept` in the server's
//! `linux`): the user's button-up is told to the capture until then and to
//! the surface after. One the surface gets before the press means nobody
//! holds the drag that press starts, which is let go of over its target as
//! above. KWin also keeps a drag over the surface it began on, which is
//! gone, until the cursor moves: the sink has it look again
//! ([`Held::nudge`]). A drag dropped before the window under the cursor
//! could take it, by the user or by a server that knew of the button-up
//! already, is not lost either: it begins again, once, with the button put
//! in down, and is let go of over its target.

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use proto::wake::Wake;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, event_created_child,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::Log;
use crate::sink::{DragSink, Kept, Landing, Lease, Taking};
use crate::sink_x11::{Cmds, format_uri_list};
use crate::source_wayland::exchange;
use crate::stream::Feed;
use crate::stream_linux::{CalledOff, Mount};

const URI_LIST: &str = "text/uri-list";
/// Offered along with the list by every drag of this sink: a drag that
/// offers it is Floe's own.
pub const OWN: &str = "application/x-floe-own-drag";
/// Offered on GNOME, which takes a drag that offers it itself where there is
/// no window under the cursor: so a drop there is known to be over nothing
/// with no wait for a window to answer. GTK names it so, for its tabs.
const BARE: &str = "application/x-rootwindow-drop";
const NO_DROP: &str = "drag: let go where nothing takes files; no drop";
/// Longest wait for the compositor to show the surface (its first frame
/// callback).
const SHOW_WAIT: Duration = Duration::from_secs(5);
/// Longest wait for the surface to be under the cursor once it is shown.
const READY_WAIT: Duration = Duration::from_secs(1);
/// Longest wait for the button-down after `begin`.
const PRESS_WAIT: Duration = Duration::from_secs(5);
/// How long the press put in after `begin` may take to reach the surface
/// before the sink asks for a click instead, or for the press again (see
/// the module comment).
const CLICK_AFTER: Duration = Duration::from_millis(500);
/// The same on GNOME from when the press went in, whose answer comes after
/// the compositor had it.
const CLICK_SOON: Duration = Duration::from_millis(100);
/// How long the window under the cursor may take to say it takes a drag
/// whose button the user let go of before it began.
const TAKES_WAIT: Duration = Duration::from_millis(500);
/// How long the target of a drag that just began may take to ask for the
/// list, for the button-up to wait for it.
const ASKS_WAIT: Duration = Duration::from_millis(150);
/// Longest a drag may last before it is given up, not dropped by then.
const DRAG_MAX: Duration = Duration::from_secs(600);
/// How long a target the drag just entered may take to say it takes the
/// drop (see [`Said::taking`]).
const ANSWER_WAIT: Duration = Duration::from_millis(100);
/// How often the drag thread looks at what neither an event nor a command
/// tells of: that the drag is called off, and the waits that end.
const POLL: Duration = Duration::from_millis(20);
/// evdev codes of the left, right and middle buttons.
const BUTTONS: [u32; 3] = [0x110, 0x111, 0x112];

/// See [`Held::ended`].
pub type Ended = Arc<dyn Fn(u64, bool) + Send + Sync>;
/// [`Ended`] of one drag.
type OwnEnded = Arc<dyn Fn(bool) + Send + Sync>;
/// [`Held::click`] of one drag.
type Click = Arc<dyn Fn() + Send + Sync>;

/// Puts button `n` (`proto::BUTTON_*`) of a drag in, down or up.
pub type Press = Arc<dyn Fn(u8, bool) + Send + Sync>;
/// Moves the cursor to where it is, for the compositor to look again at what
/// is under it.
pub type Stir = Arc<dyn Fn() + Send + Sync>;

/// What the sink of a server needs of it (see the module comment). They
/// are called from the drag thread, with the copy id of its
/// drag: a newer one may have come since.
#[derive(Clone)]
pub struct Held {
    /// The copy id of the drag that begins next, or began last.
    pub drag: Arc<AtomicU64>,
    /// Told once when the compositor's side of a drag that began is over:
    /// `true` when the button went up over a target that takes the drop,
    /// `false` when it ended any other way (let go over nothing, Escape,
    /// called off, or no press came).
    pub ended: Ended,
    /// Lets go of the press put in after `begin`, then presses and lets go
    /// of another button.
    pub click: Arc<dyn Fn(u64) + Send + Sync>,
    /// Puts button `n` (`proto::BUTTON_*`) of the drag in, down or up.
    pub press: Arc<dyn Fn(u64, u8, bool) + Send + Sync>,
    /// On KWin: has it look again at what is under the cursor, which it
    /// does not on its own while the cursor rests. There the surface is
    /// told of the user's button-up too, and a drag dropped before the
    /// window under the cursor could take it begins again (see the module
    /// comment).
    pub nudge: Option<Stir>,
}

impl Held {
    /// What the drag that begins now calls.
    fn of_drag(&self) -> (OwnEnded, (Click, Press)) {
        let id = self.drag.load(Ordering::Acquire);
        let (ended, click, press) = (self.ended.clone(), self.click.clone(), self.press.clone());
        (
            Arc::new(move |dropped| ended(id, dropped)),
            (
                Arc::new(move || click(id)),
                Arc::new(move |button, down| press(id, button, down)),
            ),
        )
    }
}

/// What the sink tells the drag thread.
enum Cmd {
    Cancel,
    /// The files are in: the file list may be handed out.
    Ready,
    /// The drag's button-down went in (see [`DragSink::pressed`]).
    Pressed(u8),
}

/// The Wayland drag sink; see the module comment.
pub struct WaylandSink {
    log: Log,
    cmds: Option<Cmds<Cmd>>,
    /// Where the thread of the drag begun last keeps its lease.
    kept: Option<Arc<Kept>>,
    /// Copies still coming in can be mounted to drop at once.
    streams: bool,
    /// Set on a server: the drag begins with its button down already.
    held: Option<Held>,
    /// Set on a client: see [`WaylandSink::repressing`].
    press: Option<Press>,
    stir: Option<Stir>,
    /// The mount of the drag begun last, while it may be called off.
    mount: Option<CalledOff>,
    /// What the target under the cursor said of the drag begun last.
    taking: Option<Arc<Taking>>,
    /// Hung up on once a button-up may go in for the drag begun last
    /// ([`Settles`]); on a client.
    settled: Option<Receiver<()>>,
    /// Set once the drag begun next is called off ([`DragSink::watch`]).
    off: Arc<AtomicBool>,
}

impl WaylandSink {
    pub fn new(log: Log) -> WaylandSink {
        WaylandSink {
            log,
            cmds: None,
            kept: None,
            streams: crate::stream_linux::ready(log),
            held: None,
            press: None,
            stir: None,
            mount: None,
            taking: None,
            settled: None,
            off: Arc::default(),
        }
    }

    /// A sink on a client, whose drag's press goes in again through
    /// `press` when it does not reach the drag surface (see the module
    /// comment). `stir` is for a drag that starts with the cursor at rest.
    pub fn repressing(log: Log, press: Press, stir: Stir) -> WaylandSink {
        WaylandSink {
            press: Some(press),
            stir: Some(stir),
            ..WaylandSink::new(log)
        }
    }

    /// A sink whose drags begin with their button down already (see the
    /// module comment).
    pub fn held(log: Log, held: Held) -> WaylandSink {
        WaylandSink {
            held: Some(held),
            ..WaylandSink::new(log)
        }
    }

    /// Starts the drag thread; `ready`: the files can be read already.
    fn start(&mut self, paths: Vec<PathBuf>, ready: bool) -> Result<(), String> {
        if paths.is_empty() {
            return Err("no files to drag".into());
        }
        let list = format_uri_list(&paths);
        let log = self.log;
        let (ended, held) = self.held.as_ref().map(Held::of_drag).unzip();
        let (click, press) = held.unzip();
        let press = press.or_else(|| self.press.clone());
        let stir = self.stir.clone();
        let nudge = self.held.as_ref().and_then(|h| h.nudge.clone());
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (tx, rx, wake) = Cmds::new()?;
        let kept = Arc::new(Kept::default());
        let done = kept.clone();
        let taking = Arc::new(Taking::default());
        let said = taking.clone();
        let off = self.off.clone();
        let (settling, settled) = mpsc::channel();
        self.settled = Some(settled).filter(|_| self.stir.is_some() || self.held.is_some());
        thread::Builder::new()
            .name("drag-wayland".into())
            .spawn(move || {
                let mut told = Told(ended);
                match St::open(list, log, click) {
                    Ok((conn, queue, mut st)) => {
                        st.asks = Asks::new(ready);
                        st.press = press;
                        st.stir = stir;
                        st.nudge = nudge;
                        st.taking = said;
                        st.off = off;
                        st.settling = Some(settling);
                        // A drag that never began is not told: `begin`
                        // failed, and the core may try again.
                        if run(conn, queue, st, &ready_tx, (&rx, &wake), &mut told, &done) {
                            told.tell(false);
                        }
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
                done.done();
            })
            .map_err(|e| format!("cannot start the drag thread: {e}"))?;
        match ready_rx.recv_timeout(SHOW_WAIT + READY_WAIT + Duration::from_millis(500)) {
            Ok(Ok(())) => {
                self.cmds = Some(tx);
                self.kept = Some(kept);
                self.taking = Some(taking);
                Ok(())
            }
            Ok(Err(e)) => Err(e),
            Err(_) => {
                tx.send(Cmd::Cancel);
                Err("the drag surface did not come up under the cursor".into())
            }
        }
    }
}

impl DragSink for WaylandSink {
    fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
        self.mount = None;
        // Where the button-up waits for the files the list is ready; where
        // it drops at once it waits for `dropped`.
        self.start(paths, self.held.is_none())
    }

    fn cancel(&mut self) {
        if let Some(tx) = self.cmds.take() {
            tx.send(Cmd::Cancel);
        }
        if let Some(m) = self.mount.take() {
            m.call_off();
        }
    }

    fn files_in(&mut self) {
        if let Some(tx) = &self.cmds {
            tx.send(Cmd::Ready);
        }
    }

    fn watch(&mut self, off: Arc<AtomicBool>) {
        self.off = off;
    }

    fn pressed(&mut self, button: u8) {
        if let Some(tx) = &self.cmds {
            tx.send(Cmd::Pressed(button));
        }
    }

    fn starting(&mut self) -> Option<Receiver<()>> {
        self.settled.take()
    }

    fn dropped(&mut self) {
        self.mount = None;
        // The thread ends after the target finished.
        if let Some(tx) = self.cmds.take() {
            tx.send(Cmd::Ready);
        }
    }

    fn streams(&self) -> bool {
        self.streams
    }

    fn begin_streamed(&mut self, paths: Vec<PathBuf>, feed: Arc<Feed>) -> Result<(), String> {
        self.mount = None;
        let mount = Mount::new(&paths, feed)?;
        self.start(mount.paths().to_vec(), true)?;
        let off = mount.keep(self.log);
        if let Some(k) = &self.kept {
            let off = off.clone();
            // Nothing is to read it.
            k.if_not_taken(Box::new(move || off.call_off()));
        }
        self.mount = Some(off);
        Ok(())
    }

    fn press_after_begin(&self) -> bool {
        true
    }

    fn taking(&self) -> Option<bool> {
        self.taking.as_ref()?.get()
    }

    fn landing(&mut self, landing: Landing) {
        match &self.kept {
            Some(k) => k.landing(landing),
            None => drop(landing),
        }
    }

    fn keep(&mut self, lease: Lease) {
        match self.kept.take() {
            Some(k) => k.keep(lease),
            None => drop(lease),
        }
    }
}

/// [`Ended`], told once.
struct Told(Option<OwnEnded>);

impl Told {
    fn tell(&mut self, dropped: bool) {
        if let Some(f) = self.0.take() {
            f(dropped);
        }
    }
}

/// Where the drag is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for the surface to be mapped and under the pointer.
    Mapping,
    /// Under the pointer, waiting for the button-down (or, once the click
    /// was asked for, its button-up).
    Armed,
    /// The drag was started; the compositor did not answer yet.
    Starting,
    /// The drag runs.
    Dragging,
    /// Over: finished, cancelled or given up.
    Done,
}

struct St {
    log: Log,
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
    /// The drag began with its button down already (a server).
    held: bool,
    /// Asks for a click when the press does not come (see [`Held::click`]).
    click: Option<Click>,
    grip: Grip,
    /// When the list was handed out, if not right after the time before.
    listed: Option<Instant>,
    /// When the cursor was moved to where it is for the target last.
    stirred: Option<Instant>,
    /// Hung up on once a button-up may go in ([`Settles`]).
    settling: Option<Sender<()>>,
    /// How many times a drag was started, to tell the answers apart.
    starts: u32,
    /// When the compositor had the drag that goes on.
    begun: Option<Instant>,
    /// When a new surface was asked for, the drag having not started.
    again: Option<Instant>,
    press: Option<Press>,
    stir: Option<Stir>,
    /// On a server: see [`Held::nudge`].
    nudge: Option<Stir>,
    /// The drag is over the surface it began on, which is gone: the
    /// compositor has not looked yet at what is under the cursor.
    on_own: bool,
    /// On a client: the press went in again.
    repressed: bool,
    /// The button put in here and to go up again.
    down: Option<u8>,
    /// The drag's button-down went in then, as the core told.
    pressed: Option<(u8, Instant)>,
    /// The core let go of the drag (dropped it, or began another): its
    /// button is not to go in again.
    let_go: bool,
    /// Requests for the list.
    asks: Asks<OwnedFd>,
    /// The button went up or the drag ended on the compositor's side.
    over: Option<bool>,
    /// How the drag ended, when that is known: the target took the drop,
    /// or nothing did.
    took: Option<bool>,
    /// What the target under the cursor said; see [`DragSink::taking`].
    said: Said,
    taking: Arc<Taking>,
    /// Set once the drag is called off, `begin` returned or not.
    off: Arc<AtomicBool>,
    /// When the first frame callback of the surface came: it is shown.
    shown: Option<Instant>,
}

impl St {
    fn new(list: String, log: Log, click: Option<Click>) -> St {
        St {
            log,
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
            held: click.is_some(),
            click,
            grip: Grip::default(),
            listed: None,
            stirred: None,
            settling: None,
            starts: 0,
            begun: None,
            again: None,
            press: None,
            stir: None,
            nudge: None,
            on_own: false,
            repressed: false,
            down: None,
            pressed: None,
            let_go: false,
            asks: Asks::new(true),
            over: None,
            took: None,
            said: Said::default(),
            taking: Arc::default(),
            off: Arc::default(),
            shown: None,
        }
    }

    fn open(
        list: String,
        log: Log,
        click: Option<Click>,
    ) -> Result<(Connection, EventQueue<St>, St), String> {
        let conn = Connection::connect_to_env()
            .map_err(|e| format!("cannot connect to the Wayland display: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut st = St::new(list, log, click);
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
        st.map(&compositor, &qh)?;
        Ok((conn, queue, st))
    }

    /// Has a new surface come up over the screen, or the output.
    fn map(
        &mut self,
        compositor: &wl_compositor::WlCompositor,
        qh: &QueueHandle<St>,
    ) -> Result<(), String> {
        let surface = compositor.create_surface(qh, ());
        if let Some(shell) = self.layer_shell.clone() {
            use zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity};
            let layer = shell.get_layer_surface(
                &surface,
                None,
                zwlr_layer_shell_v1::Layer::Overlay,
                "floe-drag".into(),
                qh,
                (),
            );
            layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
            layer.set_size(0, 0);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            self.layer = Some(layer);
        } else if let Some(wm) = self.wm.clone() {
            let xs = wm.get_xdg_surface(&surface, qh, ());
            let tl = xs.get_toplevel(qh, ());
            tl.set_title("Floe".into());
            tl.set_app_id("floe".into());
            if self.held {
                tl.set_fullscreen(None);
            } else {
                tl.set_maximized();
            }
            self.toplevel = Some((xs, tl));
            self.grip.counted = self.held;
        } else {
            return Err("the compositor has neither the layer shell nor xdg-shell".into());
        }
        surface.commit();
        self.surface = Some(surface);
        Ok(())
    }

    /// The same again for a drag that did not start, whose surface is out of
    /// the way already.
    fn map_again(&mut self, qh: &QueueHandle<St>) {
        if let Some(s) = self.source.take() {
            s.destroy();
        }
        if let Some(l) = self.layer.take() {
            l.destroy();
        }
        if let Some(s) = self.surface.take() {
            s.destroy();
        }
        self.phase = Phase::Mapping;
        self.again = Some(Instant::now());
        let mapped = match self.compositor.clone() {
            Some(c) => self.map(&c, qh),
            None => Err("no compositor".into()),
        };
        if let Err(e) = mapped {
            (self.log)(format_args!("drag: {e}"));
            self.cancel();
        }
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
        surface.frame(qh, ());
        surface.commit();
    }

    /// The press landed on the surface: starts the drag with its serial and
    /// gets the surface out of the way.
    fn start(&mut self, serial: u32, conn: &Connection, qh: &QueueHandle<St>) {
        let (Some(ddm), Some(device), Some(surface)) =
            (self.ddm.clone(), self.device.clone(), self.surface.clone())
        else {
            return;
        };
        let source = ddm.create_data_source(qh, ());
        source.offer(URI_LIST.into());
        // Neither first nor last: GTK 3 says that it takes the last type of a
        // drag, whichever it asks for.
        if self.layer_shell.is_none() {
            source.offer(BARE.into());
        }
        source.offer(OWN.into());
        source.set_actions(DndAction::Copy | DndAction::Move);
        device.start_drag(Some(&source), &surface, None, serial);
        self.starts += 1;
        conn.display().sync(qh, Started(self.starts));
        self.source = Some(source);
        self.phase = Phase::Starting;
        // At once: sway calls a drag off whose surface goes once it is over
        // it.
        if let Some((xs, tl)) = self.toplevel.take() {
            tl.destroy();
            xs.destroy();
        } else {
            surface.attach(None, 0, 0);
            surface.commit();
        }
    }

    /// The compositor answered after the drag's start, and told of no
    /// button-up before: the drag goes on.
    fn started(&mut self) {
        if self.held {
            (self.log)(format_args!("drag: the press landed; the drag starts here"));
        }
        self.begun = Some(Instant::now());
        self.phase = Phase::Dragging;
    }

    /// Whether the drop that is told now was made before the window under
    /// the cursor could take the drag, and the drag begins again for it (see
    /// [`Grip::again`]): it is over its own surface still, or came over
    /// another just now.
    fn begins_again(&mut self, now: Instant) -> bool {
        self.nudge.is_some()
            && (self.on_own || self.said.just_came(now))
            && self.phase == Phase::Dragging
            && self.press.is_some()
            && !self.off.load(Ordering::SeqCst)
            && self.grip.again()
    }

    /// Puts the drag's button in down, to go up over its target.
    fn hold(&mut self) {
        if let (Some(press), Some(n)) = (&self.press, self.grip.button.and_then(proto_button)) {
            self.down = Some(n);
            press(n, true);
        }
    }

    /// Lets go of the button [`St::hold`] put in, if it did.
    fn let_up(&mut self) {
        if let (Some(press), Some(n)) = (&self.press, self.down.take()) {
            press(n, false);
        }
    }

    fn cancel(&mut self) {
        self.took.get_or_insert(false);
        if let Some(s) = self.source.take() {
            // A destroyed source ends its drag without a drop.
            s.destroy();
        }
        // Closed unanswered: the target reads an empty list.
        self.asks.cancel();
        self.phase = Phase::Done;
    }

    /// The files are in: answers the requests that wait.
    fn ready(&mut self) {
        for fd in self.asks.ready() {
            self.send(fd);
        }
    }

    /// Writes the list to `fd`, on a thread: a slow reader must not hold up
    /// the drag.
    fn send(&self, fd: OwnedFd) {
        let list = self.list.clone();
        let _ = thread::Builder::new()
            .name("drag-send".into())
            .spawn(move || {
                let _ = File::from(fd).write_all(list.as_bytes());
            });
    }

    /// A request for the list: answered now or once the files are in.
    fn asked(&mut self, fd: OwnedFd) {
        match self.asks.ask(fd) {
            Some(fd) => {
                // One that asks at every motion is not stirred forever.
                let old = self.listed.is_none_or(|t| t.elapsed() >= 2 * TAKES_WAIT);
                if old {
                    self.listed = Some(Instant::now());
                }
                self.send(fd);
            }
            None => (self.log)(format_args!(
                "drag: the list is asked for before the files are in; it waits"
            )),
        }
    }
}

/// What is to be done for a button event on the drag surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Do {
    Nothing,
    /// Starts the drag with its serial.
    Start,
    /// Puts the drag's button in down again and starts the drag with that.
    Hold,
}

/// Who holds the drag's button (see the module comment).
#[derive(Debug, Default)]
struct Grip {
    /// On a server where the compositor counts how often a button is down
    /// (GNOME): it tells of the first press and the last release only.
    counted: bool,
    /// The click was asked for: its button-up starts the drag.
    clicked: bool,
    /// evdev code of the drag's button, once known.
    button: Option<u32>,
    /// The button is up but for the one put in, which is to go up once the
    /// drag is over its target.
    gone_up: bool,
    /// On a server whose compositor tells of each button: this one went up
    /// on the surface before the press put in came.
    up_first: Option<u32>,
}

impl Grip {
    /// Button event `code` on the armed surface.
    fn armed(&mut self, code: u32, down: bool) -> Do {
        if self.gone_up {
            // Of the click still, or the press asked for.
            return match down && self.button == Some(code) {
                true => Do::Start,
                false => Do::Nothing,
            };
        }
        if !self.clicked {
            if down {
                self.button = Some(code);
                // Counted, it would not come with the user's button down;
                // nor is that one down that went up here before.
                self.gone_up = self.counted || self.up_first == Some(code);
                return Do::Start;
            }
            return Do::Nothing;
        }
        if self.counted && self.button == Some(code) {
            return if down { Do::Nothing } else { self.up() };
        }
        // The press of the click is let go of right after it: a drag begun
        // on it would drop then.
        if down { Do::Nothing } else { Do::Start }
    }

    /// The same once the drag started, before the compositor answered: it
    /// tells the surface of no button while a drag goes on.
    fn starting(&mut self, code: u32, down: bool) -> Do {
        match !down && self.button == Some(code) {
            true => self.up(),
            false => Do::Nothing,
        }
    }

    fn up(&mut self) -> Do {
        self.gone_up = true;
        Do::Hold
    }

    /// The user's button `code` went up on the armed surface of a server,
    /// where the press put in has yet to come: nobody holds the drag that
    /// one starts.
    fn up_before(&mut self, code: u32) {
        if !self.counted && !self.clicked && !self.gone_up {
            self.up_first = Some(code);
        }
    }

    /// Whether a drag that was dropped before its target could take it
    /// begins again, held by the button put in. Once for a drag.
    fn again(&mut self) -> bool {
        let again = !self.counted && !self.gone_up && self.button.is_some();
        self.gone_up |= again;
        again
    }
}

/// evdev code of button `n` (`proto::BUTTON_*`), if a drag starts with it.
fn evdev(n: u8) -> Option<u32> {
    match n {
        proto::BUTTON_LEFT => Some(0x110),
        proto::BUTTON_RIGHT => Some(0x111),
        proto::BUTTON_MIDDLE => Some(0x112),
        _ => None,
    }
}

/// The button of an evdev code; the other way round of [`evdev`].
fn proto_button(code: u32) -> Option<u8> {
    [
        proto::BUTTON_LEFT,
        proto::BUTTON_RIGHT,
        proto::BUTTON_MIDDLE,
    ]
    .into_iter()
    .find(|n| evdev(*n) == Some(code))
}

/// Requests for the list: answered at once when the files can be read,
/// else kept until they can be ([`Asks::ready`]) or the drag is called off
/// ([`Asks::cancel`], they are dropped unanswered).
struct Asks<T> {
    ready: bool,
    closed: bool,
    waiting: Vec<T>,
}

impl<T> Asks<T> {
    fn new(ready: bool) -> Asks<T> {
        Asks {
            ready,
            closed: false,
            waiting: Vec::new(),
        }
    }

    /// A request: returned when it is to be answered now.
    fn ask(&mut self, t: T) -> Option<T> {
        if self.ready && !self.closed {
            return Some(t);
        }
        if !self.closed {
            self.waiting.push(t);
        }
        None
    }

    /// The files can be read: the requests to answer now.
    fn ready(&mut self) -> Vec<T> {
        self.ready = true;
        std::mem::take(&mut self.waiting)
    }

    /// The drag is called off: the requests that waited go unanswered, and
    /// so do later ones.
    fn cancel(&mut self) {
        self.closed = true;
        self.waiting.clear();
    }
}

/// What the target under the cursor said of the drop, from the drag
/// source's events; see [`DragSink::taking`].
#[derive(Debug, Default)]
struct Said {
    /// It accepts a type of the drag (`target`).
    accepts: Option<bool>,
    /// The compositor chose an action for the drop (`action`).
    acts: Option<bool>,
    /// When the last `target` of none came.
    left: Option<Instant>,
    /// No window is under the cursor (see [`BARE`]).
    bare: bool,
    /// When the last `target` of no type came: of none, or an empty one
    /// (KWin).
    none: Option<Instant>,
}

impl Said {
    fn target(&mut self, mime: Option<&str>, now: Instant) {
        self.bare = mime == Some(BARE);
        self.accepts = Some(mime.is_some());
        if mime.is_none() {
            self.left = Some(now);
        }
        if mime.is_none_or(str::is_empty) {
            self.none = Some(now);
        }
    }

    /// Whether the surface under the cursor, which does not take the drag,
    /// may not have answered yet: the drag came over it less than
    /// [`ANSWER_WAIT`] ago.
    fn just_came(&self, now: Instant) -> bool {
        self.taking(now) != Some(true) && self.none.is_some_and(|t| now < t + ANSWER_WAIT)
    }

    fn action(&mut self, action: DndAction) {
        self.acts = Some(!action.is_empty());
    }

    /// Mutter sends a `target` of none as the drag leaves a surface, so a
    /// drag over the top bar or a bare desktop is told as not taken. It
    /// sends one too as the drag enters a surface, before that surface's
    /// client accepts: for [`ANSWER_WAIT`] after one, a drop not taken yet
    /// is not known, as in the X11 sink until the new target's status.
    fn taking(&self, now: Instant) -> Option<bool> {
        if self.bare {
            return Some(false);
        }
        let takes = match self.accepts? {
            true => self.acts != Some(false),
            false => false,
        };
        if !takes && self.left.is_some_and(|t| now < t + ANSWER_WAIT) {
            return None;
        }
        Some(takes)
    }
}

/// Whether the target under the cursor may yet take a drag it did not take
/// so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settles {
    /// Nothing waits for it: it takes the drag, or had its time.
    Done,
    /// It may, once it is told of a motion.
    Stir,
    /// The same, with no list asked for so long that a button-up does not
    /// wait for it.
    StirOnly,
}

/// See [`Settles`]: the drag goes on since `begun` ago, its list was handed
/// out `listed` ago. Nothing is to take it over a `bare` desktop.
fn settles(taking: Option<bool>, bare: bool, begun: Duration, listed: Option<Duration>) -> Settles {
    if taking == Some(true) || bare {
        return Settles::Done;
    }
    match listed {
        Some(t) if t < TAKES_WAIT => Settles::Stir,
        None if begun < ASKS_WAIT => Settles::Stir,
        None if begun < TAKES_WAIT => Settles::StirOnly,
        _ => Settles::Done,
    }
}

/// Why `begin` gives up on the surface coming under the cursor, if it
/// does: `since_start` after the drag thread started, its surface shown
/// `since_shown` ago (`None`: not yet).
fn not_ready(since_start: Duration, since_shown: Option<Duration>) -> Option<&'static str> {
    match since_shown {
        Some(t) if t >= READY_WAIT => {
            Some("the drag surface is not under the cursor (on a panel or the dock?)")
        }
        Some(_) => None,
        None if since_start >= SHOW_WAIT => Some("the compositor did not show the drag surface"),
        None => None,
    }
}

/// Whether a drag still going `since_start` after the drag thread started is
/// given up: its button-up got lost. Not once it was `dropped`: the target
/// may wait for the files to come in, copy them or ask the user before it
/// says it is done, and calling the drag off would take them away. The
/// compositor tells when the target is gone.
fn lost(since_start: Duration, dropped: bool) -> bool {
    !dropped && since_start >= DRAG_MAX
}

fn run(
    conn: Connection,
    mut queue: EventQueue<St>,
    mut st: St,
    ready: &SyncSender<Result<(), String>>,
    (cmds, wake): (&Receiver<Cmd>, &Wake),
    ended: &mut Told,
    landed: &Kept,
) -> bool {
    let started = Instant::now();
    let mut armed_at = None;
    let mut told = false;
    loop {
        match cmds.try_recv() {
            Ok(Cmd::Cancel) => st.cancel(),
            Ok(Cmd::Ready) => st.ready(),
            Ok(Cmd::Pressed(button)) => {
                st.pressed = Some((button, Instant::now()));
                st.grip.button = st.grip.button.or(evdev(button));
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => st.let_go = true,
        }
        if st.off.load(Ordering::SeqCst) && st.phase != Phase::Done {
            st.cancel();
        }
        if let Some(dropped) = st.over.take() {
            ended.tell(dropped);
        }
        st.taking.set(st.said.taking(Instant::now()));
        if st.phase == Phase::Armed && armed_at.is_none() {
            armed_at = Some(Instant::now());
            told = true;
            let _ = ready.send(Ok(()));
        }
        if !told && let Some(e) = not_ready(started.elapsed(), st.shown.map(|t| t.elapsed())) {
            let _ = ready.send(Err(e.into()));
            break;
        }
        // With the button known to be up the press asked for starts it.
        if st.phase == Phase::Armed
            && !st.grip.clicked
            && !st.grip.gone_up
            && (armed_at.is_some_and(|t| t.elapsed() >= CLICK_AFTER)
                || st.grip.counted && st.pressed.is_some_and(|p| p.1.elapsed() >= CLICK_SOON))
            && let Some(click) = st.click.clone()
        {
            (st.log)(format_args!(
                "drag: the press did not reach the drag surface; a click starts the drag"
            ));
            st.grip.clicked = true;
            click();
        }
        if st.phase == Phase::Dragging && st.down.is_some() {
            if st.taking.get() == Some(true)
                || st.said.bare
                || st.begun.is_some_and(|t| t.elapsed() >= TAKES_WAIT)
            {
                (st.log)(format_args!(
                    "drag: the button went up before it began; it drops here"
                ));
                st.let_up();
            } else if let Some(stir) = &st.stir {
                // KWin takes the surface that is gone for the one under the
                // cursor until the cursor moves.
                stir();
            } else if st.stirred.is_none_or(|t| t.elapsed() >= POLL)
                && let Some(nudge) = &st.nudge
            {
                nudge();
                st.stirred = Some(Instant::now());
            }
        }
        // The user's own button-up, which no one waited for.
        if st.dropped && st.stir.is_none() {
            st.settling = None;
        }
        if st.phase == Phase::Dragging
            && !st.dropped
            && let Some(begun) = st.begun
        {
            let listed = st.listed.map(|t| t.elapsed());
            let settles = settles(st.taking.get(), st.said.bare, begun.elapsed(), listed);
            // The button put in here has its own wait above.
            if settles != Settles::Done
                && st.down.is_none()
                && st.stirred.is_none_or(|t| t.elapsed() >= POLL)
                && let Some(stir) = st.stir.as_ref().or(st.nudge.as_ref())
            {
                stir();
                st.stirred = Some(Instant::now());
            }
            // On a server the core lets go of that very button next.
            let own_wait = st.stir.is_none() && st.down.is_some();
            if settles != Settles::Stir && !own_wait {
                st.settling = None;
            }
        }
        if st.phase == Phase::Armed
            && !st.held
            && !st.let_go
            && !st.repressed
            && !st.grip.gone_up
            && let Some((button, at)) = st.pressed
            && at.elapsed() >= CLICK_AFTER
            && let Some(press) = st.press.clone()
        {
            (st.log)(format_args!(
                "drag: the press did not reach the drag surface (a menu open there?); \
                 it goes in again"
            ));
            st.repressed = true;
            for down in [false, true] {
                press(button, down);
            }
        }
        if st.phase == Phase::Mapping
            && (st.again.is_some() || st.shown.is_some())
            && st.stirred.is_none_or(|t| t.elapsed() >= POLL)
            && let Some(stir) = &st.stir
        {
            // sway tells the new surface of the cursor once it moves, and it
            // may be at rest: a drag thrown at a client, or one whose files
            // the server came to know of only then.
            stir();
            st.stirred = Some(Instant::now());
        }
        if st.phase == Phase::Mapping && st.again.is_some_and(|t| t.elapsed() >= READY_WAIT) {
            (st.log)(format_args!(
                "drag: the button went up before it began, and it could not begin again"
            ));
            st.took = Some(false);
            break;
        }
        // From when it began again, if it did.
        let armed = armed_at.max(st.again.filter(|_| armed_at.is_some()));
        if armed.is_some_and(|t| t.elapsed() >= PRESS_WAIT) && st.phase == Phase::Armed {
            (st.log)(format_args!(
                "drag: the button-down did not come; drag called off"
            ));
            st.took = Some(false);
            break;
        }
        if st.phase == Phase::Dragging && lost(started.elapsed(), st.dropped) {
            (st.log)(format_args!(
                "drag: still going after 10 minutes; called off"
            ));
            st.cancel();
        }
        if st.phase == Phase::Done {
            break;
        }
        match queue.dispatch_pending(&mut st) {
            // On KWin, where the server's capture goes on until the press is
            // to go in: what they changed is looked at before the wait, not
            // after it.
            Ok(n) if n > 0 && st.nudge.is_some() => continue,
            Ok(_) => {}
            Err(e) => {
                (st.log)(format_args!("drag: Wayland: {e}"));
                break;
            }
        }
        if let Err(e) = exchange(&conn, &queue, Some(wake), Some(POLL)) {
            (st.log)(format_args!("drag: Wayland connection lost: {e}"));
            break;
        }
    }
    st.let_up();
    if let Some(took) = st.took {
        landed.landed(took);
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
    told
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
    wl_surface::WlSurface,
    wl_seat::WlSeat,
    wl_data_device_manager::WlDataDeviceManager,
    wl_data_offer::WlDataOffer,
    zwlr_layer_shell_v1::ZwlrLayerShellV1
);

// Each buffer is drawn once: let go of by the compositor, it is of no more
// use, and undestroyed it would stay there, with its memory, until the
// connection closes. The surface keeps what it shows.
impl Dispatch<wl_buffer::WlBuffer, ()> for St {
    fn event(
        _: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        ev: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = ev {
            buffer.destroy();
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for St {
    fn event(
        st: &mut Self,
        _: &wl_data_device::WlDataDevice,
        ev: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match ev {
            // Offers made to Floe itself (its own drag passing over the
            // surface before it is unmapped, the clipboard) are not taken.
            wl_data_device::Event::DataOffer { id } => id.destroy(),
            wl_data_device::Event::Enter { surface, .. } => {
                st.on_own = st.surface.as_ref() == Some(&surface);
            }
            wl_data_device::Event::Leave => st.on_own = false,
            _ => {}
        }
    }

    event_created_child!(St, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_callback::WlCallback, ()> for St {
    fn event(
        st: &mut Self,
        _: &wl_callback::WlCallback,
        ev: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = ev {
            st.shown.get_or_insert_with(Instant::now);
        }
    }
}

/// Of the callback after a drag's start: which one.
struct Started(u32);

impl Dispatch<wl_callback::WlCallback, Started> for St {
    fn event(
        st: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        started: &Started,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if st.phase == Phase::Starting && started.0 == st.starts {
            st.started();
        }
    }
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
            if matches!(st.phase, Phase::Mapping | Phase::Armed) {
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
                if matches!(st.phase, Phase::Mapping | Phase::Armed) {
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
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match ev {
            wl_pointer::Event::Enter { surface, .. }
                if st.phase == Phase::Mapping && st.surface.as_ref() == Some(&surface) =>
            {
                st.phase = Phase::Armed;
                if st.grip.gone_up {
                    st.hold();
                }
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: WEnum::Value(state),
                ..
            } if BUTTONS.contains(&button) => {
                let down = state == wl_pointer::ButtonState::Pressed;
                if st.nudge.is_some() && st.phase == Phase::Armed && !down {
                    st.grip.up_before(button);
                }
                let act = match st.phase {
                    Phase::Armed => st.grip.armed(button, down),
                    Phase::Starting => st.grip.starting(button, down),
                    _ => Do::Nothing,
                };
                if act != Do::Nothing && st.off.load(Ordering::SeqCst) {
                    st.cancel();
                    return;
                }
                match act {
                    Do::Nothing => {}
                    Do::Start => {
                        if st.grip.gone_up && st.down.is_none() {
                            // The core put it in.
                            st.down = proto_button(button);
                        }
                        st.start(serial, conn, qh);
                    }
                    Do::Hold => {
                        if st.phase == Phase::Starting {
                            // Held once the new one is under the cursor.
                            st.map_again(qh);
                        } else {
                            st.hold();
                        }
                    }
                }
            }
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
        qh: &QueueHandle<Self>,
    ) {
        if st.source.as_ref() != Some(source) {
            // Of a drag that did not start: KWin calls that one off right
            // after the button-up it is known by.
            return;
        }
        match ev {
            wl_data_source::Event::Send { mime_type, fd } => {
                if mime_type == URI_LIST {
                    st.asked(fd);
                }
            }
            wl_data_source::Event::Target { mime_type } => {
                st.said.target(mime_type.as_deref(), Instant::now());
                st.taking.set(st.said.taking(Instant::now()));
            }
            wl_data_source::Event::Action {
                dnd_action: WEnum::Value(action),
            } => {
                st.said.action(action);
                st.taking.set(st.said.taking(Instant::now()));
            }
            wl_data_source::Event::DndDropPerformed if st.begins_again(Instant::now()) => {
                (st.log)(format_args!(
                    "drag: let go before the window under the cursor could take it; it begins again"
                ));
                st.on_own = false;
                st.said = Said::default();
                st.map_again(qh);
            }
            wl_data_source::Event::DndDropPerformed => {
                st.dropped = true;
                st.over = Some(true);
            }
            wl_data_source::Event::DndFinished => {
                st.finished = true;
                // GNOME ends a drop over nothing so too (see `BARE`).
                let took = st.dropped || !st.said.bare;
                if took {
                    (st.log)(format_args!("drag: dropped; the target took it"));
                } else {
                    (st.log)(format_args!("{NO_DROP}"));
                    st.over = Some(false);
                    st.asks.cancel();
                }
                st.took = Some(took);
                source.destroy();
                st.source = None;
                st.phase = Phase::Done;
            }
            wl_data_source::Event::Cancelled => {
                if !st.finished {
                    (st.log)(format_args!(
                        "{}",
                        if st.dropped {
                            "drag: the drop target declined it"
                        } else {
                            NO_DROP
                        }
                    ));
                }
                st.over = Some(st.dropped);
                st.took.get_or_insert(false);
                st.asks.cancel();
                source.destroy();
                st.source = None;
                st.phase = Phase::Done;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn a_dropped_drag_is_never_given_up() {
        assert!(!lost(DRAG_MAX - Duration::from_secs(1), false));
        assert!(lost(DRAG_MAX, false), "its button-up got lost");
        assert!(!lost(DRAG_MAX, true), "the target is at it");
        assert!(!lost(DRAG_MAX * 100, true));
    }

    #[test]
    fn a_target_has_its_time_to_take_a_drag() {
        let ms = Duration::from_millis;
        let none = Some(false);
        // It did not ask for the list: a button-up waits a little for it.
        assert_eq!(settles(None, false, ms(0), None), Settles::Stir);
        assert_eq!(settles(none, false, ASKS_WAIT - ms(1), None), Settles::Stir);
        assert_eq!(settles(none, false, ASKS_WAIT, None), Settles::StirOnly);
        assert_eq!(settles(none, false, TAKES_WAIT, None), Settles::Done);
        // With no window there, nothing is waited for.
        assert_eq!(settles(none, true, ms(0), None), Settles::Done);
        // It has the list, and may take the drag at the next motion, one it
        // came over long after it began too.
        for begun in [ms(100), ms(9000)] {
            assert_eq!(settles(none, false, begun, Some(ms(0))), Settles::Stir);
            assert_eq!(settles(none, false, begun, Some(TAKES_WAIT)), Settles::Done);
            assert_eq!(
                settles(Some(true), false, begun, Some(ms(0))),
                Settles::Done
            );
        }
    }

    #[test]
    fn the_wait_for_the_cursor_starts_once_the_surface_is_shown() {
        let ms = Duration::from_millis;
        // Not shown yet: waits up to SHOW_WAIT.
        assert_eq!(not_ready(ms(1500), None), None);
        assert!(not_ready(SHOW_WAIT, None).is_some_and(|e| e.contains("did not show")));
        // Shown late, by a busy compositor: the pointer still has its time.
        assert_eq!(not_ready(ms(1500), Some(ms(300))), None);
        assert!(
            not_ready(ms(1500), Some(READY_WAIT))
                .is_some_and(|e| e.contains("not under the cursor"))
        );
    }

    #[test]
    fn a_drag_called_off_ends_at_once() {
        let mut took = Vec::new();
        for i in 0..20 {
            // A compositor that says nothing.
            let (ours, _theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            let conn = match Connection::from_socket(ours) {
                Err(e @ wayland_client::ConnectError::NoWaylandLib) => {
                    eprintln!("no libwayland-client here ({e}): test skipped");
                    return;
                }
                c => c.unwrap(),
            };
            let queue = conn.new_event_queue();
            let st = St::new(String::new(), |_| {}, None);
            let (ready, _begun) = mpsc::sync_channel(1);
            let (tx, rx, wake) = Cmds::new().unwrap();
            let drag = thread::spawn(move || {
                run(
                    conn,
                    queue,
                    st,
                    &ready,
                    (&rx, &wake),
                    &mut Told(None),
                    &Kept::default(),
                );
                Instant::now()
            });
            thread::sleep(Duration::from_millis(30 + i));
            let told = Instant::now();
            tx.send(Cmd::Cancel);
            took.push(drag.join().unwrap().saturating_duration_since(told));
        }
        took.sort();
        eprintln!("called off to over: {took:?}");
        assert!(took[10] < Duration::from_millis(5), "{took:?}");
    }

    #[test]
    fn the_cursor_is_moved_while_a_shown_surface_waits_for_it() {
        // sway tells a new surface of the cursor only once the cursor moves:
        // at rest after a throw, no drag began.
        let stirred_in = |shown: Option<Instant>| {
            // A compositor that says nothing.
            let (ours, _theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            let conn = match Connection::from_socket(ours) {
                Err(e @ wayland_client::ConnectError::NoWaylandLib) => {
                    eprintln!("no libwayland-client here ({e}): test skipped");
                    return None;
                }
                c => c.unwrap(),
            };
            let queue = conn.new_event_queue();
            let stirs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut st = St::new(String::new(), |_| {}, None);
            assert!(st.phase == Phase::Mapping);
            st.shown = shown;
            let n = stirs.clone();
            st.stir = Some(Arc::new(move || {
                n.fetch_add(1, Ordering::SeqCst);
            }));
            let (ready, _begun) = mpsc::sync_channel(1);
            let (tx, rx, wake) = Cmds::new().unwrap();
            let drag = thread::spawn(move || {
                run(
                    conn,
                    queue,
                    st,
                    &ready,
                    (&rx, &wake),
                    &mut Told(None),
                    &Kept::default(),
                );
            });
            thread::sleep(Duration::from_millis(300));
            tx.send(Cmd::Cancel);
            drag.join().unwrap();
            Some(stirs.load(Ordering::SeqCst))
        };
        // Not before it is there: a move then is lost.
        let Some(before) = stirred_in(None) else {
            return;
        };
        assert_eq!(before, 0);
        // Again and again until the compositor says so, but not every round.
        let n = stirred_in(Some(Instant::now())).unwrap();
        assert!((2..=16).contains(&n), "stirred {n} times in 300 ms");
    }

    #[test]
    fn the_list_waits_for_the_files() {
        // Ready from the start (a client, or a copy that drops at once).
        let mut a = Asks::new(true);
        assert_eq!(a.ask(1), Some(1));
        // Not yet: kept, answered all at once, then answered at once.
        let mut a = Asks::new(false);
        assert_eq!(a.ask(1), None);
        assert_eq!(a.ask(2), None);
        assert_eq!(a.ready(), [1, 2]);
        assert_eq!(a.ready(), Vec::<i32>::new(), "answered once");
        assert_eq!(a.ask(3), Some(3));
        // Called off: what waited and what comes later go unanswered.
        let mut a = Asks::new(false);
        assert_eq!(a.ask(1), None);
        a.cancel();
        assert_eq!(a.ask(2), None);
        assert_eq!(a.ready(), Vec::<i32>::new());
        assert_eq!(a.ask(3), None);
    }

    #[test]
    fn a_target_takes_the_drop_once_it_accepts_with_an_action() {
        let t = Instant::now();
        let later = t + ANSWER_WAIT;
        let mut s = Said::default();
        assert_eq!(s.taking(t), None, "nothing said yet");
        // The drag left Floe's own surface: no target yet.
        s.target(None, t);
        assert_eq!(s.taking(later), Some(false));
        // A window that takes files.
        s.action(DndAction::Copy);
        s.target(Some(URI_LIST), later);
        assert_eq!(s.taking(later), Some(true));
        // It accepts, but no action was agreed: no drop.
        s.action(DndAction::empty());
        assert_eq!(s.taking(later), Some(false));
        s.action(DndAction::Move);
        assert_eq!(s.taking(later), Some(true));
        // The top bar or a bare desktop.
        s.target(None, later);
        assert_eq!(s.taking(later + ANSWER_WAIT), Some(false));
        // A compositor that tells no action (a version 1 source).
        let mut s = Said::default();
        s.target(Some(URI_LIST), t);
        assert_eq!(s.taking(t), Some(true));
    }

    #[test]
    fn a_target_just_entered_is_waited_for() {
        let t = Instant::now();
        let soon = t + ANSWER_WAIT / 2;
        let mut s = Said::default();
        s.action(DndAction::Copy);
        s.target(Some(URI_LIST), t);
        // Mutter's none as the drag enters another window: not known
        // until that window answers or the wait is over.
        s.target(None, t);
        assert_eq!(s.taking(t), None);
        assert_eq!(s.taking(soon), None);
        assert_eq!(s.taking(t + ANSWER_WAIT), Some(false));
        // The new window accepts within the wait: taken at once.
        s.target(Some(URI_LIST), soon);
        assert_eq!(s.taking(soon), Some(true));
        // It accepts with no action: not known within the wait, refused
        // after it.
        s.target(None, t);
        s.action(DndAction::empty());
        s.target(Some(URI_LIST), soon);
        assert_eq!(s.taking(soon), None);
        assert_eq!(s.taking(t + ANSWER_WAIT), Some(false));
        // From a window that refused: the none of the next one waits too.
        let mut s = Said::default();
        s.target(None, t);
        assert_eq!(s.taking(t + ANSWER_WAIT), Some(false));
        let next = t + ANSWER_WAIT * 3;
        s.target(None, next);
        assert_eq!(s.taking(next + ANSWER_WAIT / 2), None);
        assert_eq!(s.taking(next + ANSWER_WAIT), Some(false));
    }

    #[test]
    fn each_drag_tells_of_itself_after_a_newer_one_began() {
        let got = Arc::new(Mutex::new(Vec::new()));
        let (e, c, p) = (got.clone(), got.clone(), got.clone());
        let held = Held {
            drag: Arc::new(AtomicU64::new(1)),
            ended: Arc::new(move |id, d| e.lock().unwrap().push((id, Some(d)))),
            click: Arc::new(move |id| c.lock().unwrap().push((id, None))),
            press: Arc::new(move |id, _, down| p.lock().unwrap().push((id, Some(down)))),
            nudge: None,
        };
        let (ended, (click, press)) = held.of_drag();
        held.drag.store(2, Ordering::Release);
        let (newer, _) = held.of_drag();
        click();
        press(1, true);
        ended(false);
        newer(true);
        assert_eq!(
            *got.lock().unwrap(),
            [
                (1, None),
                (1, Some(true)),
                (1, Some(false)),
                (2, Some(true))
            ]
        );
    }

    #[test]
    fn a_drag_let_go_before_it_began_starts_with_the_press_put_in() {
        const LEFT: u32 = 0x110;
        const MIDDLE: u32 = 0x112;
        let grip = |counted, clicked| Grip {
            counted,
            clicked,
            button: clicked.then_some(LEFT),
            gone_up: false,
            up_first: None,
        };
        // On a client or KWin: the user's button-up drops it.
        let mut g = grip(false, false);
        assert_eq!(g.armed(LEFT, false), Do::Nothing);
        assert_eq!(g.armed(LEFT, true), Do::Start);
        assert!(!g.gone_up);
        // It came before the drag's start did.
        assert_eq!(g.starting(MIDDLE, false), Do::Nothing);
        assert_eq!(g.starting(LEFT, false), Do::Hold);
        assert_eq!(g.armed(LEFT, true), Do::Start);
        assert!(g.gone_up);
        // The click there: its button-up starts it.
        let mut g = grip(false, true);
        assert_eq!(g.armed(LEFT, true), Do::Nothing);
        assert_eq!(g.armed(LEFT, false), Do::Start);

        // GNOME, held by the user still.
        let mut g = grip(true, true);
        assert_eq!(g.armed(MIDDLE, true), Do::Nothing);
        assert_eq!(g.armed(MIDDLE, false), Do::Start);
        assert!(!g.gone_up);
        assert_eq!(g.starting(LEFT, false), Do::Hold, "just before");
        // Let go before the click, or during it.
        for first in [&[][..], &[true]] {
            let mut g = grip(true, true);
            for down in first {
                assert_eq!(g.armed(MIDDLE, *down), Do::Nothing);
            }
            assert_eq!(g.armed(LEFT, false), Do::Hold);
            assert_eq!(g.armed(MIDDLE, true), Do::Nothing);
            assert_eq!(g.armed(MIDDLE, false), Do::Nothing, "nobody holds it");
            assert_eq!(g.armed(LEFT, true), Do::Start);
        }
        // Let go before the press went in: that one reaches the surface.
        let mut g = grip(true, false);
        assert_eq!(g.armed(LEFT, true), Do::Start);
        assert!(g.gone_up);
        // The core lets go of it right away, knowing of the button-up
        // already: that drag did not begin either.
        assert_eq!(g.starting(MIDDLE, false), Do::Nothing);
        assert_eq!(g.starting(LEFT, false), Do::Hold);
        assert_eq!(g.armed(LEFT, true), Do::Start);
        // Late, with the click on its way: its let go comes next.
        let mut g = grip(true, true);
        assert_eq!(g.armed(LEFT, true), Do::Nothing);
        assert_eq!(g.armed(LEFT, false), Do::Hold);
    }

    #[test]
    fn a_servers_drag_let_go_before_its_press_came_is_held_by_that_press() {
        const LEFT: u32 = 0x110;
        const RIGHT: u32 = 0x111;
        // KWin: the user's button-up reaches the surface, and the press put
        // in comes after it.
        let mut g = Grip::default();
        g.up_before(LEFT);
        assert_eq!(g.armed(LEFT, true), Do::Start);
        assert!(g.gone_up, "nobody else holds it");
        // Another button's.
        let mut g = Grip::default();
        g.up_before(RIGHT);
        assert_eq!(g.armed(LEFT, true), Do::Start);
        assert!(!g.gone_up);
        // GNOME tells of the last release only, and a click has its own.
        for (counted, clicked) in [(true, false), (false, true)] {
            let mut g = Grip {
                counted,
                clicked,
                ..Grip::default()
            };
            g.up_before(LEFT);
            assert_eq!(g.up_first, None);
        }

        // Dropped on its own surface: it begins again, once, held by the
        // press asked for.
        let mut g = Grip::default();
        assert!(!g.again(), "no press came");
        assert_eq!(g.armed(LEFT, true), Do::Start);
        assert!(g.again() && g.gone_up);
        assert!(!g.again());
        assert_eq!(g.armed(LEFT, false), Do::Nothing);
        assert_eq!(g.armed(LEFT, true), Do::Start);
        let mut g = Grip {
            counted: true,
            button: Some(LEFT),
            ..Grip::default()
        };
        assert!(!g.again());

        let mut st = St::new(String::new(), |_| {}, Some(Arc::new(|| {})));
        st.press = Some(Arc::new(|_, _| {}));
        st.phase = Phase::Dragging;
        st.grip.button = Some(LEFT);
        st.on_own = true;
        assert!(!st.begins_again(Instant::now()), "not on KWin");
        st.on_own = false;
        st.nudge = Some(Arc::new(|| {}));
        st.grip.button = Some(LEFT);
        let now = Instant::now();
        assert!(!st.begins_again(now), "over a window: the user's drop");
        st.on_own = true;
        assert!(st.begins_again(now));
        assert!(!st.begins_again(now));
        // Over a window that had no time to answer; KWin tells of no type
        // with an empty one.
        for none in [None, Some("")] {
            st.grip = Grip {
                button: Some(LEFT),
                ..Grip::default()
            };
            st.on_own = false;
            st.said.target(none, now);
            st.said.action(DndAction::empty());
            assert!(!st.begins_again(now + ANSWER_WAIT), "it had");
            assert!(st.begins_again(now + ANSWER_WAIT / 2));
        }
        st.grip.gone_up = false;
        st.said.target(Some(URI_LIST), now);
        st.said.action(DndAction::Copy);
        assert!(!st.begins_again(now), "taken");
    }

    #[test]
    fn what_an_event_changed_is_looked_at_before_the_wait() {
        use std::io::Write as _;
        let mut least = Duration::MAX;
        for _ in 0..5 {
            let (ours, mut theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            let conn = match Connection::from_socket(ours) {
                Err(e @ wayland_client::ConnectError::NoWaylandLib) => {
                    eprintln!("no libwayland-client here ({e}): test skipped");
                    return;
                }
                c => c.unwrap(),
            };
            let queue = conn.new_event_queue();
            let mut st = St::new(String::new(), |_| {}, None);
            let (settling, settled) = mpsc::channel();
            // The compositor has yet to answer after the drag's start; its
            // target takes it.
            st.phase = Phase::Starting;
            st.starts = 1;
            st.said.target(Some(URI_LIST), Instant::now());
            st.said.action(DndAction::Copy);
            st.settling = Some(settling);
            st.nudge = Some(Arc::new(|| {}));
            let answer = conn.display().sync(&queue.handle(), Started(1));
            let (ready, _begun) = mpsc::sync_channel(1);
            let (tx, rx, wake) = Cmds::new().unwrap();
            let drag = thread::spawn(move || {
                run(
                    conn,
                    queue,
                    st,
                    &ready,
                    (&rx, &wake),
                    &mut Told(None),
                    &Kept::default(),
                );
            });
            thread::sleep(3 * POLL);
            assert_eq!(settled.try_recv(), Err(mpsc::TryRecvError::Empty));
            // `wl_callback.done`.
            let done = [answer.id().protocol_id(), 12 << 16, 0].map(u32::to_ne_bytes);
            let t = Instant::now();
            theirs.write_all(&done.concat()).unwrap();
            let told: Result<(), _> = settled.recv_timeout(Duration::from_secs(5));
            assert_eq!(told, Err(mpsc::RecvTimeoutError::Disconnected));
            least = least.min(t.elapsed());
            tx.send(Cmd::Cancel);
            drag.join().unwrap();
            if least < POLL / 2 {
                break;
            }
        }
        // Not a wait later, with nothing more to come: a press that waits
        // for the surface goes in that much later.
        assert!(least < POLL / 2, "{least:?}");
    }

    #[test]
    fn a_servers_button_up_waits_until_the_drag_is_taken() {
        let settled_after = |set: fn(&mut St)| {
            // A compositor that says nothing.
            let (ours, _theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            let conn = match Connection::from_socket(ours) {
                Err(e @ wayland_client::ConnectError::NoWaylandLib) => {
                    eprintln!("no libwayland-client here ({e}): test skipped");
                    return None;
                }
                c => c.unwrap(),
            };
            let queue = conn.new_event_queue();
            let mut st = St::new(String::new(), |_| {}, None);
            let (settling, settled) = mpsc::channel();
            st.phase = Phase::Dragging;
            st.begun = Some(Instant::now());
            st.settling = Some(settling);
            set(&mut st);
            let (ready, _begun) = mpsc::sync_channel(1);
            let (tx, rx, wake) = Cmds::new().unwrap();
            let drag = thread::spawn(move || {
                run(
                    conn,
                    queue,
                    st,
                    &ready,
                    (&rx, &wake),
                    &mut Told(None),
                    &Kept::default(),
                );
            });
            let t = Instant::now();
            let told: Result<(), _> = settled.recv_timeout(Duration::from_secs(5));
            assert_eq!(told, Err(mpsc::RecvTimeoutError::Disconnected));
            let took = t.elapsed();
            tx.send(Cmd::Cancel);
            drag.join().unwrap();
            Some(took)
        };
        // Nothing asks for the list.
        let Some(asked) = settled_after(|_| {}) else {
            return;
        };
        assert!(asked >= ASKS_WAIT - POLL && asked < TAKES_WAIT, "{asked:?}");
        // Taken, or dropped by the user's button-up, which was never held.
        let taken = settled_after(|st| {
            st.said.target(Some(URI_LIST), Instant::now());
            st.said.action(DndAction::Copy);
        });
        assert!(taken.unwrap() < ASKS_WAIT / 2, "{taken:?}");
        let dropped = settled_after(|st| st.dropped = true);
        assert!(dropped.unwrap() < ASKS_WAIT / 2, "{dropped:?}");
    }

    #[test]
    fn no_click_goes_in_for_a_drag_that_begins_again() {
        let clicks_in = |gone_up| {
            // A compositor that says nothing.
            let (ours, _theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            let conn = match Connection::from_socket(ours) {
                Err(e @ wayland_client::ConnectError::NoWaylandLib) => {
                    eprintln!("no libwayland-client here ({e}): test skipped");
                    return None;
                }
                c => c.unwrap(),
            };
            let queue = conn.new_event_queue();
            let clicks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let n = clicks.clone();
            let click: Click = Arc::new(move || {
                n.fetch_add(1, Ordering::SeqCst);
            });
            let mut st = St::new(String::new(), |_| {}, Some(click));
            st.phase = Phase::Armed;
            st.grip = Grip {
                counted: true,
                clicked: false,
                button: evdev(proto::BUTTON_LEFT),
                gone_up,
                up_first: None,
            };
            st.pressed = Some((proto::BUTTON_LEFT, Instant::now()));
            let (ready, _begun) = mpsc::sync_channel(1);
            let (tx, rx, wake) = Cmds::new().unwrap();
            let drag = thread::spawn(move || {
                run(
                    conn,
                    queue,
                    st,
                    &ready,
                    (&rx, &wake),
                    &mut Told(None),
                    &Kept::default(),
                );
            });
            thread::sleep(CLICK_SOON * 3);
            tx.send(Cmd::Cancel);
            drag.join().unwrap();
            Some(clicks.load(Ordering::SeqCst))
        };
        // The user holds the button down: GNOME takes no second press.
        let Some(held) = clicks_in(false) else {
            return;
        };
        assert_eq!(held, 1);
        assert_eq!(clicks_in(true), Some(0));
    }

    #[test]
    fn the_buttons_of_a_drag_have_codes_both_ways() {
        for code in BUTTONS {
            assert_eq!(proto_button(code).and_then(evdev), Some(code));
        }
        assert_eq!(proto_button(0x113), None);
    }

    #[test]
    fn how_a_drag_ended_is_told_once() {
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        let mut told = Told(Some(Arc::new(move |d| g.lock().unwrap().push(d))));
        told.tell(true);
        told.tell(false);
        assert_eq!(*got.lock().unwrap(), [true]);
        // A sink with nobody to tell (a client).
        let mut none = Told(None);
        none.tell(false);
    }
}
