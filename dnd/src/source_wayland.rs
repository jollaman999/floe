//! File drag source in a Wayland session: transparent drop target strips
//! along the borders that lead to clients, taking `wl_data_device` drags.
//!
//! Where the compositor has the layer shell (KDE Plasma, wlroots) each border
//! gets an overlay layer surface `STRIP` pixels thick. Elsewhere (GNOME) the
//! strips are X windows on Xwayland ([`X11Source::on_xwayland`]): a toplevel
//! of Floe would show in GNOME's dock while it is up. Without Xwayland a
//! client cannot place a window, so one transparent maximized toplevel holds
//! the strips in its input region along its own borders: those are the work
//! area's, so a strip lies next to the dock or the top bar rather than on the
//! screen edge behind them. A drag reaches it on the way to the edge and
//! still has the dock to cross, so these strips are `PANEL_STRIP` thick (a
//! drag moving several pixels at a time still lands on one) and a drag that
//! leaves one toward the edge counts as over it for `PANEL_GRACE`.
//!
//! A drag that leaves a strip counts as over it for a while
//! (`LEAVE_GRACE`), and one called off on it leaves it just the same. The
//! compositor gives no pointer events during a drag, so the plain pointer
//! coming onto a strip meanwhile ends that. With the button still held after
//! Escape it does not come (KWin 6.6, mutter 50). So on a server the source
//! is asked for its list again as long as the grace lasts (`ASK_EVERY`): one
//! whose drag was called off is gone, and the compositor closes the pipe with
//! nothing in it. An Escape pressed shortly before the cursor crosses may be
//! come to only after: a drag that went over is asked the same way for
//! `ASK_FOR`, and the client calls it off too once it is gone.
//!
//! KWin looks at what is under a drag only as the pointer moves: one that
//! starts when the cursor already rests on a strip, or that reached the edge
//! before the strip took input, is not told of. On a client the pointer is
//! moved to where it is already then, for a while ([`Rest`]).
//!
//! A layer surface goes with its monitor. When the monitors change, or the
//! compositor closed a strip, the layer strips are placed again, numbered as
//! the monitors are then.
//!
//! When a drag that offers `text/uri-list` enters a strip, the list is read
//! (`receive`, before any drop and also while the input capture holds the
//! pointer) and its local paths go to the hub. A drop on a strip is never
//! taken: the offer is destroyed unfinished, so the drag source gets
//! `cancelled`. After the drag crossed to a client the strip declines it.
//! The compositor still holds that drag when the cursor comes back (the
//! button-up went to the client), so [`DragSource::end_drag`] makes the
//! surfaces (on GNOME a second toplevel, see below) take input everywhere
//! for a while: the stale drag stays on Floe
//! and the next button-up ends it declined instead of dropping the files on
//! whatever is under the cursor. They shrink back as soon as that drag ends
//! or the plain pointer (no drag) shows up on them. That button-up is the
//! one of the first click back here, which does nothing else, and KWin gives
//! them none at all: so a [`StaleEscape`] ends that drag with Escape as soon
//! as it is seen with the cursor here. On GNOME the cover may be told of it
//! on a client too, where no key is to go in.
//!
//! On GNOME the capture cannot see the held button, so a drag that is not
//! over a strip any more when the cursor reaches the edge crosses as a plain
//! cursor, and its files stay here. The compositor's drag lives on all the
//! same, so when the cursor crosses with a file drag seen on the strips
//! shortly before (`RECENT`) and not carried, the toplevel sweeps as after a
//! carried drag. Its sweep lasts while the cursor is on a client, and a
//! stale drag that leaves it (over the dock or the top bar) does not end it.
//!
//! GNOME puts a toplevel above the other windows when it is mapped and
//! gives it the keyboard focus (once a drag going on ends), and a client
//! cannot ask for less. So the toplevel with the strips is mapped once, and
//! a sweep maps a second one, the cover, with input everywhere: it comes up
//! above the windows where the stale drag may be let go. When the sweep
//! ends the cover is destroyed, and GNOME gives the focus back to the
//! window that had it (and raises it), as when any window closes. The
//! strips stay below the windows clicked since they were mapped. Where they
//! still lie above a window (right after they are mapped) or on the bare
//! desktop, the plain pointer (no drag) coming onto a strip opens a hole in
//! them around it (`HOLE`), so a click there goes to what is below, not to
//! Floe.
//!
//! GNOME looks again at which surface is under the pointer when the
//! pointer moves, a button is pressed or something on the screen moves,
//! but not when an input region changes, and not at all while the pointer
//! is on the toplevel: nothing lies above it. So a 1 x 1 subsurface of the
//! toplevel that takes no input moves by a pixel with each change of the
//! hole: the pointer goes through at once. A window below the toplevel
//! gets the pointer looked at again with each event, so the hole stays as
//! long as the pointer may be in it: a press there would go to the strips
//! once it closed. A ring (`RING`) around the hole takes input too: the
//! plain pointer on it or on the strips beside the hole left the hole,
//! and a drag on it is on its way to the strips. Either closes the hole
//! (the pointer on the strips opens it again there), and so does the
//! cursor crossing to a client. The hole is only as wide as the strip
//! (and `HOLE_EDGE`), so the ring lies right next to the strip, in front
//! of a window that is a little away from it.
//!
//! On a client ([`WaylandSource::holding`]) the server's engine holds the
//! cursor at a border while a button is down, until a file drag is reported
//! there, and puts the button-up in right after the crossing, over the
//! strip that declines it, so the drag ends there and its program gets
//! `cancelled`: nothing sweeps and no Escape goes in. The strip still takes
//! that drag for a copy ([`answer`]): the button-up drops it there and the
//! offer goes unfinished, rather than ending it as a drag no one took, whose
//! icon GNOME flies back to where the drag started. So that the button-up
//! finds the drag declined, [`DragSource::crossed`] returns once the
//! compositor answered a sync sent after the decline. The strips take input
//! only while a drag may be on its way to them ([`OnFiles::near`]: a button
//! held near the border) and for `LINGER` after, so the screen edge stays
//! clickable otherwise. A drag that left them still counts as over them
//! while the button is held near the border: the engine holds the cursor
//! there, past the strip (over the dock, say), until it crosses. On GNOME the toplevel is mapped only then: mapped
//! anew, it comes up above the windows, where the drag reaches it even over
//! a maximized file manager, and it takes the keyboard focus only once that
//! drag ends (GNOME gives it back to the window that had it when it is
//! destroyed). The drag the client's own sink starts may pass over the
//! strips, so the source catches up ([`DragSource::catches_up`]): it answers
//! once the compositor's events sent before the catch-up (a `wl_display`
//! sync) and the file list read for the drag over the strips are handled.

use std::fs::File;
use std::io::{ErrorKind, PipeReader, Read};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clip::portal::{FILES_MAX, list_too_long};
use proto::wake::{self, Wake};
use rustix::event::{PollFd, PollFlags, Timespec};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_subcompositor,
    wl_subsurface, wl_surface,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, event_created_child,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::source::{DECLINE_WAIT, DragSource, Edge, OnFiles, Rest, late_for};
use crate::source_mac::edge_screens;
use crate::source_x11::{STRIP, X11Source, parse_uri_list};
use crate::{Log, Rect as Monitor, Side};

const URI_LIST: &str = "text/uri-list";
/// How often the drag thread looks at what no event tells of while a drag
/// is over the strips or may come to them ([`St::rest`]).
const POLL: Duration = Duration::from_millis(20);
/// How long a drag that left a strip still counts as over it: on its way
/// to a screen edge behind the dock or a panel, it leaves the strip before
/// it reaches the edge where the capture starts.
const LEAVE_GRACE: Duration = Duration::from_millis(400);
/// How thick the toplevel's strips are. They lie at the work area's
/// borders, next to the dock: a drag coming at the edge a few pixels per
/// event would step over a thinner one. A click there goes through them
/// (see the module comment).
const PANEL_STRIP: i32 = 16;
/// [`LEAVE_GRACE`] for a drag that leaves a toplevel strip toward the
/// border: it still has the dock to cross, a pixel or two per event when
/// slow (a 67 pixel dock at 1 pixel per 16 ms takes 1.1 s).
const PANEL_GRACE: Duration = Duration::from_millis(1500);
/// How often the source of a drag that left a strip is asked whether that
/// drag still goes on.
const ASK_EVERY: Duration = Duration::from_millis(50);
/// On a server, for how long a drag that crossed with its files is asked too.
const ASK_FOR: Duration = Duration::from_secs(1);
/// How far along the strip the hole the plain pointer opens in the
/// toplevel's strips reaches on each side of where it came onto them.
const HOLE: i32 = 32;
/// How far past the strip's own width the hole reaches.
const HOLE_EDGE: i32 = 4;
/// How wide the ring around the hole is: as thick as the strips, so a drag
/// moving several pixels at a time lands on it.
const RING: i32 = PANEL_STRIP;
/// How long after an event of a drag on the strips it is taken to go on, as
/// the cursor comes back from a client where it was let go.
pub(crate) const JUST_BACK: Duration = Duration::from_secs(1);
/// How recently a file drag must have been on a toplevel strip for a plain
/// crossing to count as that drag's (see the module comment).
const RECENT: Duration = Duration::from_secs(3);
/// Longest time the surfaces take input everywhere after `end_drag` while
/// no drag is over them.
const SWEEP_MAX: Duration = Duration::from_secs(30);
/// How long the strips of a client stay up after a drag may no longer be on
/// its way to them, so that the drop (or leave) that follows the release
/// still reaches them.
const LINGER: Duration = Duration::from_millis(500);
/// How long a drag source may take to write its file list and close the
/// pipe.
const LIST_READ: Duration = Duration::from_secs(30);
/// How long after the monitors changed the strips are placed again: a change
/// comes as several events.
const SETTLE: Duration = Duration::from_millis(100);
/// The least time from placing the strips to placing them again.
const PLACE_EVERY: Duration = Duration::from_secs(1);
/// How long a catch-up waits at most for the file list being read.
const LIST_WAIT: Duration = Duration::from_secs(2);

/// What the hub asks of the source thread.
enum Cmd {
    /// Told back on the sender once the compositor has the drag declined.
    Crossed(Option<SyncSender<()>>),
    EndDrag,
    /// See [`DragSource::goes_on`].
    GoesOn,
    /// See [`DragSource::end_unsent`].
    EndUnsent,
}

/// What a `wl_display` sync is for.
#[derive(Clone, Copy)]
enum Mark {
    CatchUp(u64),
    Crossed,
}

/// Ends a stale drag with an Escape press (see the module
/// comment).
pub trait StaleEscape: Send {
    /// A drag is over the drop target (a `wl_data_device` enter or motion);
    /// `sweeping` is when the drop target started sweeping, `None` when it
    /// does not.
    fn drag_seen(&mut self, sweeping: Option<Instant>);
}

/// Opens the [`StaleEscape`] of a source on a server.
pub type OpenEscape = fn() -> Box<dyn StaleEscape>;

/// The Wayland drag source; see the module comment.
pub struct WaylandSource {
    log: Log,
    /// How long after the cursor crossed files reported still go over with
    /// it.
    late_drag: Duration,
    escape: Option<OpenEscape>,
    /// See [`WaylandSource::holding`].
    hold: bool,
    stop: Arc<AtomicBool>,
    cmds: Option<Sender<Cmd>>,
    /// Wakes the thread for what `cmds` and `stop` carry.
    wake: Option<Arc<Wake>>,
    thread: Option<JoinHandle<()>>,
    /// The strips on Xwayland, when they are there (see the module comment).
    xwayland: Option<X11Source>,
}

impl WaylandSource {
    pub fn new(log: Log, late_drag: Duration, escape: OpenEscape) -> WaylandSource {
        WaylandSource {
            log,
            late_drag,
            escape: Some(escape),
            hold: false,
            stop: Arc::new(AtomicBool::new(false)),
            cmds: None,
            wake: None,
            thread: None,
            xwayland: None,
        }
    }

    /// A source on a client: strips up only while a drag may come, no sweep
    /// and no Escape (see the module comment).
    pub fn holding(log: Log) -> WaylandSource {
        WaylandSource {
            log,
            late_drag: Duration::ZERO,
            escape: None,
            hold: true,
            stop: Arc::new(AtomicBool::new(false)),
            cmds: None,
            wake: None,
            thread: None,
            xwayland: None,
        }
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.cmds {
            let _ = tx.send(cmd);
        }
        self.wake();
    }

    fn wake(&self) {
        if let Some(w) = &self.wake {
            w.wake();
        }
    }
}

impl DragSource for WaylandSource {
    fn start(&mut self, edges: Vec<Edge>, on_files: OnFiles) -> Result<(), String> {
        self.stop();
        if edges.is_empty() {
            return Err("no screen border leads to a client".into());
        }
        if has_layer_shell() == Some(false) {
            match X11Source::on_xwayland(self.log, self.hold, (self.late_drag, self.escape), &edges)
            {
                Ok(mut x) => {
                    x.start(edges, on_files)?;
                    (self.log)(format_args!("file drag: drop targets on Xwayland"));
                    self.xwayland = Some(x);
                    return Ok(());
                }
                Err(e) => (self.log)(format_args!(
                    "file drag: no drop targets on Xwayland ({e}); a window holds them"
                )),
            }
        }
        let (conn, queue, st) = St::open(
            edges,
            on_files,
            self.log,
            (self.late_drag, self.escape),
            self.hold,
        )?;
        self.wake = Some(st.wake.clone());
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
        if let Some(declined) = self.crossing()
            && declined.recv_timeout(DECLINE_WAIT).is_err()
        {
            (self.log)(format_args!(
                "file drag: the drop target did not decline the drag in time"
            ));
        }
    }

    fn crossing(&mut self) -> Option<Receiver<()>> {
        if let Some(x) = &mut self.xwayland {
            return x.crossing();
        }
        if !self.hold {
            self.send(Cmd::Crossed(None));
            return None;
        }
        // On a client the button-up comes right after: it must find the
        // drag declined, or the drop on the strip goes through.
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(Cmd::Crossed(Some(tx)));
        Some(rx)
    }

    fn end_drag(&mut self) {
        if let Some(x) = &mut self.xwayland {
            x.end_drag();
            return;
        }
        self.send(Cmd::EndDrag);
    }

    fn goes_on(&mut self, paths: Vec<PathBuf>) {
        match &mut self.xwayland {
            Some(x) => x.goes_on(paths),
            None => self.send(Cmd::GoesOn),
        }
    }

    fn end_unsent(&mut self) {
        // On Xwayland it ends by itself.
        if self.xwayland.is_none() {
            self.send(Cmd::EndUnsent);
        }
    }

    fn catches_up(&self) -> bool {
        match &self.xwayland {
            Some(x) => x.catches_up(),
            None => self.hold,
        }
    }

    fn stop(&mut self) {
        if let Some(mut x) = self.xwayland.take() {
            x.stop();
        }
        self.stop.store(true, Ordering::Relaxed);
        self.cmds = None;
        self.wake();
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
    /// The toplevel's roles, for the toplevel.
    xdg: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    size: (i32, i32),
    configured: bool,
}

impl Strip {
    fn destroy(self) {
        if let Some(l) = self.layer {
            l.destroy();
        }
        if let Some(t) = self.toplevel {
            t.destroy();
        }
        if let Some(x) = self.xdg {
            x.destroy();
        }
        self.surface.destroy();
    }
}

/// Which toplevel an `xdg_surface` or `xdg_toplevel` is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    /// The one with the strips.
    Strips,
    /// The cover of a sweep.
    Cover,
}

/// The toplevel that takes input everywhere while the toplevel strips sweep.
struct Cover {
    surface: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
    size: (i32, i32),
}

impl Cover {
    fn destroy(self) {
        self.toplevel.destroy();
        self.xdg.destroy();
        self.surface.destroy();
    }
}

/// The 1 x 1 subsurface of the toplevel that moves when the toplevel's
/// input region changes (see the module comment).
struct Nudge {
    surface: wl_surface::WlSurface,
    sub: wl_subsurface::WlSubsurface,
    /// At x = 1 rather than 0.
    moved: bool,
}

impl Nudge {
    fn new(
        parent: &wl_surface::WlSurface,
        compositor: &wl_compositor::WlCompositor,
        subcompositor: &wl_subcompositor::WlSubcompositor,
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<St>,
    ) -> Option<Nudge> {
        let buffer = transparent_buffer(shm, 1, 1, qh)?;
        let surface = compositor.create_surface(qh, ());
        let sub = subcompositor.get_subsurface(&surface, parent, qh, ());
        let region = compositor.create_region(qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 1, 1);
        surface.commit();
        Some(Nudge {
            surface,
            sub,
            moved: false,
        })
    }

    /// Moves it, from the parent's next commit.
    fn shift(&mut self) {
        self.moved = !self.moved;
        self.sub.set_position(i32::from(self.moved), 0);
    }

    fn destroy(self) {
        self.sub.destroy();
        self.surface.destroy();
    }
}

/// A drag over a strip.
struct Over {
    offer: wl_data_offer::WlDataOffer,
    serial: u32,
    /// Its paths went to the hub.
    reported: bool,
    /// It offers a file list.
    files: bool,
    /// The number of the reading of its file list ([`St::read_list`]).
    list: Option<u64>,
    /// On a client: it crossed to the client with its files (see
    /// [`answer`]).
    carried: bool,
}

/// The source of a drag that left the strips was asked for its list again.
struct Question {
    id: u64,
    at: Instant,
    /// It has not answered yet.
    open: bool,
}

struct St {
    log: Log,
    late_drag: Duration,
    on_files: OnFiles,
    compositor: Option<wl_compositor::WlCompositor>,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    /// The seat's pointer, while it has one.
    pointer: Option<wl_pointer::WlPointer>,
    ddm: Option<wl_data_device_manager::WlDataDeviceManager>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    /// The monitors, by the names of their globals.
    outputs: Vec<(u32, wl_output::WlOutput)>,
    /// The borders the layer strips lie along.
    edges: Vec<Edge>,
    strips: Vec<Strip>,
    /// The monitors changed or a strip was closed: when last.
    changed: Option<Instant>,
    /// When the layer strips were placed last.
    placed: Option<Instant>,
    /// Mime types of the offers announced, by offer.
    offers: Vec<(wl_data_offer::WlDataOffer, Vec<String>)>,
    over: Option<Over>,
    /// A drag left a strip at this time, still counted as over it for the
    /// grace given.
    left: Option<(Instant, Duration)>,
    /// On a server: when the drag over the strips crossed with its files,
    /// while it is asked whether it goes on ([`ASK_FOR`]).
    went: Option<Instant>,
    /// The last question whether that drag still goes on ([`St::ask`]), and
    /// the answers from the reader threads: the number of the question and
    /// whether the source gave anything.
    question: Option<Question>,
    answers_tx: Sender<(u64, bool)>,
    answers: Receiver<(u64, bool)>,
    /// The strips are those of the toplevel (GNOME).
    toplevel: bool,
    /// Where the drag over the strips was last, and before that, in surface
    /// coordinates.
    pos: Option<(f64, f64)>,
    prev: Option<(f64, f64)>,
    /// When a file drag (not declined) was last over a strip.
    seen: Option<Instant>,
    /// [`OnFiles::crossings`] as last looked at.
    crossings: u64,
    /// On a server on the layer shell: a file drag was on the strips as the
    /// cursor crossed, and did not go over yet.
    unsent: bool,
    /// When an event last told of a drag over the strips.
    touched: Option<Instant>,
    /// The cursor crossed while a file drag was recent: when.
    crossed: Option<Instant>,
    /// From `crossed` until that drag ends here: declined everywhere.
    declining: bool,
    /// Since `end_drag`: the surfaces take input everywhere.
    sweeping: Option<Instant>,
    /// The cover, while the toplevel strips sweep.
    cover: Option<Cover>,
    /// The centre of the hole in the toplevel strips, in surface
    /// coordinates.
    hole: Option<(i32, i32)>,
    nudge: Option<Nudge>,
    /// File lists read, from the reader threads: the number of the reading
    /// and paths. Not the offer's id, which the compositor gives to a later
    /// offer again.
    lists_tx: Sender<(u64, Vec<PathBuf>)>,
    lists: Receiver<(u64, Vec<PathBuf>)>,
    /// Wakes the drag thread: from the reader threads, and for commands.
    wake: Arc<Wake>,
    /// How many readings were started.
    readings: u64,
    errors: u32,
    /// Ends a stale drag with Escape (a server).
    escape: Option<Box<dyn StaleEscape>>,
    /// On a client (see [`WaylandSource::holding`]).
    hold: bool,
    /// The borders the toplevel's strips lie along.
    sides: Vec<Side>,
    /// On a client: the strips take input (the toplevel is mapped).
    active: bool,
    /// On a client: when a drag was last said to be on its way.
    wanted: Option<Instant>,
    /// On a client: the cursor at rest on a strip that was told of no drag.
    rest: Rest<(i32, i32)>,
    /// The number of the reading going on, and since when.
    reading: Option<(u64, Instant)>,
    /// The last catch-up asked for, and the newest whose sync came back.
    asked: u64,
    synced: Option<u64>,
    /// Told once the compositor has the drag declined (see [`Cmd::Crossed`]).
    declined: Vec<SyncSender<()>>,
}

impl St {
    fn new(on_files: OnFiles, log: Log, late_drag: Duration, hold: bool) -> Result<St, String> {
        let wake = Wake::new().map_err(|e| format!("cannot wake the drag thread: {e}"))?;
        let (lists_tx, lists) = mpsc::channel();
        let (answers_tx, answers) = mpsc::channel();
        Ok(St {
            log,
            late_drag,
            on_files,
            compositor: None,
            subcompositor: None,
            shm: None,
            seat: None,
            pointer: None,
            ddm: None,
            wm: None,
            layer_shell: None,
            outputs: Vec::new(),
            edges: Vec::new(),
            strips: Vec::new(),
            changed: None,
            placed: None,
            offers: Vec::new(),
            over: None,
            left: None,
            went: None,
            question: None,
            answers_tx,
            answers,
            toplevel: false,
            pos: None,
            prev: None,
            seen: None,
            crossings: 0,
            unsent: false,
            touched: None,
            crossed: None,
            declining: false,
            sweeping: None,
            cover: None,
            hole: None,
            nudge: None,
            lists_tx,
            lists,
            wake: Arc::new(wake),
            readings: 0,
            errors: 0,
            escape: None,
            hold,
            sides: Vec::new(),
            active: false,
            wanted: None,
            rest: Rest::default(),
            reading: None,
            asked: 0,
            synced: None,
            declined: Vec::new(),
        })
    }

    fn open(
        edges: Vec<Edge>,
        on_files: OnFiles,
        log: Log,
        (late_drag, escape): (Duration, Option<OpenEscape>),
        hold: bool,
    ) -> Result<(Connection, EventQueue<St>, St), String> {
        let conn = Connection::connect_to_env()
            .map_err(|e| format!("cannot connect to the Wayland display: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut st = St::new(on_files, log, late_drag, hold)?;
        queue.roundtrip(&mut st).map_err(|e| e.to_string())?;
        let (Some(_), Some(_), Some(seat), Some(ddm)) =
            (&st.compositor, &st.shm, &st.seat, &st.ddm)
        else {
            return Err(
                "the compositor lacks wl_compositor, wl_shm, wl_seat or the data device".into(),
            );
        };
        ddm.get_data_device(seat, &qh, ());
        let mut sides: Vec<Side> = Vec::new();
        for e in &edges {
            if !sides.contains(&e.side) {
                sides.push(e.side);
            }
        }
        if st.layer_shell.is_some() {
            st.edges = edges;
            // What the monitors tell comes now, not as a change.
            queue.roundtrip(&mut st).map_err(|e| e.to_string())?;
            st.place(&qh);
        } else if st.wm.is_some() {
            st.toplevel = true;
            st.sides = sides;
            // On a client it is mapped while a drag may come.
            if !hold {
                st.map_toplevel(&qh);
            }
        } else {
            return Err("the compositor has neither the layer shell nor xdg-shell".into());
        }
        st.escape = escape.map(|open| open());
        st.crossings = st.on_files.crossings();
        queue.roundtrip(&mut st).map_err(|e| e.to_string())?;
        Ok((conn, queue, st))
    }

    /// Places the layer strips along the borders, on the monitors there are
    /// now; a border of a monitor that is not there gets none.
    fn place(&mut self, qh: &QueueHandle<St>) {
        self.changed = None;
        self.placed = Some(Instant::now());
        for s in self.strips.drain(..) {
            s.destroy();
        }
        let (Some(shell), Some(compositor)) = (&self.layer_shell, &self.compositor) else {
            return;
        };
        let whole = self.edges.iter().any(|e| e.server_monitor.is_none());
        let rects = match whole && self.outputs.len() > 1 {
            true => outputs(),
            false => Vec::new(),
        };
        let on = |e: &Edge| strip_outputs(*e, self.outputs.len(), &rects);
        for (e, i) in (self.edges.iter()).flat_map(|e| on(e).into_iter().map(move |i| (e, i))) {
            let output = i.and_then(|i| self.outputs.get(i)).map(|(_, o)| o);
            let surface = compositor.create_surface(qh, ());
            let layer = shell.get_layer_surface(
                &surface,
                output,
                zwlr_layer_shell_v1::Layer::Overlay,
                "floe-drag".into(),
                qh,
                (),
            );
            set_layer_strip(&layer, e.side);
            surface.commit();
            self.strips.push(Strip {
                surface,
                sides: vec![e.side],
                layer: Some(layer),
                xdg: None,
                toplevel: None,
                size: (0, 0),
                configured: false,
            });
        }
    }

    /// The monitors changed: the layer strips, once placed, are placed again.
    fn outputs_changed(&mut self) {
        if self.placed.is_some() {
            self.changed = Some(Instant::now());
        }
    }

    /// Whether the layer strips, once placed, are all gone with the monitors
    /// they were on. A stale drag has nothing to end on then: swept for, it
    /// held back the strips placed next for as long ([`St::place_in`]).
    fn bare(&self) -> bool {
        self.placed.is_some() && self.strips.is_empty()
    }

    /// A layer strip went with its monitor.
    fn strip_gone(&mut self, qh: &QueueHandle<St>) {
        self.outputs_changed();
        if self.bare() && self.sweeping.is_some() {
            self.declining = false;
            self.sweep(false, qh);
        }
    }

    /// How long until the layer strips are to be placed again; `None` while
    /// they are not. A drag over them ends on them first.
    fn place_in(&self) -> Option<Duration> {
        let changed = self.changed?;
        if self.over.is_some() || self.sweeping.is_some() {
            return None;
        }
        let at = (changed + SETTLE).max(self.placed.map_or(changed, |t| t + PLACE_EVERY));
        Some(at.saturating_duration_since(Instant::now()))
    }

    /// Maps the toplevel with the strips: GNOME puts it above the windows.
    fn map_toplevel(&mut self, qh: &QueueHandle<St>) {
        let (Some(compositor), Some(wm)) = (self.compositor.clone(), self.wm.clone()) else {
            return;
        };
        let surface = compositor.create_surface(qh, ());
        let xs = wm.get_xdg_surface(&surface, qh, Role::Strips);
        let tl = xs.get_toplevel(qh, Role::Strips);
        dress(&tl, self.hold);
        if let (Some(sc), Some(shm)) = (&self.subcompositor, &self.shm) {
            self.nudge = Nudge::new(&surface, &compositor, sc, shm, qh);
        }
        surface.commit();
        self.strips.push(Strip {
            surface,
            sides: self.sides.clone(),
            layer: None,
            xdg: Some(xs),
            toplevel: Some(tl),
            size: (0, 0),
            configured: false,
        });
    }

    /// Destroys the toplevel with the strips.
    fn unmap_toplevel(&mut self) {
        self.hole = None;
        if let Some(n) = self.nudge.take() {
            n.destroy();
        }
        let (gone, kept) = std::mem::take(&mut self.strips)
            .into_iter()
            .partition(|s| s.toplevel.is_some());
        self.strips = kept;
        for s in gone {
            s.destroy();
        }
    }

    /// On a client: puts the strips up while a drag may be on its way to
    /// them, a drag is over them, and for `LINGER` after.
    fn arm(&mut self, qh: &QueueHandle<St>) {
        let now = Instant::now();
        if self.on_files.near() {
            self.wanted = Some(now);
        }
        let on = self.over.is_some() || self.wanted.is_some_and(|t| now.duration_since(t) < LINGER);
        if on == self.active {
            return;
        }
        self.active = on;
        if self.toplevel {
            if on {
                self.map_toplevel(qh);
            } else {
                self.unmap_toplevel();
            }
            return;
        }
        for i in 0..self.strips.len() {
            if self.strips[i].configured {
                self.set_input(i, qh);
            }
        }
    }

    /// On a client: has the compositor look again at what is under a cursor
    /// that came to rest on a layer strip (see the module comment).
    fn look_again(&mut self, now: Instant) {
        let unseen = self.active && !self.toplevel && self.over.is_none();
        let at = self.on_files.at_border().filter(|_| unseen);
        if self.rest.asks(at, now) {
            self.on_files.look_again();
        }
    }

    /// Answers the catch-up asked for once the events before it and the
    /// file list being read are handled (see the module comment).
    fn catch_up(&mut self, conn: &Connection, qh: &QueueHandle<St>) {
        let want = self.on_files.catch_up();
        if want > self.asked {
            self.asked = want;
            conn.display().sync(qh, Mark::CatchUp(want));
        }
        if self.reading.is_some_and(|(_, t)| t.elapsed() < LIST_WAIT) {
            return;
        }
        if let Some(n) = self.synced.take() {
            self.on_files.caught_up(n);
        }
    }

    /// Draws strip `i` (fully transparent) at its configured size and sets
    /// where it takes input.
    fn draw(&mut self, i: usize, qh: &QueueHandle<St>) {
        let Some(shm) = self.shm.clone() else {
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
        self.set_input(i, qh);
    }

    /// Sets where strip `i` takes input, and commits it. On the toplevel
    /// GNOME looks again at once at what is under the pointer (see the
    /// module comment).
    fn set_input(&mut self, i: usize, qh: &QueueHandle<St>) {
        let Some(compositor) = &self.compositor else {
            return;
        };
        let s = &self.strips[i];
        let (w, h) = (s.size.0.max(1), s.size.1.max(1));
        let region = compositor.create_region(qh, ());
        if s.layer.is_some() && self.sweeping.is_some() {
            region.add(0, 0, w, h);
        } else if s.layer.is_some() && self.hold && !self.active {
            // No input: the edge stays clickable.
        } else if s.layer.is_some() {
            for &(x, y, rw, rh) in &strip_rects(&s.sides, (w, h), STRIP) {
                region.add(x, y, rw, rh);
            }
        } else {
            let (add, hole) = toplevel_input(&s.sides, (w, h), self.hole);
            for (x, y, rw, rh) in add {
                region.add(x, y, rw, rh);
            }
            if let Some((x, y, rw, rh)) = hole {
                region.subtract(x, y, rw, rh);
            }
        }
        s.surface.set_input_region(Some(&region));
        region.destroy();
        if s.toplevel.is_some()
            && let Some(n) = &mut self.nudge
        {
            n.shift();
        }
        s.surface.commit();
    }

    /// Draws the cover (fully transparent) at its configured size, taking
    /// input everywhere.
    fn draw_cover(&mut self, qh: &QueueHandle<St>) {
        let (Some(shm), Some(compositor)) = (self.shm.clone(), self.compositor.clone()) else {
            return;
        };
        let Some(c) = &self.cover else {
            return;
        };
        let (w, h) = (c.size.0.max(1), c.size.1.max(1));
        let Some(buffer) = transparent_buffer(&shm, w, h, qh) else {
            self.errors += 1;
            return;
        };
        c.surface.attach(Some(&buffer), 0, 0);
        c.surface.damage_buffer(0, 0, w, h);
        let region = compositor.create_region(qh, ());
        region.add(0, 0, w, h);
        c.surface.set_input_region(Some(&region));
        region.destroy();
        c.surface.commit();
    }

    /// Opens the hole in the toplevel strips around `at`, or closes it.
    fn hole(&mut self, at: Option<(i32, i32)>, qh: &QueueHandle<St>) {
        if at.is_none() && self.hole.is_none() {
            return;
        }
        self.hole = at;
        for i in 0..self.strips.len() {
            if self.strips[i].toplevel.is_some() && self.strips[i].configured {
                self.set_input(i, qh);
            }
        }
    }

    /// Whether `at` (surface coordinates) is on a toplevel strip.
    fn on_strips(&self, at: (i32, i32)) -> bool {
        self.strips.iter().any(|s| {
            s.toplevel.is_some()
                && strip_rects(&s.sides, (s.size.0.max(1), s.size.1.max(1)), PANEL_STRIP)
                    .iter()
                    .any(|&r| inside(r, at))
        })
    }

    /// Sweeps (input everywhere) or not: every layer strip, or the cover
    /// over the toplevel.
    fn sweep(&mut self, on: bool, qh: &QueueHandle<St>) {
        if on && self.bare() {
            self.declining = false;
            return;
        }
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
            }
        }
        if self.toplevel {
            if on {
                self.open_cover(qh);
            } else if let Some(c) = self.cover.take() {
                c.destroy();
            }
        }
    }

    /// Maps the cover: GNOME puts it above the windows where the stale drag
    /// may be let go.
    fn open_cover(&mut self, qh: &QueueHandle<St>) {
        let (Some(compositor), Some(wm)) = (&self.compositor, &self.wm) else {
            return;
        };
        if self.cover.is_some() {
            return;
        }
        let surface = compositor.create_surface(qh, ());
        let xdg = wm.get_xdg_surface(&surface, qh, Role::Cover);
        let toplevel = xdg.get_toplevel(qh, Role::Cover);
        dress(&toplevel, self.hold);
        surface.commit();
        self.cover = Some(Cover {
            surface,
            xdg,
            toplevel,
            size: (0, 0),
        });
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
        self.went = None;
        self.question = None;
        self.pos = None;
        self.prev = None;
    }

    /// Declines the drag over the strips from now on until it ends here.
    /// `carried`: its files went to a client with it (the hub took them).
    fn decline(&mut self, carried: bool) {
        self.declining = true;
        self.crossed = None;
        self.unsent = false;
        if let Some(o) = &mut self.over {
            if o.reported && !carried {
                (self.on_files)(Vec::new());
            }
            o.reported = false;
            o.carried = carried && self.hold && o.files;
            let (mime, actions, preferred) = answer(o.files, true, o.carried);
            o.offer.set_actions(actions, preferred);
            o.offer.accept(o.serial, mime.map(String::from));
            if carried && !self.hold {
                let now = Instant::now();
                self.went = Some(now);
                self.left = self.left.map(|_| (now, ASK_FOR));
            }
        }
    }

    /// The drag that went to a client goes on here (see
    /// [`DragSource::goes_on`]). Still over the strips, its list is read anew.
    fn goes_on(&mut self, conn: &Connection) {
        self.declining = false;
        self.crossed = None;
        if self.left.is_some() {
            self.forget();
        }
        self.went = None;
        self.question = None;
        let over = self.over.as_ref().map(|o| (o.offer.clone(), o.files));
        let list = over.and_then(|(offer, files)| files.then(|| self.read_list(&offer, conn))?);
        if let Some(o) = &mut self.over {
            (o.list, o.carried) = (list, false);
            let (mime, actions, preferred) = answer(o.files, false, false);
            o.offer.set_actions(actions, preferred);
            o.offer.accept(o.serial, mime.map(String::from));
        }
    }

    /// How long the drag that just left the strips still counts as over
    /// them.
    fn grace(&self) -> Duration {
        match (self.toplevel, self.strips.first(), self.pos) {
            (true, Some(s), Some(last)) if went_out(&s.sides, s.size, last, self.prev) => {
                PANEL_GRACE
            }
            _ => LEAVE_GRACE,
        }
    }

    /// The file list of the drag over the strips, or that just left them, is
    /// still to come.
    fn awaited(&self) -> bool {
        let list = self.over.as_ref().and_then(|o| o.list);
        list.is_some() && list == self.reading.map(|(id, _)| id)
    }

    /// The drag that left the strips does not count as over them any more:
    /// its grace is over, and it did not go with the cursor with its list
    /// still to come.
    fn left_for_good(&self) -> bool {
        let wait = late_for(Duration::ZERO, self.awaited(), self.on_files.away());
        self.left
            .is_some_and(|(t, grace)| t.elapsed() >= grace.max(wait))
    }

    /// The toplevel's part of a crossing (see the module comment): a file
    /// drag recent on the strips that did not go over with the cursor is
    /// declined and the toplevel sweeps, for as long as the cursor is away
    /// and [`SWEEP_MAX`] after.
    fn watch_crossings(&mut self, qh: &QueueHandle<St>) {
        let n = self.on_files.crossings();
        if n != self.crossings {
            self.crossings = n;
            // The pointer left the screen: no click to let through.
            self.hole(None, qh);
            let recent = self.over.as_ref().is_some_and(|o| o.files)
                || self.seen.is_some_and(|t| t.elapsed() < RECENT);
            if recent && !self.declining {
                self.crossed = Some(Instant::now());
            }
        }
        // Files reported after the crossing still go over within this: then
        // the hub says `Crossed` first.
        let late = late_for(self.late_drag, self.awaited(), self.on_files.away());
        if self.crossed.is_some_and(|t| t.elapsed() >= late) {
            (self.log)(format_args!(
                "file drag: the cursor crossed without the drag; it ends here declined"
            ));
            self.decline(false);
            self.sweep(true, qh);
        }
        if self.on_files.away() && self.sweeping.is_some() {
            self.sweeping = Some(Instant::now());
        }
    }

    /// On a server on the layer shell: whether a file drag was on the strips
    /// as the cursor crossed, which then goes over or not.
    fn note_crossings(&mut self) {
        let n = self.on_files.crossings();
        if n != self.crossings {
            self.crossings = n;
            self.unsent = !self.declining
                && (self.over.as_ref().is_some_and(|o| o.files)
                    || self.seen.is_some_and(|t| t.elapsed() < RECENT));
        }
    }

    /// See [`DragSource::end_unsent`]. The toplevel does this by itself
    /// ([`St::watch_crossings`]).
    fn end_unsent(&mut self, qh: &QueueHandle<St>) {
        if !std::mem::take(&mut self.unsent) {
            return;
        }
        self.decline(false);
        self.sweep(true, qh);
        self.end_stale();
    }

    /// Has Escape end the drag that goes on over the strips or the cover as
    /// they sweep, once the cursor is here. It may have come back just before,
    /// and rest by now: no event tells of the drag again until it moves.
    fn end_stale(&mut self) {
        if !self.on_files.away()
            && self.touched.is_some_and(|t| t.elapsed() < JUST_BACK)
            && let Some(e) = &mut self.escape
        {
            e.drag_seen(self.sweeping);
        }
    }

    /// An event told of a drag over the strips or the cover.
    fn touched(&mut self) {
        self.touched = Some(Instant::now());
        if self.toplevel {
            self.end_stale();
        } else if let Some(e) = &mut self.escape {
            e.drag_seen(self.sweeping);
        }
    }

    /// A drag over the strips moved to `(x, y)`.
    fn moved(&mut self, x: f64, y: f64) {
        // A motion where the drag already is (as right after the enter)
        // would hide which way it was going.
        if self.pos != Some((x, y)) {
            self.prev = self.pos;
            self.pos = Some((x, y));
        }
        if self.over.as_ref().is_some_and(|o| o.files) && !self.declining {
            self.seen = Some(Instant::now());
        }
    }

    fn mimes(&self, offer: &wl_data_offer::WlDataOffer) -> Vec<String> {
        self.offers
            .iter()
            .find(|(o, _)| o == offer)
            .map(|(_, m)| m.clone())
            .unwrap_or_default()
    }

    /// Starts reading the uri list of `offer` on a thread of its own; it
    /// sends what it read, nothing when the read failed. Returns the number
    /// it sends it under.
    fn read_list(&mut self, offer: &wl_data_offer::WlDataOffer, conn: &Connection) -> Option<u64> {
        let (r, w) = std::io::pipe().ok()?;
        offer.receive(URI_LIST.into(), w.as_fd());
        let _ = conn.flush();
        drop(w);
        self.readings += 1;
        let id = self.readings;
        let (tx, log, wake) = (self.lists_tx.clone(), self.log, self.wake.clone());
        thread::Builder::new()
            .name("drag-list".into())
            .spawn(move || {
                let paths = match read_to_end(r, LIST_READ) {
                    Ok(data) => parse_uri_list(&data),
                    Err(e) => {
                        log(format_args!("file drag: reading its file list: {e}"));
                        if e.kind() == ErrorKind::FileTooLarge {
                            list_too_long();
                        }
                        Vec::new()
                    }
                };
                let _ = tx.send((id, paths));
                wake.wake();
            })
            .ok()?;
        self.reading = Some((id, Instant::now()));
        Some(id)
    }

    /// On a server, asks the source of the drag that left the strips for its
    /// list again: one of a drag called off gives nothing (see the module
    /// comment). Without an answer the drag has its grace.
    fn ask(&mut self, conn: &Connection) {
        while let Ok((id, alive)) = self.answers.try_recv() {
            match &mut self.question {
                Some(q) if q.id == id && alive => q.open = false,
                Some(q) if q.id == id => {
                    if let Some(t) = self.went {
                        (self.log)(format_args!(
                            "file drag: called off here as it crossed, seen {} ms after",
                            t.elapsed().as_millis()
                        ));
                        self.on_files.called_off();
                    } else {
                        (self.log)(format_args!("file drag: called off at the edge"));
                    }
                    self.seen = None;
                    self.forget();
                }
                _ => {}
            }
        }
        let due = match &self.question {
            Some(q) => !q.open && q.at.elapsed() >= ASK_EVERY,
            None => true,
        };
        let went = self.went.is_some_and(|t| t.elapsed() < ASK_FOR);
        let left = self.left.is_some() && !self.declining;
        if self.hold || !(went || left) || !due {
            return;
        }
        let Some(o) = self.over.as_ref().filter(|o| went || o.reported) else {
            return;
        };
        let Ok((r, w)) = std::io::pipe() else {
            return;
        };
        o.offer.receive(URI_LIST.into(), w.as_fd());
        let _ = conn.flush();
        drop(w);
        self.readings += 1;
        let id = self.readings;
        self.question = Some(Question {
            id,
            at: Instant::now(),
            open: true,
        });
        let (tx, wake) = (self.answers_tx.clone(), self.wake.clone());
        // Read to its end: a source may not bear its pipe closed on it.
        let _ = thread::Builder::new()
            .name("drag-ask".into())
            .spawn(move || {
                if let Ok(data) = read_to_end(r, LIST_READ) {
                    let _ = tx.send((id, !data.is_empty()));
                    wake.wake();
                }
            });
    }

    /// How long the drag thread sleeps with nothing to read, `None` as long
    /// as nothing wakes it.
    fn rest(&self) -> Option<Duration> {
        // On a client no event comes of a button held near the border, on
        // the toplevel none of a crossing, which matters while a drag was
        // here or the hole is open.
        let busy = self.hold
            || self.over.is_some()
            || self.sweeping.is_some()
            || self.crossed.is_some()
            || self.hole.is_some()
            || (self.toplevel && self.seen.is_some_and(|t| t.elapsed() < RECENT));
        let place = self.place_in();
        match busy {
            true => Some(place.map_or(POLL, |t| t.min(POLL))),
            false => place,
        }
    }

    /// Reports the file lists read since, of the drag over the strips.
    fn take_lists(&mut self) {
        while let Ok((id, paths)) = self.lists.try_recv() {
            if self.reading.is_some_and(|(r, _)| r == id) {
                self.reading = None;
            }
            if self.over.as_ref().is_some_and(|o| o.list == Some(id)) {
                // The hub has a while to take them from now on.
                let now = Instant::now();
                self.crossed = self.crossed.map(|_| now);
                self.left = self.left.map(|(_, grace)| (now, grace));
            }
            if let Some(o) = &mut self.over
                && o.list == Some(id)
                && !paths.is_empty()
                && !self.declining
            {
                o.reported = true;
                (self.log)(format_args!(
                    "file drag at the edge: {} item(s)",
                    paths.len()
                ));
                (self.on_files)(paths);
            }
        }
    }
}

/// What comes through `r` until its other end is closed; an error when that
/// is more than [`FILES_MAX`] bytes or takes longer than `wait`.
fn read_to_end(mut r: PipeReader, wait: Duration) -> std::io::Result<Vec<u8>> {
    let end = Instant::now() + wait;
    let mut data = Vec::new();
    let mut buf = vec![0; 64 << 10];
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        if !wake::readable(r.as_fd(), Some(left))? {
            continue;
        }
        match r.read(&mut buf) {
            Ok(0) => return Ok(data),
            Ok(n) if data.len() + n > FILES_MAX => {
                return Err(ErrorKind::FileTooLarge.into());
            }
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Sends what is queued for the compositor, waits for its events, a `wake`
/// or `max` to pass and reads the events. A compositor that does not take
/// everything now gets the rest as soon as it can: that is no error, nor is
/// an event that came only in part.
pub(crate) fn exchange<S>(
    conn: &Connection,
    queue: &EventQueue<S>,
    wake: Option<&Wake>,
    max: Option<Duration>,
) -> Result<(), WaylandError> {
    let later = |e: WaylandError| match e {
        WaylandError::Io(e) if e.kind() == ErrorKind::WouldBlock => Ok(()),
        e => Err(e),
    };
    let mut flags = PollFlags::IN;
    if let Err(e) = conn.flush() {
        later(e)?;
        flags |= PollFlags::OUT;
    }
    let Some(guard) = queue.prepare_read() else {
        return Ok(());
    };
    let fd = guard.connection_fd();
    let mut fds = vec![PollFd::from_borrowed_fd(fd, flags)];
    fds.extend(wake.map(|w| PollFd::new(w, PollFlags::IN)));
    let t = max.map(|max| {
        Timespec::try_from(max).unwrap_or(Timespec {
            tv_sec: 0,
            tv_nsec: 20_000_000,
        })
    });
    let _ = rustix::event::poll(&mut fds, t.as_ref());
    let ready = fds[0].revents().intersects(!PollFlags::OUT);
    if let Some(w) = wake.filter(|_| !fds[1].revents().is_empty()) {
        // Used up, before what was queued with it is looked at.
        let _ = w.wait(fd, Some(Duration::ZERO));
    }
    if ready {
        guard.read().map(|_| ()).or_else(later)?;
    }
    Ok(())
}

/// A rectangle: x, y, width, height.
type Rect = (i32, i32, i32, i32);

/// The outputs, in the order the source numbers them
/// ([`Edge::server_monitor`]), where each lies in the compositor's layout:
/// the logical position and size of `zxdg_output_v1`, or else position,
/// current mode, scale and transform of `wl_output` (whose scale is whole:
/// a scale of 1.5 comes as 2). None when
/// the display cannot be reached. Where the strips are on Xwayland (GNOME),
/// Xwayland's monitors ([`crate::source_x11::monitors`]): GNOME gives a
/// Wayland client the scale of an output only in whole numbers, and
/// Xwayland lays the outputs out as GNOME does, all scaled alike.
pub fn monitors() -> Vec<Monitor> {
    if has_layer_shell() == Some(false) {
        let x = crate::source_x11::monitors();
        if !x.is_empty() {
            return x;
        }
    }
    outputs()
}

/// [`monitors`], each with whether it is the primary one. A Wayland output
/// is not marked primary; the one at the place and of the size of the
/// monitor Xwayland's RandR marks primary is taken to be it.
pub fn monitors_marked() -> Vec<(Monitor, bool)> {
    let x = crate::source_x11::monitors_marked();
    if has_layer_shell() == Some(false) && !x.is_empty() {
        return x;
    }
    mark_primary(outputs(), &x)
}

/// `outputs` in their order, the one whose place and size are those of a
/// primary monitor of `xwayland` marked primary.
fn mark_primary(outputs: Vec<Monitor>, xwayland: &[(Monitor, bool)]) -> Vec<(Monitor, bool)> {
    outputs
        .into_iter()
        .map(|m| (m, xwayland.iter().any(|&(x, primary)| primary && x == m)))
        .collect()
}

/// The `wl_output`s in the order the compositor announces them, where each
/// lies in its layout (see [`monitors`]); none when the display cannot be
/// reached.
fn outputs() -> Vec<Monitor> {
    let Ok(conn) = Connection::connect_to_env() else {
        return Vec::new();
    };
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut o = Outputs::default();
    // The outputs, then what they tell.
    if queue.roundtrip(&mut o).is_err() {
        return Vec::new();
    }
    if let Some(m) = &o.xdg {
        for (i, wl) in o.wl.iter().enumerate() {
            m.get_xdg_output(wl, &qh, i);
        }
    }
    if queue.roundtrip(&mut o).is_err() {
        return Vec::new();
    }
    o.outs.iter().filter_map(Output::rect).collect()
}

/// Whether the compositor has the layer shell; `None` when the display
/// cannot be reached.
fn has_layer_shell() -> Option<bool> {
    let conn = Connection::connect_to_env().ok()?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut g = Globals::default();
    queue.roundtrip(&mut g).ok()?;
    Some(g.0.iter().any(|i| i == "zwlr_layer_shell_v1"))
}

/// The interfaces the compositor offers.
#[derive(Default)]
struct Globals(Vec<String>);

impl Dispatch<wl_registry::WlRegistry, ()> for Globals {
    fn event(
        g: &mut Self,
        _: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = ev {
            g.0.push(interface);
        }
    }
}

/// What a `wl_output` told.
#[derive(Default, Clone, Copy)]
struct Output {
    at: (i32, i32),
    mode: Option<(i32, i32)>,
    scale: i32,
    /// Turned a quarter or three quarters.
    turned: bool,
    /// `zxdg_output_v1` position and size, in logical pixels.
    logical_at: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
}

impl Output {
    fn rect(&self) -> Option<Monitor> {
        let (x, y) = self.logical_at.unwrap_or(self.at);
        let (w, h) = match self.logical_size {
            Some(size) => size,
            None => {
                let (mut w, mut h) = self.mode?;
                if self.turned {
                    (w, h) = (h, w);
                }
                let s = self.scale.max(1);
                (w / s, h / s)
            }
        };
        Some(Monitor {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        })
    }
}

#[derive(Default)]
struct Outputs {
    outs: Vec<Output>,
    wl: Vec<wl_output::WlOutput>,
    xdg: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Outputs {
    fn event(
        o: &mut Self,
        reg: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = ev
        else {
            return;
        };
        match interface.as_str() {
            "wl_output" => {
                let wl = reg.bind(name, version.min(2), qh, o.outs.len());
                o.wl.push(wl);
                o.outs.push(Output {
                    scale: 1,
                    ..Output::default()
                });
            }
            "zxdg_output_manager_v1" => o.xdg = Some(reg.bind(name, version.min(2), qh, ())),
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for Outputs {
    fn event(
        o: &mut Self,
        _: &wl_output::WlOutput,
        ev: wl_output::Event,
        i: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = o.outs.get_mut(*i) else {
            return;
        };
        match ev {
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                use wl_output::Transform as T;
                out.at = (x, y);
                out.turned = matches!(
                    transform.into_result(),
                    Ok(T::_90 | T::_270 | T::Flipped90 | T::Flipped270)
                );
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } if flags
                .into_result()
                .is_ok_and(|f| f.contains(wl_output::Mode::Current)) =>
            {
                out.mode = Some((width, height));
            }
            wl_output::Event::Scale { factor } => out.scale = factor,
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, usize> for Outputs {
    fn event(
        o: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        ev: zxdg_output_v1::Event,
        i: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = o.outs.get_mut(*i) else {
            return;
        };
        match ev {
            zxdg_output_v1::Event::LogicalPosition { x, y } => out.logical_at = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                out.logical_size = Some((width, height))
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for Outputs {
    fn event(
        _: &mut Self,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// The rectangles of strips `t` thick along `sides` of a surface of `size`.
fn strip_rects(sides: &[Side], size: (i32, i32), t: i32) -> Vec<Rect> {
    let (w, h) = size;
    sides
        .iter()
        .map(|side| match side {
            Side::Left => (0, 0, t.min(w), h),
            Side::Right => ((w - t).max(0), 0, t.min(w), h),
            Side::Top => (0, 0, w, t.min(h)),
            Side::Bottom => (0, (h - t).max(0), w, t.min(h)),
        })
        .collect()
}

/// The hole for a pointer that came onto the strips `strips` at `at`:
/// across the strip it is on, and `HOLE` along it each way.
fn hole_rect(strips: &[Rect], at: (i32, i32)) -> Rect {
    let (mut x0, mut y0) = (at.0 - HOLE, at.1 - HOLE);
    let (mut x1, mut y1) = (at.0 + HOLE, at.1 + HOLE);
    if let Some(&(x, y, w, h)) = strips.iter().find(|&&r| inside(r, at)) {
        x0 = x0.max(x - HOLE_EDGE);
        y0 = y0.max(y - HOLE_EDGE);
        x1 = x1.min(x + w + HOLE_EDGE);
        y1 = y1.min(y + h + HOLE_EDGE);
    }
    (x0, y0, x1 - x0, y1 - y0)
}

/// Where the toplevel of `size` with strips along `sides` takes input: the
/// rectangles to add (the strips, and with a hole centred at `hole` its
/// ring) and the hole to take out of them.
fn toplevel_input(
    sides: &[Side],
    size: (i32, i32),
    hole: Option<(i32, i32)>,
) -> (Vec<Rect>, Option<Rect>) {
    let mut add = strip_rects(sides, size, PANEL_STRIP);
    let Some(at) = hole else {
        return (add, None);
    };
    let (x, y, w, h) = hole_rect(&add, at);
    add.push((x - RING, y - RING, w + 2 * RING, h + 2 * RING));
    (add, Some((x, y, w, h)))
}

/// Whether point `at` lies in rectangle `r`.
fn inside(r: Rect, at: (i32, i32)) -> bool {
    at.0 >= r.0 && at.0 < r.0 + r.2 && at.1 >= r.1 && at.1 < r.1 + r.3
}

/// What the strips answer a drag over them with: the type they take (`None`
/// refuses a drop) and the actions they take and prefer. A drag `carried` to
/// a client with its files is still taken, for a copy only, though declined
/// here: the button-up that comes right after the crossing then drops it on
/// the strip, where its offer is let go unfinished, so its program gets
/// `cancelled` all the same. Refused, GNOME would end it as a failed drag
/// and fly its icon back to where it started, on the screen the cursor
/// just left.
fn answer(
    files: bool,
    declining: bool,
    carried: bool,
) -> (Option<&'static str>, DndAction, DndAction) {
    if carried && files {
        (Some(URI_LIST), DndAction::Copy, DndAction::Copy)
    } else if declining || !files {
        (None, DndAction::empty(), DndAction::empty())
    } else {
        (
            Some(URI_LIST),
            DndAction::Copy | DndAction::Move,
            DndAction::Copy,
        )
    }
}

/// Whether a drag last at `last` (before that at `prev`) on the toplevel of
/// `size` with strips along `sides` left a strip toward its border: by its
/// last move, else by being in the outer half of the strip. A drag so fast
/// that it was on the strip only once is taken to have.
fn went_out(sides: &[Side], size: (i32, i32), last: (f64, f64), prev: Option<(f64, f64)>) -> bool {
    let (w, h) = (f64::from(size.0), f64::from(size.1));
    let t = f64::from(PANEL_STRIP);
    sides.iter().any(|side| {
        let depth = |(x, y): (f64, f64)| match side {
            Side::Left => x,
            Side::Right => w - x,
            Side::Top => y,
            Side::Bottom => h - y,
        };
        let d = depth(last);
        if d >= t {
            return false;
        }
        match prev.map(depth) {
            Some(p) if p != d => d < p,
            Some(_) => d < t / 2.0,
            None => true,
        }
    })
}

/// What the toplevel asks for before it is mapped; unmapping forgets it.
fn dress(tl: &xdg_toplevel::XdgToplevel, hold: bool) {
    tl.set_title("Floe".into());
    tl.set_app_id(app_id(hold).into());
    tl.set_maximized();
}

/// The app id of the toplevels, under which GNOME's dock shows them. A
/// server's strips stay up: as Floe's own, launching Floe would only raise
/// them, not open the settings window.
fn app_id(hold: bool) -> &'static str {
    if hold { "floe" } else { "floe-drag" }
}

/// Which of the `n` monitors get a strip for `edge`: the one it numbers, or
/// for the border of the whole desktop each that lies on it. `rects` is
/// where they lie; not known for each of them, the compositor chooses one
/// (`None`).
fn strip_outputs(edge: Edge, n: usize, rects: &[Monitor]) -> Vec<Option<usize>> {
    if n == 0 {
        return Vec::new();
    }
    if let Some(i) = edge.server_monitor {
        return (i < n).then_some(Some(i)).into_iter().collect();
    }
    if rects.len() != n {
        return vec![None];
    }
    let on = edge_screens(edge, rects);
    (0..n)
        .filter(|&i| on.contains(&rects[i]))
        .map(Some)
        .collect()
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
    'run: while !stop.load(Ordering::Relaxed) {
        loop {
            match cmds.try_recv() {
                Ok(Cmd::Crossed(ack)) => {
                    st.decline(true);
                    if let Some(ack) = ack {
                        conn.display().sync(&qh, Mark::Crossed);
                        st.declined.push(ack);
                    }
                }
                // On a client the button-up went in over the strips: a drag
                // still over them is that one, ended there declined.
                Ok(Cmd::EndDrag) if st.hold => st.declining = st.over.is_some(),
                Ok(Cmd::EndDrag) => {
                    if st.went.take().is_some() {
                        st.question = None;
                        if st.left.is_some() {
                            st.forget();
                        }
                    }
                    st.declining = true;
                    st.sweep(true, &qh);
                }
                Ok(Cmd::GoesOn) => st.goes_on(&conn),
                Ok(Cmd::EndUnsent) => st.end_unsent(&qh),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break 'run,
            }
        }
        st.take_lists();
        // On a client the engine holds the cursor at the border while the
        // button is down: a drag that left the strips stays over them as
        // long as it may still cross (next to the dock, say).
        if st.hold
            && let Some((t, grace)) = &mut st.left
            && t.elapsed() < *grace
            && st.on_files.near()
        {
            *t = Instant::now();
        }
        if st.left_for_good() {
            st.forget();
        }
        st.ask(&conn);
        if st.hold {
            st.arm(&qh);
            st.look_again(Instant::now());
            st.catch_up(&conn, &qh);
        } else if st.toplevel {
            st.watch_crossings(&qh);
            st.end_stale();
        } else {
            st.note_crossings();
        }
        if st.place_in() == Some(Duration::ZERO) {
            (st.log)(format_args!(
                "file drag: the monitors changed: placing the drop targets again"
            ));
            st.place(&qh);
        }
        // A stale drag on the surfaces keeps them up until it ends; with
        // none seen, they shrink back after a while.
        if st.over.is_none() && st.sweeping.is_some_and(|t| t.elapsed() >= SWEEP_MAX) {
            st.declining = false;
            st.sweep(false, &qh);
        }
        if let Err(e) = queue.dispatch_pending(&mut st) {
            (st.log)(format_args!("file drag: Wayland: {e}"));
            break;
        }
        if let Err(e) = exchange(&conn, &queue, Some(&st.wake), st.rest()) {
            (st.log)(format_args!("file drag: Wayland connection lost: {e}"));
            break;
        }
    }
    st.forget();
    // Nothing more comes from here.
    st.on_files.caught_up(u64::MAX);
    if let Some(c) = st.cover.take() {
        c.destroy();
    }
    if let Some(n) = st.nudge.take() {
        n.destroy();
    }
    for s in st.strips.drain(..) {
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
        match ev {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => st.compositor = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_shm" => st.shm = Some(reg.bind(name, 1, qh, ())),
                "wl_subcompositor" => st.subcompositor = Some(reg.bind(name, 1, qh, ())),
                "wl_seat" if st.seat.is_none() => {
                    st.seat = Some(reg.bind(name, version.min(5), qh, ()))
                }
                "wl_data_device_manager" => st.ddm = Some(reg.bind(name, version.min(3), qh, ())),
                "xdg_wm_base" => st.wm = Some(reg.bind(name, 1, qh, ())),
                "zwlr_layer_shell_v1" => {
                    st.layer_shell = Some(reg.bind(name, version.min(4), qh, ()))
                }
                "wl_output" => {
                    st.outputs
                        .push((name, reg.bind(name, version.min(3), qh, ())));
                    st.outputs_changed();
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                let before = st.outputs.len();
                st.outputs.retain(|(n, o)| {
                    if *n == name && o.version() >= 3 {
                        o.release();
                    }
                    *n != name
                });
                if st.outputs.len() != before {
                    st.outputs_changed();
                }
            }
            _ => {}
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
    wl_subcompositor::WlSubcompositor,
    wl_subsurface::WlSubsurface,
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
    wl_region::WlRegion,
    wl_data_device_manager::WlDataDeviceManager,
    zwlr_layer_shell_v1::ZwlrLayerShellV1
);

// Moved, or of another size: another may lie on the desktop's border now.
impl Dispatch<wl_output::WlOutput, ()> for St {
    fn event(
        st: &mut Self,
        _: &wl_output::WlOutput,
        _: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        st.outputs_changed();
    }
}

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

// A sync came back: the compositor handled what was asked before it.
impl Dispatch<wl_callback::WlCallback, Mark> for St {
    fn event(
        st: &mut Self,
        _: &wl_callback::WlCallback,
        ev: wl_callback::Event,
        mark: &Mark,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = ev {
            match *mark {
                Mark::CatchUp(n) => st.synced = Some(st.synced.map_or(n, |s| s.max(n))),
                Mark::Crossed => {
                    for ack in st.declined.drain(..) {
                        let _ = ack.try_send(());
                    }
                }
            }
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

impl Dispatch<xdg_surface::XdgSurface, Role> for St {
    fn event(
        st: &mut Self,
        xs: &xdg_surface::XdgSurface,
        ev: xdg_surface::Event,
        role: &Role,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = ev {
            xs.ack_configure(serial);
            match role {
                Role::Strips => {
                    if let Some(i) = st.strips.iter().position(|s| s.layer.is_none()) {
                        st.strips[i].configured = true;
                        st.draw(i, qh);
                    }
                }
                Role::Cover => {
                    if st.cover.as_ref().is_some_and(|c| &c.xdg == xs) {
                        st.draw_cover(qh);
                    }
                }
            }
        }
    }
}

// A toplevel's size comes before its xdg_surface configure.
impl Dispatch<xdg_toplevel::XdgToplevel, Role> for St {
    fn event(
        st: &mut Self,
        tl: &xdg_toplevel::XdgToplevel,
        ev: xdg_toplevel::Event,
        role: &Role,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let xdg_toplevel::Event::Configure { width, height, .. } = ev else {
            return;
        };
        if width <= 0 || height <= 0 {
            return;
        }
        match role {
            Role::Strips => {
                if let Some(s) = st.strips.iter_mut().find(|s| s.layer.is_none()) {
                    s.size = (width, height);
                }
            }
            Role::Cover => {
                if let Some(c) = &mut st.cover
                    && &c.toplevel == tl
                {
                    c.size = (width, height);
                }
            }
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
                let (gone, kept) = std::mem::take(&mut st.strips)
                    .into_iter()
                    .partition(|s| s.layer.as_ref() == Some(layer));
                st.strips = kept;
                for s in gone {
                    s.destroy();
                }
                st.strip_gone(qh);
            }
            _ => {}
        }
    }
}

// The pointer is asked for once the seat says it has one: asked of a seat
// that never had one (no mouse plugged in), the compositor ends the connection.
impl Dispatch<wl_seat::WlSeat, ()> for St {
    fn event(
        st: &mut Self,
        seat: &wl_seat::WlSeat,
        ev: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(has),
        } = ev
        else {
            return;
        };
        if !has.contains(wl_seat::Capability::Pointer) {
            if let Some(p) = st.pointer.take().filter(|p| p.version() >= 3) {
                p.release();
            }
        } else if st.pointer.is_none() {
            st.pointer = Some(seat.get_pointer(qh, ()));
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
        // The plain pointer on a strip or the cover: no drag goes on. A
        // sweep is over, and a toplevel strip lets it through.
        let wl_pointer::Event::Enter {
            surface,
            surface_x,
            surface_y,
            ..
        } = ev
        else {
            return;
        };
        // The drag that left the strips ended there (Escape, say): it does
        // not go over any more. With the cursor on a client it is the hub's.
        if st.left.is_some() && !st.declining && !st.on_files.away() {
            st.seen = None;
            st.forget();
        }
        st.touched = None;
        if st.sweeping.is_some()
            && (!st.toplevel || st.cover.as_ref().is_some_and(|c| c.surface == surface))
        {
            st.declining = false;
            st.sweep(false, qh);
        }
        // On the strips (beside the hole, if any): a hole there. On the
        // ring: the pointer left the hole.
        if st.toplevel && st.strips.iter().any(|s| s.surface == surface) {
            let at = (surface_x as i32, surface_y as i32);
            let hole = st.on_strips(at).then_some(at);
            st.hole(hole, qh);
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
            wl_data_device::Event::Enter {
                serial,
                surface,
                id,
                x,
                y,
            } => {
                st.touched();
                let Some(offer) = id else {
                    return;
                };
                // A drag on the hole's ring or beside it: the hole closes
                // before the drag gets to it, and the drag is over the
                // strips from here on.
                if st.toplevel
                    && st.hole.is_some()
                    && st.strips.iter().any(|s| s.surface == surface)
                {
                    st.hole(None, qh);
                }
                // Floe's own drag (`crate::sink_wayland`) is declined.
                let mimes = st.mimes(&offer);
                let files = mimes.iter().any(|m| m == URI_LIST)
                    && !mimes.iter().any(|m| m == crate::sink_wayland::OWN);
                let same = st.over.as_ref().is_some_and(|o| o.offer == offer);
                if !same {
                    st.forget();
                }
                st.left = None;
                st.question = None;
                st.prev = None;
                st.pos = Some((x, y));
                if files && !st.declining {
                    st.seen = Some(Instant::now());
                }
                let carried = same && st.over.as_ref().is_some_and(|o| o.carried);
                let (mime, actions, preferred) = answer(files, st.declining, carried);
                offer.set_actions(actions, preferred);
                offer.accept(serial, mime.map(String::from));
                match &mut st.over {
                    Some(o) if same => o.serial = serial,
                    _ => {
                        let list = if files && !st.declining {
                            st.read_list(&offer, conn)
                        } else {
                            None
                        };
                        st.over = Some(Over {
                            offer,
                            serial,
                            reported: false,
                            files,
                            list,
                            carried: false,
                        });
                    }
                }
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                st.touched();
                st.moved(x, y);
            }
            wl_data_device::Event::Leave => {
                // It ended there, or is over the dock: no key for it.
                if st.toplevel {
                    st.touched = None;
                }
                if let Some(went) = st.went.filter(|t| t.elapsed() < ASK_FOR) {
                    st.left = Some((went, ASK_FOR));
                } else if st.declining {
                    st.forget();
                    // The stale drag ended here (or left the screen). The
                    // toplevel does not cover the dock and the top bar: a
                    // drag that leaves it may come back.
                    if st.sweeping.is_some() && !st.toplevel {
                        st.declining = false;
                        st.sweep(false, qh);
                    }
                } else if st.over.is_some() {
                    st.left = Some((Instant::now(), st.grace()));
                    if st.over.as_ref().is_some_and(|o| o.files) {
                        st.seen = Some(Instant::now());
                    }
                }
            }
            wl_data_device::Event::Drop => {
                // Never a drop here: the offer goes unfinished, the source
                // sees `cancelled`.
                (st.seen, st.touched) = (None, None);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU32;

    const SIZE: (i32, i32) = (1213, 688);

    #[test]
    fn outputs_keep_their_order_and_take_xwaylands_primary() {
        let m = |left, top, right, bottom| Monitor {
            left,
            top,
            right,
            bottom,
        };
        let outputs = vec![m(0, 0, 1920, 1080), m(1920, 0, 3200, 800)];
        // Xwayland lists them the other way round, the second one primary.
        let x = [(m(1920, 0, 3200, 800), true), (m(0, 0, 1920, 1080), false)];
        assert_eq!(
            mark_primary(outputs.clone(), &x),
            [(outputs[0], false), (outputs[1], true)]
        );
        // Scaled differently there: nothing matches, nothing is marked.
        let x = [(m(0, 0, 3840, 2160), true)];
        assert_eq!(
            mark_primary(outputs.clone(), &x),
            [(outputs[0], false), (outputs[1], false)]
        );
        assert_eq!(
            mark_primary(outputs.clone(), &[]),
            [(outputs[0], false), (outputs[1], false)]
        );
    }

    #[test]
    fn only_a_clients_toplevels_go_as_floes_own_app() {
        assert_eq!(app_id(true), "floe");
        assert_eq!(app_id(false), "floe-drag");
    }

    #[test]
    fn a_drag_leaving_toward_the_border_went_out() {
        let left = [Side::Left];
        // Slow, a pixel at a time, and in steps over the strip.
        assert!(went_out(&left, SIZE, (0.0, 400.0), Some((1.0, 400.0))));
        assert!(went_out(&left, SIZE, (3.0, 400.0), Some((9.0, 401.0))));
        // Back into the work area.
        assert!(!went_out(&left, SIZE, (15.0, 400.0), Some((14.0, 400.0))));
        assert!(!went_out(&left, SIZE, (2.0, 400.0), Some((1.0, 400.0))));
        // One position only.
        assert!(went_out(&left, SIZE, (5.0, 400.0), None));
        assert!(went_out(&left, SIZE, (12.0, 400.0), None));
        // Along the strip: by where.
        assert!(went_out(&left, SIZE, (1.0, 410.0), Some((1.0, 400.0))));
        // Not in a strip of these sides.
        assert!(!went_out(&left, SIZE, (600.0, 400.0), Some((700.0, 400.0))));
        assert!(!went_out(
            &[Side::Right],
            SIZE,
            (0.0, 400.0),
            Some((1.0, 400.0))
        ));
    }

    #[test]
    fn strips_lie_along_their_borders() {
        let all = [Side::Left, Side::Right, Side::Top, Side::Bottom];
        assert_eq!(
            strip_rects(&all, SIZE, PANEL_STRIP),
            vec![
                (0, 0, 16, 688),
                (1197, 0, 16, 688),
                (0, 0, 1213, 16),
                (0, 672, 1213, 16),
            ]
        );
        // Thicker than the surface: the whole of it.
        assert_eq!(
            strip_rects(&[Side::Right, Side::Bottom], (10, 8), 16),
            vec![(0, 0, 10, 8), (0, 0, 10, 8)]
        );
    }

    #[test]
    fn a_drag_carried_to_a_client_is_still_taken_for_a_copy() {
        let none = (None, DndAction::empty(), DndAction::empty());
        // A file drag on its way: a copy or a move, a copy preferred.
        assert_eq!(
            answer(true, false, false),
            (
                Some(URI_LIST),
                DndAction::Copy | DndAction::Move,
                DndAction::Copy
            )
        );
        // No file list, or declined after the crossing: nothing taken.
        assert_eq!(answer(false, false, false), none);
        assert_eq!(answer(true, true, false), none);
        // Its files went to a client with it: taken for a copy only, so
        // the button-up after the crossing drops it here.
        assert_eq!(
            answer(true, true, true),
            (Some(URI_LIST), DndAction::Copy, DndAction::Copy)
        );
    }

    #[test]
    fn the_hole_goes_across_the_strip_where_the_pointer_came() {
        // Wherever in a strip the pointer is, the hole takes the strip's
        // whole width there and a little more, `HOLE` along it each way.
        let all = [Side::Left, Side::Right, Side::Top, Side::Bottom];
        let strips = strip_rects(&all, SIZE, PANEL_STRIP);
        let (w, h, t, e) = (SIZE.0, SIZE.1, PANEL_STRIP, HOLE_EDGE);
        for d in 0..t {
            assert_eq!(
                hole_rect(&strips, (d, 400)),
                (-e, 400 - HOLE, t + 2 * e, 2 * HOLE)
            );
            assert_eq!(
                hole_rect(&strips, (w - 1 - d, 300)),
                (w - t - e, 300 - HOLE, t + 2 * e, 2 * HOLE)
            );
            assert_eq!(
                hole_rect(&strips, (600, d)),
                (600 - HOLE, -e, 2 * HOLE, t + 2 * e)
            );
            assert_eq!(
                hole_rect(&strips, (600, h - 1 - d)),
                (600 - HOLE, h - t - e, 2 * HOLE, t + 2 * e)
            );
        }
        // Off the strips (not asked for): the square around the point.
        assert_eq!(
            hole_rect(&strips, (600, 300)),
            (600 - HOLE, 300 - HOLE, 2 * HOLE, 2 * HOLE)
        );
    }

    /// Whether the toplevel of `SIZE` with a left strip and a hole at `hole`
    /// takes input at `at`.
    fn takes(hole: Option<(i32, i32)>, at: (i32, i32)) -> bool {
        let (add, cut) = toplevel_input(&[Side::Left], SIZE, hole);
        add.iter().any(|&r| inside(r, at)) && !cut.is_some_and(|r| inside(r, at))
    }

    #[test]
    fn a_ring_around_the_hole_takes_input() {
        // No hole: the strips only.
        assert_eq!(
            toplevel_input(&[Side::Left], SIZE, None),
            (strip_rects(&[Side::Left], SIZE, PANEL_STRIP), None)
        );
        assert!(takes(None, (8, 400)));
        assert!(!takes(None, (40, 400)));
        // The pointer came onto the strip at (12, 400): no input across the
        // strip there, the strip beside it and the ring right next to the
        // strip take input.
        let hole = Some((12, 400));
        let x1 = PANEL_STRIP + HOLE_EDGE;
        for at in [
            (0, 400),
            (8, 400),
            (15, 400 - HOLE),
            (x1 - 1, 400 + HOLE - 1),
        ] {
            assert!(!takes(hole, at), "{at:?}");
        }
        for at in [(8, 400 - HOLE - 1), (8, 400 + HOLE), (8, 200)] {
            assert!(takes(hole, at), "strip {at:?}");
        }
        for at in [
            (x1, 400),
            (x1 + RING - 1, 400),
            (x1 + 4, 400 - HOLE - RING),
            (x1 + 4, 400 + HOLE + RING - 1),
        ] {
            assert!(takes(hole, at), "ring {at:?}");
        }
        for at in [
            (x1 + RING, 400),
            (x1 + 4, 400 + HOLE + RING),
            (x1 + 4, 400 - HOLE - RING - 1),
        ] {
            assert!(!takes(hole, at), "past the ring {at:?}");
        }
    }

    #[test]
    fn an_output_lies_where_its_mode_scale_and_transform_put_it() {
        let o = Output {
            at: (1920, -180),
            mode: Some((2560, 1440)),
            scale: 1,
            turned: false,
            ..Output::default()
        };
        let r = |l, t, rt, b| Monitor {
            left: l,
            top: t,
            right: rt,
            bottom: b,
        };
        assert_eq!(o.rect(), Some(r(1920, -180, 4480, 1260)));
        let scaled = Output { scale: 2, ..o };
        assert_eq!(scaled.rect(), Some(r(1920, -180, 3200, 540)));
        let turned = Output { turned: true, ..o };
        assert_eq!(turned.rect(), Some(r(1920, -180, 3360, 2380)));
        // Scale 0 (never sent as such) is taken as 1; no current mode: none.
        assert_eq!(Output { scale: 0, ..o }.rect(), o.rect());
        assert_eq!(Output { mode: None, ..o }.rect(), None);
    }

    #[test]
    fn an_output_at_a_fractional_scale_lies_where_xdg_output_puts_it() {
        let r = |l, t, rt, b| Monitor {
            left: l,
            top: t,
            right: rt,
            bottom: b,
        };
        // 2880 x 1620 at 1.5 beside a 1920 x 1080 at 1: KWin tells the
        // first a scale of 2, so the mode alone makes it 1440 wide and
        // leaves a gap before the second.
        let left = Output {
            at: (0, 0),
            mode: Some((2880, 1620)),
            scale: 2,
            ..Output::default()
        };
        assert_eq!(left.rect(), Some(r(0, 0, 1440, 810)));
        let left = Output {
            logical_at: Some((0, 0)),
            logical_size: Some((1920, 1080)),
            ..left
        };
        assert_eq!(left.rect(), Some(r(0, 0, 1920, 1080)));
        // The logical place wins over the output's own, the logical size
        // is taken as it is even without a current mode.
        let right = Output {
            at: (1440, 0),
            mode: None,
            scale: 1,
            logical_at: Some((1920, 0)),
            logical_size: Some((1080, 1920)),
            ..Output::default()
        };
        assert_eq!(right.rect(), Some(r(1920, 0, 3000, 1920)));
        // A position alone keeps the size from the mode.
        let moved = Output {
            logical_at: Some((-1280, 0)),
            logical_size: None,
            ..left
        };
        assert_eq!(moved.rect(), Some(r(-1280, 0, 160, 810)));
    }

    #[test]
    fn each_border_has_its_way_out() {
        let all = [Side::Left, Side::Right, Side::Top, Side::Bottom];
        assert!(went_out(&all, SIZE, (1212.0, 300.0), Some((1205.0, 300.0))));
        assert!(!went_out(
            &all,
            SIZE,
            (1205.0, 300.0),
            Some((1212.0, 300.0))
        ));
        assert!(went_out(&all, SIZE, (500.0, 0.5), Some((500.0, 6.0))));
        assert!(went_out(&all, SIZE, (500.0, 687.0), Some((500.0, 680.0))));
        assert!(!went_out(&all, SIZE, (500.0, 680.0), Some((500.0, 687.0))));
    }

    /// What a source under test reports.
    #[derive(Default)]
    struct Told {
        files: Mutex<Vec<Vec<PathBuf>>>,
        caught: Mutex<Vec<u64>>,
        away: AtomicBool,
        /// Where the cursor is at the border, and how often the system was to
        /// look again there.
        at: Mutex<Option<(i32, i32)>>,
        looks: AtomicU32,
        called_off: AtomicU32,
        crossings: AtomicU32,
    }

    impl crate::source::CursorState for Told {
        fn away(&self) -> bool {
            self.away.load(Ordering::Relaxed)
        }
        fn crossings(&self) -> u64 {
            self.crossings.load(Ordering::Relaxed).into()
        }
        fn caught_up(&self, n: u64) {
            self.caught.lock().unwrap().push(n);
        }
        fn near(&self) -> bool {
            false
        }
        fn at_border(&self) -> Option<(i32, i32)> {
            *self.at.lock().unwrap()
        }
        fn look_again(&self) {
            self.looks.fetch_add(1, Ordering::Relaxed);
        }
        fn called_off(&self) {
            self.called_off.fetch_add(1, Ordering::SeqCst);
        }
    }

    type Wired = (UnixStream, Connection, EventQueue<St>, St, Arc<Told>);

    /// A source connected to a socket whose other end is the test, as the
    /// compositor; `None` where there is no libwayland.
    fn wired(hold: bool) -> Option<Wired> {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let conn = match Connection::from_socket(theirs) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("no Wayland connection here ({e}): test skipped");
                return None;
            }
        };
        let told = Arc::new(Told::default());
        let t = told.clone();
        let on_files = OnFiles::new(
            Box::new(move |f| t.files.lock().unwrap().push(f)),
            told.clone(),
        );
        let st = St::new(on_files, |a| eprintln!("{a}"), Duration::ZERO, hold).unwrap();
        let queue = conn.new_event_queue();
        Some((ours, conn, queue, st, told))
    }

    /// The bytes of event `opcode` of object `id` with `args`.
    fn event(id: u32, opcode: u32, args: &[&[u8]]) -> Vec<u8> {
        let len = 8 + args.iter().map(|a| a.len()).sum::<usize>() as u32;
        let mut out = id.to_ne_bytes().to_vec();
        out.extend((len << 16 | opcode).to_ne_bytes());
        args.iter().for_each(|a| out.extend(*a));
        out
    }

    /// A string argument.
    fn string(s: &str) -> Vec<u8> {
        let mut out = (s.len() as u32 + 1).to_ne_bytes().to_vec();
        out.extend(s.as_bytes());
        out.resize(4 + (s.len() + 1).next_multiple_of(4), 0);
        out
    }

    #[test]
    fn a_border_gets_its_strips_on_the_monitors_there_are() {
        let m = |left, top, right, bottom| Monitor {
            left,
            top,
            right,
            bottom,
        };
        let edge = |server_monitor| Edge {
            side: Side::Top,
            server_monitor,
        };
        let row = [m(0, 0, 1920, 1080), m(1920, 0, 3200, 800)];
        assert_eq!(strip_outputs(edge(Some(1)), 2, &[]), [Some(1)]);
        // Gone, and not on another monitor in its place.
        assert!(strip_outputs(edge(Some(1)), 1, &[]).is_empty());
        assert!(strip_outputs(edge(None), 0, &[]).is_empty());
        // The whole desktop's: on each monitor that lies on it.
        assert_eq!(strip_outputs(edge(None), 2, &row), [Some(0), Some(1)]);
        let below = [m(0, 1080, 1920, 2160), m(0, 0, 1920, 1080)];
        assert_eq!(strip_outputs(edge(None), 2, &below), [Some(1)]);
        assert_eq!(strip_outputs(edge(None), 2, &row[..1]), [None]);
    }

    #[test]
    fn strips_are_placed_again_once_the_monitors_settled_and_no_drag_is_there() {
        let Some((_to, _conn, _queue, mut st, _told)) = wired(false) else {
            return;
        };
        st.outputs_changed();
        assert_eq!((st.place_in(), st.rest()), (None, None), "not placed yet");
        let now = Instant::now();
        st.placed = now.checked_sub(PLACE_EVERY);
        st.outputs_changed();
        assert!(st.place_in().is_some_and(|t| t > SETTLE / 2));
        assert!(st.rest().is_some(), "wakes for it");
        st.changed = now.checked_sub(SETTLE);
        assert_eq!(st.place_in(), Some(Duration::ZERO));
        st.sweeping = Some(now);
        assert_eq!(st.place_in(), None, "the drag ends on them first");
        st.sweeping = None;
        st.placed = Some(now);
        assert!(
            st.place_in().is_some_and(|t| t > SETTLE),
            "not over and over"
        );
    }

    /// With files of a KDE server held over a client as the monitor next to
    /// it went, the server had no strips for 30 s: the drag, ended for the
    /// strip it was over being gone, was swept for with no strip left. A
    /// file dragged to the edge meanwhile went nowhere.
    #[test]
    fn a_sweep_with_no_strip_left_does_not_hold_the_next_strips_back() {
        let Some((_to, _conn, queue, mut st, _told)) = wired(false) else {
            return;
        };
        let qh = queue.handle();
        let now = Instant::now();
        st.placed = now.checked_sub(PLACE_EVERY);
        // The drag is ended after its strip went.
        st.strip_gone(&qh);
        st.changed = now.checked_sub(SETTLE);
        st.declining = true;
        st.sweep(true, &qh);
        assert!(st.sweeping.is_none() && !st.declining);
        assert_eq!(st.place_in(), Some(Duration::ZERO));
        // Or before: the strip goes as it sweeps.
        (st.sweeping, st.declining) = (Some(now), true);
        assert_eq!(st.place_in(), None);
        st.strip_gone(&qh);
        assert!(st.sweeping.is_none() && !st.declining);
        assert!(st.place_in().is_some());
        // Where no strips were placed (the toplevel, and its cover, stay)
        // the sweep is as it was.
        st.placed = None;
        st.sweep(true, &qh);
        assert!(st.sweeping.is_some());
    }

    #[test]
    fn a_layer_strip_with_an_untold_drag_at_rest_has_the_compositor_look_again() {
        let Some((_to, _conn, _queue, mut st, told)) = wired(true) else {
            return;
        };
        let start = Instant::now();
        let mut t = 0;
        // Looks for 2 s, as the drag thread does; how often the compositor
        // was to look again.
        let mut looks = |st: &mut St| {
            told.looks.store(0, Ordering::Relaxed);
            for _ in 0..100 {
                t += 20;
                st.look_again(start + Duration::from_millis(t));
            }
            told.looks.load(Ordering::Relaxed)
        };
        *told.at.lock().unwrap() = Some((0, 540));
        assert_eq!(looks(&mut st), 0, "the strips are not up");
        st.active = true;
        assert_eq!(looks(&mut st), 12);
        assert_eq!(looks(&mut st), 0, "enough");
        *told.at.lock().unwrap() = None;
        assert_eq!(looks(&mut st), 0);
        // GNOME tells the toplevel of a drag that starts.
        *told.at.lock().unwrap() = Some((0, 540));
        st.toplevel = true;
        assert_eq!(looks(&mut st), 0);
    }

    #[test]
    fn a_late_file_list_is_not_taken_for_the_next_drags() {
        let Some((mut to, conn, mut queue, mut st, told)) = wired(true) else {
            return;
        };
        let qh = queue.handle();
        let mut send = |bytes: Vec<u8>, st: &mut St| {
            to.write_all(&bytes).unwrap();
            exchange(&conn, &queue, None, Some(Duration::from_secs(5))).unwrap();
            queue.dispatch_pending(st).unwrap();
        };
        let registry = conn.display().get_registry(&qh, ());
        let mut globals = Vec::new();
        for (name, interface) in ["wl_compositor", "wl_seat", "wl_data_device_manager"]
            .into_iter()
            .enumerate()
        {
            globals.extend(event(
                registry.id().protocol_id(),
                0,
                &[
                    &(name as u32).to_ne_bytes(),
                    &string(interface),
                    &3u32.to_ne_bytes(),
                ],
            ));
        }
        send(globals, &mut st);
        // The pointer is asked for only while the seat has one.
        let seat = st.seat.as_ref().unwrap().id().protocol_id();
        let mut asked = Vec::new();
        for has in [0u32, 1, 1, 0] {
            send(event(seat, 0, &[&has.to_ne_bytes()]), &mut st);
            asked.push(st.pointer.is_some());
        }
        assert_eq!(asked, [false, true, true, false]);
        let device = st
            .ddm
            .as_ref()
            .unwrap()
            .get_data_device(st.seat.as_ref().unwrap(), &qh, ())
            .id()
            .protocol_id();
        let surface = st.compositor.as_ref().unwrap().create_surface(&qh, ());
        let surface = surface.id().protocol_id();
        // Both drags' offers get the first id of the compositor's.
        let offer = 0xff00_0000u32;
        let mut drag = |st: &mut St| {
            let mut e = event(device, 0, &[&offer.to_ne_bytes()]);
            e.extend(event(offer, 0, &[&string(URI_LIST)]));
            let word = |v: u32| v.to_ne_bytes();
            e.extend(event(
                device,
                1,
                &[&word(1), &word(surface), &word(0), &word(0), &word(offer)],
            ));
            send(e, st);
            let o = st.over.as_ref().expect("a drag over the strips");
            assert_eq!(o.offer.id().protocol_id(), offer);
            o.list.expect("its list is being read")
        };
        let first = drag(&mut st);
        st.forget();
        let second = drag(&mut st);
        let list = |n: &str| vec![PathBuf::from(n)];
        st.lists_tx.send((first, list("/old"))).unwrap();
        st.take_lists();
        assert!(told.files.lock().unwrap().is_empty(), "the drag before's");
        assert!(st.reading.is_some(), "its own is still being read");
        st.lists_tx.send((second, list("/new"))).unwrap();
        st.take_lists();
        assert_eq!(*told.files.lock().unwrap(), [list("/new")]);
    }

    #[test]
    fn the_plain_pointer_on_a_strip_ends_a_drag_that_left_it() {
        // Whether the cursor is on a client, and whether the drag still
        // counts as over the strips after the pointer came onto one.
        for (away, kept) in [(false, false), (true, true)] {
            let Some((mut to, conn, mut queue, mut st, told)) = wired(false) else {
                return;
            };
            let qh = queue.handle();
            let mut send = |bytes: Vec<u8>, st: &mut St| {
                to.write_all(&bytes).unwrap();
                exchange(&conn, &queue, None, Some(Duration::from_secs(5))).unwrap();
                queue.dispatch_pending(st).unwrap();
            };
            let word = |v: u32| v.to_ne_bytes();
            let registry = conn.display().get_registry(&qh, ()).id().protocol_id();
            let mut globals = Vec::new();
            for (name, interface) in ["wl_compositor", "wl_seat", "wl_data_device_manager"]
                .into_iter()
                .enumerate()
            {
                let args: [&[u8]; 3] = [&word(name as u32), &string(interface), &word(3)];
                globals.extend(event(registry, 0, &args));
            }
            send(globals, &mut st);
            let seat = st.seat.clone().unwrap();
            send(event(seat.id().protocol_id(), 0, &[&word(1)]), &mut st);
            let pointer = st.pointer.as_ref().unwrap().id().protocol_id();
            let device = st.ddm.as_ref().unwrap().get_data_device(&seat, &qh, ());
            let device = device.id().protocol_id();
            let surface = st.compositor.as_ref().unwrap().create_surface(&qh, ());
            let surface = surface.id().protocol_id();
            let offer = 0xff00_0000u32;
            let mut e = event(device, 0, &[&word(offer)]);
            e.extend(event(offer, 0, &[&string(URI_LIST)]));
            let at: [&[u8]; 5] = [&word(1), &word(surface), &word(0), &word(0), &word(offer)];
            e.extend(event(device, 1, &at));
            send(e, &mut st);
            let list = vec![PathBuf::from("/a")];
            let id = st.over.as_ref().unwrap().list.unwrap();
            st.lists_tx.send((id, list.clone())).unwrap();
            st.take_lists();
            // Left: it may be on its way over.
            send(event(device, 2, &[]), &mut st);
            assert_eq!(*told.files.lock().unwrap(), [list.clone()]);
            told.away.store(away, Ordering::Relaxed);
            let at: [&[u8]; 4] = [&word(2), &word(surface), &word(0), &word(0)];
            send(event(pointer, 0, &at), &mut st);
            assert_eq!(st.left.is_some(), kept, "away {away}");
            assert_eq!(st.seen.is_some(), kept, "away {away}");
            let mut want = vec![list];
            want.extend((!kept).then(Vec::new));
            assert_eq!(*told.files.lock().unwrap(), want, "away {away}");
        }
    }

    #[test]
    fn a_drag_called_off_on_a_strip_is_over_though_its_button_is_held() {
        let Some((mut to, conn, mut queue, mut st, told)) = wired(false) else {
            return;
        };
        let qh = queue.handle();
        let mut end = to.try_clone().unwrap();
        let mut send = |bytes: Vec<u8>, st: &mut St| {
            to.write_all(&bytes).unwrap();
            exchange(&conn, &queue, None, Some(Duration::from_secs(5))).unwrap();
            queue.dispatch_pending(st).unwrap();
        };
        let word = |v: u32| v.to_ne_bytes();
        let registry = conn.display().get_registry(&qh, ()).id().protocol_id();
        let mut globals = Vec::new();
        for (name, interface) in ["wl_compositor", "wl_seat", "wl_data_device_manager"]
            .into_iter()
            .enumerate()
        {
            let args: [&[u8]; 3] = [&word(name as u32), &string(interface), &word(3)];
            globals.extend(event(registry, 0, &args));
        }
        send(globals, &mut st);
        let seat = st.seat.clone().unwrap();
        let device = st.ddm.as_ref().unwrap().get_data_device(&seat, &qh, ());
        let device = device.id().protocol_id();
        let surface = st.compositor.as_ref().unwrap().create_surface(&qh, ());
        let surface = surface.id().protocol_id();
        let offer = 0xff00_0000u32;
        let enter: [&[u8]; 5] = [&word(1), &word(surface), &word(0), &word(0), &word(offer)];
        let mut e = event(device, 0, &[&word(offer)]);
        e.extend(event(offer, 0, &[&string(URI_LIST)]));
        e.extend(event(device, 1, &enter));
        send(e, &mut st);
        let list = vec![PathBuf::from("/a")];
        let id = st.over.as_ref().unwrap().list.unwrap();
        st.lists_tx.send((id, list.clone())).unwrap();
        st.take_lists();
        st.ask(&conn);
        assert!(st.question.is_none(), "asked while it is over the strip");
        // It goes on: it is asked again later, and its files stay told.
        send(event(device, 2, &[]), &mut st);
        st.ask(&conn);
        let q = st.question.as_ref().expect("asked once it left");
        st.answers_tx.send((q.id, true)).unwrap();
        st.ask(&conn);
        assert_eq!(*told.files.lock().unwrap(), std::slice::from_ref(&list));
        // Called off: its source is gone, and the pipe is closed with
        // nothing in it, as a plain read does with the pipe sent along.
        thread::sleep(ASK_EVERY);
        st.ask(&conn);
        assert!(st.question.as_ref().unwrap().open, "asked again");
        end.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        while end.read(&mut [0; 4096]).is_ok_and(|n| n > 0) {}
        let end = Instant::now() + Duration::from_secs(5);
        while st.left.is_some() && Instant::now() < end {
            thread::sleep(Duration::from_millis(1));
            st.ask(&conn);
        }
        assert_eq!(*told.files.lock().unwrap(), [list, Vec::new()]);
        assert!(st.seen.is_none());
    }

    /// The compositor at the other end of `to` sends `bytes`.
    fn tell(
        bytes: &[u8],
        to: &mut UnixStream,
        conn: &Connection,
        queue: &mut EventQueue<St>,
        st: &mut St,
    ) {
        to.write_all(bytes).unwrap();
        exchange(conn, queue, None, Some(Duration::from_secs(5))).unwrap();
        queue.dispatch_pending(st).unwrap();
    }

    /// A drag of files comes over a strip, its list still to come; returns
    /// the data device that tells of it.
    fn files_over_a_strip(
        to: &mut UnixStream,
        conn: &Connection,
        queue: &mut EventQueue<St>,
        st: &mut St,
    ) -> u32 {
        let qh = queue.handle();
        let word = |v: u32| v.to_ne_bytes();
        let registry = conn.display().get_registry(&qh, ()).id().protocol_id();
        let mut globals = Vec::new();
        for (name, interface) in ["wl_compositor", "wl_seat", "wl_data_device_manager"]
            .into_iter()
            .enumerate()
        {
            let args: [&[u8]; 3] = [&word(name as u32), &string(interface), &word(3)];
            globals.extend(event(registry, 0, &args));
        }
        tell(&globals, to, conn, queue, st);
        let seat = st.seat.clone().unwrap();
        let device = st.ddm.as_ref().unwrap().get_data_device(&seat, &qh, ());
        let device = device.id().protocol_id();
        let surface = st.compositor.as_ref().unwrap().create_surface(&qh, ());
        let surface = surface.id().protocol_id();
        let offer = 0xff00_0000u32;
        let enter: [&[u8]; 5] = [&word(1), &word(surface), &word(0), &word(0), &word(offer)];
        let mut e = event(device, 0, &[&word(offer)]);
        e.extend(event(offer, 0, &[&string(URI_LIST)]));
        e.extend(event(device, 1, &enter));
        tell(&e, to, conn, queue, st);
        device
    }

    #[test]
    fn a_drag_that_left_waits_for_its_list_while_the_cursor_is_away() {
        let Some((mut to, conn, mut queue, mut st, told)) = wired(false) else {
            return;
        };
        let device = files_over_a_strip(&mut to, &conn, &mut queue, &mut st);
        tell(&event(device, 2, &[]), &mut to, &conn, &mut queue, &mut st);
        let (_, grace) = st.left.expect("it left");
        let ago = |by| Some((Instant::now().checked_sub(by).unwrap(), grace));
        st.left = ago(grace * 2);
        st.crossed = st.left.map(|(t, _)| t);
        assert!(st.left_for_good(), "the cursor did not cross");
        told.away.store(true, Ordering::Relaxed);
        assert!(!st.left_for_good(), "its list may still come");
        let id = st.over.as_ref().unwrap().list.unwrap();
        st.lists_tx.send((id, vec![PathBuf::from("/a")])).unwrap();
        st.take_lists();
        assert_eq!(told.files.lock().unwrap().len(), 1);
        // The hub has a while to take them from then on.
        assert!(!st.left_for_good());
        assert!(st.crossed.is_some_and(|t| t.elapsed() < grace));
        st.left = ago(grace * 2);
        assert!(st.left_for_good(), "nothing to wait for");
    }

    #[test]
    fn a_drag_that_did_not_go_over_is_ended_on_the_client_or_just_back() {
        struct Presses(Arc<AtomicU32>);
        impl StaleEscape for Presses {
            fn drag_seen(&mut self, sweeping: Option<Instant>) {
                let now = u32::from(sweeping.is_some());
                self.0.fetch_add(now, Ordering::Relaxed);
            }
        }
        // Whether the cursor is back by the time the source is told, and
        // whether Escape is pressed then.
        for (on_strip, goes_over, back, presses) in [
            (true, false, false, 0),
            (true, false, true, 1),
            (true, true, true, 0),
            (false, false, true, 0),
        ] {
            let Some((mut to, conn, mut queue, mut st, told)) = wired(false) else {
                return;
            };
            let pressed = Arc::new(AtomicU32::new(0));
            st.escape = Some(Box::new(Presses(pressed.clone())));
            if on_strip {
                files_over_a_strip(&mut to, &conn, &mut queue, &mut st);
            }
            st.note_crossings();
            told.crossings.store(1, Ordering::Relaxed);
            told.away.store(true, Ordering::Relaxed);
            st.note_crossings();
            if goes_over {
                st.decline(true);
            }
            told.away.store(!back, Ordering::Relaxed);
            st.end_unsent(&queue.handle());
            let ended = on_strip && !goes_over;
            assert_eq!(st.sweeping.is_some(), ended, "on the strip: {on_strip}");
            assert_eq!(pressed.load(Ordering::Relaxed), presses, "back: {back}");
            // Once.
            st.sweep(false, &queue.handle());
            st.end_unsent(&queue.handle());
            assert!(st.sweeping.is_none());
        }
    }

    #[test]
    fn a_drag_left_on_gnome_gets_escape_only_with_the_cursor_here() {
        struct Presses(Arc<AtomicU32>);
        impl StaleEscape for Presses {
            fn drag_seen(&mut self, sweeping: Option<Instant>) {
                let now = u32::from(sweeping.is_some());
                self.0.fetch_add(now, Ordering::Relaxed);
            }
        }
        let Some((mut to, conn, mut queue, mut st, told)) = wired(false) else {
            return;
        };
        st.toplevel = true;
        let pressed = Arc::new(AtomicU32::new(0));
        st.escape = Some(Box::new(Presses(pressed.clone())));
        let presses = || pressed.swap(0, Ordering::Relaxed);
        let device = files_over_a_strip(&mut to, &conn, &mut queue, &mut st);
        st.end_stale();
        assert_eq!(presses(), 0, "nothing crossed");
        told.away.store(true, Ordering::Relaxed);
        st.decline(true);
        st.sweep(true, &queue.handle());
        // `wl_data_device.motion`: the cover came up under the cursor held
        // at the border.
        let word = |v: u32| v.to_ne_bytes();
        let motion = event(device, 3, &[&word(0), &word(256), &word(256)]);
        tell(&motion, &mut to, &conn, &mut queue, &mut st);
        st.end_stale();
        assert_eq!(presses(), 0, "a key on the client");
        told.away.store(false, Ordering::Relaxed);
        st.end_stale();
        assert_eq!(presses(), 1, "at rest since it came back");
        tell(&motion, &mut to, &conn, &mut queue, &mut st);
        assert_eq!(presses(), 1, "it moves");
        // `wl_data_device.leave`: over the dock, or ended.
        tell(&event(device, 2, &[]), &mut to, &conn, &mut queue, &mut st);
        st.end_stale();
        assert_eq!(presses(), 0, "it left the cover");
    }

    #[test]
    fn a_drag_called_off_only_after_it_crossed_is_told() {
        let Some((mut to, conn, mut queue, mut st, told)) = wired(false) else {
            return;
        };
        let device = files_over_a_strip(&mut to, &conn, &mut queue, &mut st);
        let id = st.over.as_ref().unwrap().list.unwrap();
        st.lists_tx.send((id, vec![PathBuf::from("/a")])).unwrap();
        st.take_lists();
        st.decline(true);
        let called_off = || told.called_off.load(Ordering::SeqCst);
        // It goes on, and is asked again later, on the strip or not.
        st.ask(&conn);
        let q = st.question.as_ref().expect("asked once it crossed").id;
        tell(&event(device, 2, &[]), &mut to, &conn, &mut queue, &mut st);
        st.answers_tx.send((q, true)).unwrap();
        thread::sleep(ASK_EVERY);
        st.ask(&conn);
        assert_eq!(called_off(), 0);
        let q = st.question.as_ref().unwrap();
        assert!(q.open, "asked again");
        // Then its source is gone.
        st.answers_tx.send((q.id, false)).unwrap();
        st.ask(&conn);
        assert_eq!(called_off(), 1);
        assert!(st.over.is_none());
        // Its files went over: nothing more is told of them.
        assert_eq!(told.files.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_compositor_slow_to_read_is_waited_for() {
        let Some((mut to, conn, queue, _st, _told)) = wired(true) else {
            return;
        };
        let qh = queue.handle();
        let full = (0..1_000_000).any(|_| {
            conn.display().get_registry(&qh, ());
            conn.flush().is_err()
        });
        assert!(full, "the socket never filled up");
        let started = Instant::now();
        exchange(&conn, &queue, None, Some(Duration::from_millis(100))).unwrap();
        assert!(started.elapsed() >= Duration::from_millis(90), "no wait");
        // Once it reads on, the rest goes.
        to.set_nonblocking(true).unwrap();
        let mut buf = vec![0; 1 << 20];
        while to.read(&mut buf).is_ok_and(|n| n > 0) {}
        exchange(&conn, &queue, None, Some(Duration::from_millis(100))).unwrap();
        conn.flush().unwrap();
        drop(to);
        assert!(exchange(&conn, &queue, None, Some(Duration::from_secs(5))).is_err());
    }

    #[test]
    fn a_lost_connection_answers_every_catch_up() {
        let Some((to, conn, queue, st, told)) = wired(true) else {
            return;
        };
        drop(to);
        let (_cmds, rx) = mpsc::channel();
        run(conn, queue, st, &AtomicBool::new(false), &rx);
        assert_eq!(*told.caught.lock().unwrap(), [u64::MAX]);
    }

    #[test]
    fn a_server_with_no_drag_sleeps_until_it_is_woken() {
        let Some((_to, conn, queue, st, _told)) = wired(false) else {
            return;
        };
        let wake = st.wake.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let (tid_tx, tid) = mpsc::channel();
        let (_cmds, rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            let me = std::fs::read_link("/proc/thread-self").unwrap();
            tid_tx.send(PathBuf::from("/proc").join(me)).unwrap();
            run(conn, queue, st, &stop2, &rx);
        });
        let status = tid.recv().unwrap().join("status");
        let count = || -> u64 {
            let s = std::fs::read_to_string(&status).unwrap();
            let line = s
                .lines()
                .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"));
            line.unwrap().trim().parse().unwrap()
        };
        thread::sleep(Duration::from_millis(100));
        let before = count();
        thread::sleep(Duration::from_secs(1));
        let n = count() - before;
        assert!(n < 5, "woke {n} times");
        stop.store(true, Ordering::Relaxed);
        let started = Instant::now();
        wake.wake();
        thread.join().unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn a_file_list_too_long_is_refused_whole() {
        let read = |len: usize| {
            let (r, mut w) = std::io::pipe().unwrap();
            let writes = thread::spawn(move || w.write_all(&vec![b'a'; len]));
            let got = read_to_end(r, Duration::from_secs(30));
            let _ = writes.join().unwrap();
            got.map(|d| d.len()).map_err(|e| e.kind())
        };
        assert_eq!(read(FILES_MAX), Ok(FILES_MAX));
        assert_eq!(read(FILES_MAX + 1), Err(ErrorKind::FileTooLarge));
    }

    #[test]
    fn a_file_list_whose_pipe_stays_open_is_given_up_on() {
        let (r, mut w) = std::io::pipe().unwrap();
        w.write_all(b"file:///a\r\n").unwrap();
        let started = Instant::now();
        let e = read_to_end(r, Duration::from_millis(100)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
        let (r, mut w) = std::io::pipe().unwrap();
        let writes = thread::spawn(move || {
            for part in [&b"file:///a\r\n"[..], b"file:///b\r\n"] {
                w.write_all(part).unwrap();
                thread::sleep(Duration::from_millis(20));
            }
        });
        let list = read_to_end(r, Duration::from_secs(5)).unwrap();
        writes.join().unwrap();
        assert_eq!(list, b"file:///a\r\nfile:///b\r\n");
    }
}
