//! Dropping on the server the files of a drag that came over from a client.
//!
//! The engine lets the cursor leave a client with a button held when that
//! client reports a file drag over the side it leaves through, and puts out
//! `Out::SinkStart`: the copy id and top-level names of the drag, and the
//! buttons held. The client sends the files over its file channel; the hub
//! tells how they come with [`SinkFiles::coming`] and hands them on with
//! [`SinkFiles::files`] once they are in and checked.
//!
//! The server never saw the press: the capture swallowed it while the cursor
//! was on the client. [`ServerSink::start`] starts a drag here with the
//! [`dnd::sink::Drag`] core the clients use, through a [`Host`] that puts the
//! press in on this computer. The release of the real button is swallowed by
//! the engine and comes as [`ServerSink::up`]. On a sink that streams
//! ([`DragSink::streams`]) the drop happens then, whatever the size of the
//! copy, and the target reads the files while they still come; the drag
//! ends there. Otherwise the drop happens when the files are in, and is
//! called off when nothing of them came for [`dnd::sink::HOLD_TIMEOUT`].
//! [`SinkFiles::cancel`] calls it off without a drop, and so do the cursor
//! leaving for a client ([`ServerSink::leave`]) but for a drag that goes on
//! there with it (see [`CarriedOn`]: the hub relays its copy), Escape here
//! ([`ServerSink::escape`]) and the capture stopping ([`ServerSink::stop`]).
//! A drag called off here is told to the hub ([`CalledOff`]), which stops
//! its copy where it comes from if it is still coming. How each drop ended
//! is told to the hub too ([`Landed`]), which tells the client the drag
//! came from.
//!
//! The copy is the core's to remove once its drag is over and it is in
//! (see `dnd::sink`): at once when the drag was called off, and when it
//! dropped streamed, once the target is done reading it (the mount it
//! reads through keeps the folder till then, see `clip::files::keep`). A
//! copy dropped as files of their own goes at once when the sink tells
//! that nothing took the drop; else it stays for the next copy to remove,
//! or a while: nothing tells when its target is done. A copy in before its
//! drag came waits for it, and goes once none is to come: a newer drag
//! came, it was called off, or more copies came in before theirs.
//!
//! On macOS the sink is the clients' (`dnd::sink_mac`): the press lands on
//! its panel under the cursor and starts an `NSDraggingSession` there. Its
//! buttons are posted after the capture's event tap, and a copy still coming
//! is dragged as file promises, which drop at the release.
//!
//! In an X11 session the capture cannot swallow the release: the sink's
//! drag grabs the pointer and the real release drops, whatever the core
//! holds back; a copy not all in yet has its file list held back instead
//! (see `dnd::sink_x11`).
//!
//! In a Wayland session with the input capture portal (GNOME, KDE Plasma)
//! the same goes, and the capture does not even see the release: the
//! compositor gets it. The press goes in through the RemoteDesktop portal
//! (`remote_desktop`), and the sink's drag tells how it ended
//! ([`ServerSink::on_release`]) for the capture to hand the release to the
//! engine. Without the pointer granted there no drag starts here.

use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicU8;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use clip::files::{Finished, Reason, Watcher};
use dnd::Log;
use dnd::sink::{
    Beginner, Drag, DragCtl, DragSink, HeldBack, Host, Input, Landing, Remove, SharedSink,
};
use dnd::stream::Feed;
use proto::{Msg, Spot};

use crate::SinkFiles;

/// How long a button-up waits at most for the drag to be taken
/// ([`DragSink::starting`]), with no [`Beginner`] to wait for it.
#[cfg(any(target_os = "linux", test))]
const FOLLOWS_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// The server's side of a file drag from a client; see the module comment.
/// The capture calls `start` and `up`, the hub the [`SinkFiles`] calls: the
/// files come in, or the copy is called off (no drop, only the button goes
/// up). Calls return at once.
pub(crate) trait ServerSink: SinkFiles {
    /// A drag of copy `id`, the top-level items `names`, came over with
    /// `buttons` (bit `n`: button `n`) held: starts it here.
    fn start(&self, id: u64, names: Vec<String>, buttons: u32);

    /// The real `button` of the drag went up (the engine swallowed it).
    fn up(&self, button: u8);

    /// The user's `button` went down or up on the server, after the button
    /// of a drag did: true when it waits for that one to go in, which waits
    /// for the drag to begin. The capture swallows it, and it goes in after
    /// that where it was made. False by default.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn holds(&self, button: u8, down: bool) -> bool {
        let _ = (button, down);
        false
    }

    /// The buttons (bit `n`: button `n`) put in down for the drag of the last
    /// [`ServerSink::start`], up again or not: the system knows them from then
    /// on. None by default.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn put_down(&self) -> u32 {
        0
    }

    /// The cursor left the server for a client: a drop still to come would
    /// land wherever the cursor is then. Calls the drag off. Does nothing by
    /// default.
    fn leave(&self) {}

    /// Whether the drag of the last [`ServerSink::start`] is over as the
    /// system tells: it dropped, or its button did not get through. False by
    /// default.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn is_over(&self) -> bool {
        false
    }

    /// Escape went down here: the system's drag ends, and so does this one.
    /// Does nothing by default.
    fn escape(&self) {}

    /// The capture stopped: the engine no longer swallows the release of
    /// the drag's button, which would drop before the files are in. Calls
    /// the drag off and lets go of the buttons put in down for it. Does
    /// nothing by default.
    fn stop(&self) {}

    /// Where the capture does not see the drag's button go up (the input
    /// capture portal): `released` is told when the system's drag of the
    /// sink is over there, with its copy id (a newer drag may have come
    /// since), `true` when it dropped (the button went up over
    /// a target) and `false` when it ended any other way, or did not start.
    /// Replaces what was told before. Does nothing by default: the capture
    /// sees the release itself.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn on_release(&self, released: Released) {
        let _ = released;
    }

    /// Whether the sink's drag holds the pointer now, which the capture then
    /// cannot grab: it lets go of it once its button is up, or soon after
    /// [`ServerSink::leave`]. False by default.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn holds_pointer(&self) -> bool {
        false
    }

    /// Whether drags can be dropped here: false once what the sink needs
    /// of the system was refused (the RemoteDesktop pointer). True by
    /// default.
    fn drops(&self) -> bool {
        true
    }
}

/// See [`ServerSink::on_release`].
pub(crate) type Released = Box<dyn Fn(u64, bool) + Send>;

/// Where a sink keeps what [`ServerSink::on_release`] was told.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
type ReleaseSlot = Arc<Mutex<Option<Released>>>;

/// Told `true` when a drag of the sink begins here and `false` when it ends
/// (dropped or called off; a drop that goes before the files are in ends it
/// too, while the target still reads them): the server's own drag source
/// must not carry it back to a client meanwhile.
pub(crate) type Sinking = Box<dyn Fn(bool) + Send + Sync>;

/// Told the copy id of a drag the sink called off (see the module comment).
pub(crate) type CalledOff = Arc<dyn Fn(u64) + Send + Sync>;

/// Told the copy id of a drag whose drop ended here, and whether it was
/// taken (`Msg::DragLanded` of the core).
pub(crate) type Landed = Arc<dyn Fn(u64, bool) + Send + Sync>;

/// Told when what [`ServerSink::drops`] says may have changed.
pub(crate) type DropsChanged = Arc<dyn Fn() + Send + Sync>;

/// Whether the drag of a copy went on from the server to a client with the
/// cursor (see `drag::RemoteDrag::carry_on`): the cursor leaving then hands
/// it on instead of calling it off, and its copy is the hub's from then on.
pub(crate) type CarriedOn = Arc<dyn Fn(u64) -> bool + Send + Sync>;

/// The server sink of this system, telling `sinking` when its drag goes on,
/// `called_off` when it calls one off, `landed` how each drop ended and
/// `drops_changed` when it may have come to drop or not, and asking
/// `carried_on` whether a drag the cursor left with went on; `None` when it
/// has none (no dropping on the server).
pub(crate) fn open_server_sink(
    log: Log,
    sinking: Sinking,
    called_off: CalledOff,
    landed: Landed,
    drops_changed: DropsChanged,
    carried_on: CarriedOn,
) -> Option<Arc<dyn ServerSink>> {
    // Only the portal's sink may come to drop or not.
    #[cfg(not(target_os = "linux"))]
    let _ = drops_changed;
    #[cfg(windows)]
    {
        let host = WinHost { log };
        let sink = Box::new(dnd::WinSink::new(log).own_buttons());
        queued(
            Dropper::apart(sink, host, clip::files::incoming_root(), sinking)
                .map(|d| d.telling(called_off, landed).carrying(carried_on)),
            log,
        )
    }
    #[cfg(target_os = "linux")]
    {
        if !crate::x11::x11_session() {
            if crate::wlr::running() || std::env::var_os("WAYLAND_DISPLAY").is_none() {
                let _ = (sinking, carried_on);
                return None;
            }
            return open_portal_sink(log, sinking, called_off, landed, drops_changed, carried_on);
        }
        let host = match dnd::sink_x11::XtestButtons::open() {
            Ok(buttons) => X11Host { log, buttons },
            Err(e) => {
                log(format_args!("file drag from a client: off: {e}"));
                return None;
            }
        };
        let sink = dnd::sink_x11::X11Sink::grabbing(log);
        let held = sink.pointer_held();
        let d = Dropper::new(Box::new(sink), host, clip::files::incoming_root(), sinking)
            .map(|d| d.telling(called_off, landed).carrying(carried_on));
        match d.and_then(|d| Queued::start(d, None)) {
            Ok(mut q) => {
                q.held = held;
                Some(Arc::new(q))
            }
            Err(e) => {
                log(format_args!("file drag from a client: off: {e}"));
                None
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let host = MacHost { log };
        let sink = Box::new(dnd::sink_mac::MacDragSink::new(log));
        // A copy whose promised files were all cancelled in Finder is not
        // read by anything any more.
        dnd::sink_mac::stop_copies_with(clip::files::cancel_copy);
        queued(
            Dropper::new(sink, host, clip::files::incoming_root(), sinking)
                .map(|d| d.telling(called_off, landed).carrying(carried_on)),
            log,
        )
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (log, sinking, called_off, landed, carried_on);
        None
    }
}

/// The sink of a Wayland session with the input capture portal (see the
/// module comment).
#[cfg(target_os = "linux")]
fn open_portal_sink(
    log: Log,
    sinking: Sinking,
    called_off: CalledOff,
    landed: Landed,
    drops_changed: DropsChanged,
    carried_on: CarriedOn,
) -> Option<Arc<dyn ServerSink>> {
    let slot: ReleaseSlot = Arc::default();
    let told = slot.clone();
    let ended: dnd::sink_wayland::Ended = Arc::new(move |id, dropped| {
        if let Some(f) = &*lock(&told) {
            f(id, dropped);
        }
    });
    let drag = Arc::new(AtomicU64::new(0));
    let pressed = Arc::new(AtomicU8::new(NONE));
    let (down, not_pressed, newest) = (pressed.clone(), ended.clone(), drag.clone());
    let click = Arc::new(move |id| {
        if newest.load(Ordering::Acquire) != id {
            // The button down is of a newer drag.
            return;
        }
        let held = down.swap(NONE, Ordering::AcqRel);
        if held != NONE {
            crate::remote_desktop::let_go(held);
        }
        let other = if held == proto::BUTTON_MIDDLE {
            proto::BUTTON_RIGHT
        } else {
            proto::BUTTON_MIDDLE
        };
        for down in [true, false] {
            if let Err(e) = crate::remote_desktop::button(other, down) {
                log(format_args!(
                    "file drag from a client: click: {e}; drag called off"
                ));
                not_pressed(id, false);
                return;
            }
        }
    });
    let (down, not_pressed, newest) = (pressed.clone(), ended.clone(), drag.clone());
    let press = Arc::new(move |id, button, is_down: bool| {
        if newest.load(Ordering::Acquire) != id {
            return;
        }
        if !is_down {
            let held = down.compare_exchange(button, NONE, Ordering::AcqRel, Ordering::Acquire);
            if held.is_ok() {
                crate::remote_desktop::let_go(button);
            }
            return;
        }
        down.store(button, Ordering::Release);
        let put = if crate::remote_desktop::on_kwin() {
            down_again(
                button,
                crate::remote_desktop::let_go,
                crate::remote_desktop::button,
            )
        } else {
            crate::remote_desktop::button(button, true)
        };
        if let Err(e) = put {
            down.store(NONE, Ordering::Release);
            log(format_args!(
                "file drag from a client: press: {e}; drag called off"
            ));
            not_pressed(id, false);
        }
    });
    // A move by nothing: KWin looks under the cursor for it.
    let nudge: Option<dnd::sink_wayland::Stir> = crate::remote_desktop::on_kwin()
        .then(|| Arc::new(|| crate::remote_desktop::push(vec![(0, 0)])) as _);
    let held = dnd::sink_wayland::Held {
        drag: drag.clone(),
        ended: ended.clone(),
        click,
        press,
        nudge,
    };
    let sink = Box::new(Pressed {
        inner: Box::new(dnd::sink_wayland::WaylandSink::held(log, held)),
        drag: drag.clone(),
        ended: ended.clone(),
    });
    let host = PortalHost {
        log,
        drag,
        pressed,
        ended,
        put: crate::remote_desktop::button,
    };
    let d = Dropper::new(sink, host, clip::files::incoming_root(), sinking)
        .map(|d| d.telling(called_off, landed).carrying(carried_on));
    match d.and_then(|d| Queued::start(d, Some(slot))) {
        Ok(mut q) => {
            // Asked for still: drags go over meanwhile, until the answer.
            q.drops = || crate::remote_desktop::pointer() != crate::remote_desktop::Grant::No;
            crate::remote_desktop::on_answer(Box::new(move || drops_changed()));
            Some(Arc::new(q))
        }
        Err(e) => {
            log(format_args!("file drag from a client: off: {e}"));
            None
        }
    }
}

/// `d` on a thread of its own, or `None` (logged) when it did not start.
#[cfg_attr(
    not(any(windows, target_os = "linux", target_os = "macos")),
    allow(dead_code)
)]
fn queued<H: Host + Clone + 'static>(
    d: Result<Dropper<H>, String>,
    log: Log,
) -> Option<Arc<dyn ServerSink>> {
    match d.and_then(|d| Queued::start(d, None)) {
        Ok(q) => Some(Arc::new(q)),
        Err(e) => {
            log(format_args!("file drag from a client: off: {e}"));
            None
        }
    }
}

/// How many copies called off before their drag came [`Dropper`] keeps.
const CALLED_OFF_MAX: usize = 8;
/// Evdev code of Escape, as [`Input::Key`] takes it.
const KEY_ESC: u32 = 1;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The lowest button held in `buttons` (bit `n`: button `n`).
fn lowest(buttons: u32) -> Option<u8> {
    (buttons != 0).then(|| buttons.trailing_zeros() as u8)
}

fn bit(button: u8) -> u32 {
    1u32.checked_shl(u32::from(button)).unwrap_or(0)
}

/// A [`DragSink`] that says whether its drag goes on.
struct Tracked {
    inner: Box<dyn DragSink>,
    dragging: Arc<AtomicBool>,
    sinking: Sinking,
    /// See [`WentIn`].
    went_in: Arc<WentIn>,
}

/// The buttons that went in for the drag begun last, after its `begin`.
#[derive(Default)]
struct WentIn {
    /// The number of the drag in the upper half, its buttons in the lower.
    now: AtomicU64,
    /// The number of the last drag that is over as the system tells.
    over: AtomicU64,
}

impl WentIn {
    /// Drag `n` starts: none went in for it.
    fn starts(&self, n: u64) {
        self.now.store(n << 32, Ordering::Release);
    }

    fn pressed(&self, button: u8) {
        self.now.fetch_or(bit(button).into(), Ordering::AcqRel);
    }

    /// The number of the drag started last.
    fn number(&self) -> u64 {
        self.now.load(Ordering::Acquire) >> 32
    }

    /// Drag `n` is over as the system tells: it dropped, or its press did not
    /// get through.
    fn over(&self, n: u64) {
        self.over.fetch_max(n, Ordering::AcqRel);
    }

    fn is_over(&self, n: u64) -> bool {
        self.over.load(Ordering::Acquire) == n
    }

    /// Bit `n`: button `n`.
    fn buttons(&self) -> u32 {
        self.now.load(Ordering::Acquire) as u32
    }

    /// Those of drag `n`, if that is the one started last.
    fn of(&self, n: u64) -> u32 {
        let now = self.now.load(Ordering::Acquire);
        if now >> 32 == n { now as u32 } else { 0 }
    }
}

impl Tracked {
    fn set(&self, on: bool) {
        self.dragging.store(on, Ordering::Release);
        (self.sinking)(on);
    }
}

impl DragSink for Tracked {
    fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
        let r = self.inner.begin(paths);
        self.set(r.is_ok());
        r
    }

    fn streams(&self) -> bool {
        self.inner.streams()
    }

    fn begin_streamed(&mut self, paths: Vec<PathBuf>, feed: Arc<Feed>) -> Result<(), String> {
        let r = self.inner.begin_streamed(paths, feed);
        self.set(r.is_ok());
        r
    }

    fn cancel(&mut self) {
        self.inner.cancel();
        self.set(false);
    }

    fn dropped(&mut self) {
        self.inner.dropped();
        self.set(false);
    }

    fn press_after_begin(&self) -> bool {
        self.inner.press_after_begin()
    }

    fn pressed(&mut self, button: u8) {
        self.went_in.pressed(button);
        self.inner.pressed(button);
    }

    fn blocked(&mut self) {
        self.went_in.over(self.went_in.number());
        self.inner.blocked();
    }

    fn watch(&mut self, off: Arc<AtomicBool>) {
        self.inner.watch(off);
    }

    fn calling_off(&mut self) -> Option<Box<dyn Fn() + Send>> {
        self.inner.calling_off()
    }

    fn starting(&mut self) -> Option<Receiver<()>> {
        self.inner.starting()
    }

    fn ending(&mut self) -> Option<Receiver<()>> {
        self.inner.ending()
    }

    fn left_only(&self) -> bool {
        self.inner.left_only()
    }

    fn files_in(&mut self) {
        self.inner.files_in();
    }

    fn taking(&self) -> Option<bool> {
        self.inner.taking()
    }

    fn landing(&mut self, landing: Landing) {
        let (went_in, n) = (self.went_in.clone(), self.went_in.number());
        self.inner
            .landing(landing.telling(Box::new(move || went_in.over(n))));
    }

    fn keep(&mut self, lease: dnd::sink::Lease) {
        self.inner.keep(lease);
    }
}

/// The drop on this computer: [`Drag`] with `H` putting the buttons in.
/// Calls block (the sink's `begin` waits for its window), but on a sink
/// begun apart ([`Dropper::apart`]).
struct Dropper<H> {
    ctl: DragCtl,
    /// The sink the core drives.
    sink: SharedSink,
    /// Copies in before their drag came, newest last. One goes once no
    /// drag is to come for it: a newer drag came, it was called off, or
    /// more came in.
    in_early: VecDeque<u64>,
    watcher: Watcher,
    host: H,
    /// Where received copies go; `None`: file copy is off.
    root: Option<PathBuf>,
    /// Bit `n`: button `n` was put in down here and is not up yet.
    pressed: u32,
    /// The drags begin on a [`Beginner`], and a button in `pressed` may
    /// still wait for its own ([`Tracked::went_in`]).
    apart: bool,
    went_in: Arc<WentIn>,
    /// The number of the drag that starts next, for [`WentIn`].
    number: u64,
    dragging: Arc<AtomicBool>,
    /// The copy whose drag came last.
    started: Option<u64>,
    /// Copies called off before their drag came, newest last: the hub's
    /// calls and the capture's are not in step.
    called_off: VecDeque<u64>,
    /// The copies in whole of the drags that came last, newest last: one
    /// called off before is not stopped where it comes from.
    ins: Arc<Mutex<VecDeque<u64>>>,
    /// Where the core tells of a drag it called off.
    told: Arc<Mutex<Option<CalledOff>>>,
    /// Where the core tells how the drop of a drag ended.
    landed: Arc<Mutex<Option<Landed>>>,
    /// How the core removes the copies of its drags.
    remove: Arc<Mutex<Remove>>,
    /// See [`CarriedOn`].
    carried_on: CarriedOn,
    /// The copy whose drag went on to a client last.
    handed_on: Option<u64>,
}

impl<H: Host + Clone + 'static> Dropper<H> {
    #[cfg_attr(all(windows, not(test)), allow(dead_code))]
    fn new(
        sink: Box<dyn DragSink>,
        host: H,
        root: Option<PathBuf>,
        sinking: Sinking,
    ) -> Result<Self, String> {
        Self::made(sink, host, root, sinking, false)
    }

    /// Begins its drags on a thread of their own: the buttons that come
    /// while one begins, and until its sink lets them in, wait for it
    /// and go in where they were made.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    fn apart(
        sink: Box<dyn DragSink>,
        host: H,
        root: Option<PathBuf>,
        sinking: Sinking,
    ) -> Result<Self, String> {
        Self::made(sink, host, root, sinking, true)
    }

    fn made(
        sink: Box<dyn DragSink>,
        host: H,
        root: Option<PathBuf>,
        sinking: Sinking,
        apart: bool,
    ) -> Result<Self, String> {
        let went_in = Arc::<WentIn>::default();
        let dragging = Arc::new(AtomicBool::new(false));
        let remove: Arc<Mutex<Remove>> = {
            let host = Mutex::new(host.clone());
            Arc::new(Mutex::new(Arc::new(move |id, dir| {
                lock(&host).log(format_args!(
                    "file drag from a client: copy {id:016x} removed once nothing reads it"
                ));
                dnd::sink::remove_later(dir);
            })))
        };
        let tracked: Box<dyn DragSink> = Box::new(Tracked {
            inner: sink,
            dragging: dragging.clone(),
            sinking,
            went_in: went_in.clone(),
        });
        let (log, told_to) = (host.clone(), Arc::new(Mutex::new(None::<CalledOff>)));
        let landed_to = Arc::new(Mutex::new(None::<Landed>));
        let ins = Arc::new(Mutex::new(VecDeque::new()));
        // The core tells the server of a drag it calls off: the hub stops
        // the copy if it still comes (the core removes it once it is in).
        let reply = {
            let (ins, told, landed) = (ins.clone(), told_to.clone(), landed_to.clone());
            Box::new(move |m: Msg| {
                if let Msg::DragLanded { transfer_id, taken } = m
                    && let Some(f) = &*lock(&landed)
                {
                    f(transfer_id, taken);
                }
                if let Msg::DragCancel { transfer_id } = m {
                    log.log(format_args!(
                        "file drag from a client: drop of copy {transfer_id:016x} called off here"
                    ));
                    let still_coming = !lock(&ins).contains(&transfer_id);
                    if still_coming && let Some(f) = &*lock(&told) {
                        f(transfer_id);
                    }
                }
            })
        };
        let removing: Remove = {
            let remove = remove.clone();
            Arc::new(move |id, dir| {
                let f = lock(&remove).clone();
                f(id, dir);
            })
        };
        let sink: SharedSink = Arc::new(Mutex::new(tracked));
        let mut drag = Drag::new(sink.clone(), host.clone(), reply).removing(removing);
        if apart {
            let beginner = Beginner::start(sink.clone())
                .map_err(|e| format!("starting the thread that begins drags: {e}"))?;
            drag = drag.apart(&beginner);
        }
        let ctl = DragCtl::start(drag).map_err(|e| format!("starting the drag timer: {e}"))?;
        let watcher = ctl.watcher();
        Ok(Dropper {
            ctl,
            sink,
            in_early: VecDeque::new(),
            watcher,
            host,
            root,
            pressed: 0,
            apart,
            went_in,
            number: 0,
            dragging,
            started: None,
            called_off: VecDeque::new(),
            ins,
            told: told_to,
            landed: landed_to,
            remove,
            carried_on: Arc::new(|_| false),
            handed_on: None,
        })
    }

    /// Asks `carried_on` whether a drag the cursor left with went on.
    fn carrying(mut self, carried_on: CarriedOn) -> Self {
        self.carried_on = carried_on;
        self
    }

    /// Tells `called_off` of the drags called off here from now on, and
    /// `landed` how their drops ended.
    fn telling(self, called_off: CalledOff, landed: Landed) -> Self {
        *lock(&self.told) = Some(called_off);
        *lock(&self.landed) = Some(landed);
        self
    }

    fn log(&self, args: fmt::Arguments<'_>) {
        self.host.log(args);
    }

    /// Removes the received copy `id`, which no drop is to read.
    fn remove_copy(&self, id: u64, why: &str) {
        self.log(format_args!(
            "file drag from a client: copy {id:016x} in, but {why}"
        ));
        if let Some(root) = &self.root {
            let remove = lock(&self.remove).clone();
            remove(id, &root.join(clip::files::dir_name(id)));
        }
    }

    /// Takes copy `id` out of those in before their drag: true when it was.
    fn take_early(&mut self, id: u64) -> bool {
        let i = self.in_early.iter().position(|&c| c == id);
        i.and_then(|i| self.in_early.remove(i)).is_some()
    }

    fn start(&mut self, id: u64, names: Vec<String>, buttons: u32) {
        // The drags come in order: none is to come for those before.
        let before: Vec<u64> = self.in_early.iter().copied().filter(|&c| c != id).collect();
        for c in before {
            self.take_early(c);
            self.remove_copy(c, "a newer drag came first");
        }
        if let Some(i) = self.called_off.iter().position(|&c| c == id) {
            self.called_off.remove(i);
            self.log(format_args!(
                "file drag from a client: copy {id:016x} was called off before its drag came; not started"
            ));
            return;
        }
        let Some(button) = lowest(buttons) else {
            self.log(format_args!(
                "file drag from a client: copy {id:016x} came without a button held"
            ));
            return;
        };
        self.log(format_args!(
            "file drag from a client: copy {id:016x} ({} items) came over with button {button} (buttons {buttons:#x})",
            names.len()
        ));
        let dir = self
            .root
            .as_ref()
            .map(|r| r.join(clip::files::dir_name(id)));
        if self.handed_on == Some(id) {
            // Back here after it went on to a client and on from there.
            self.handed_on = None;
        }
        self.started = Some(id);
        self.went_in.starts(self.number);
        match self.ctl.files_pressed(id, &names, dir.as_deref(), button) {
            // The core put the press in itself.
            None => self.pressed |= bit(button),
            Some(cmd) if self.dragging.load(Ordering::Acquire) => {
                if let Input::Button { button, down } = cmd {
                    self.host.button(button, down);
                }
                self.pressed |= bit(button);
            }
            Some(_) => self.log(format_args!(
                "file drag from a client: copy {id:016x} is not dragged here; button {button} stays up"
            )),
        }
        if self.take_early(id) && self.dragging.load(Ordering::Acquire) {
            lock(&self.sink).files_in();
        }
    }

    fn files(&mut self, id: u64, paths: Vec<PathBuf>) {
        {
            let mut ins = lock(&self.ins);
            if ins.len() == CALLED_OFF_MAX {
                ins.pop_front();
            }
            ins.push_back(id);
        }
        let taken = (self.watcher)(&Finished::Received { id, paths });
        if taken {
            if self.started == Some(id) && self.dragging.load(Ordering::Acquire) {
                lock(&self.sink).files_in();
            }
            return;
        }
        if self.handed_on == Some(id) {
            self.log(format_args!(
                "file drag from a client: files of copy {id:016x} in; its drag went on to a client"
            ));
            return;
        }
        if self.started == Some(id) {
            // Its drag is over: the core removes it.
            self.log(format_args!(
                "file drag from a client: files of copy {id:016x} in after its drag"
            ));
            return;
        }
        if self.called_off.contains(&id) {
            self.remove_copy(id, "it was called off before its drag came");
            return;
        }
        self.log(format_args!(
            "file drag from a client: files of copy {id:016x} in before its drag"
        ));
        if self.in_early.len() == CALLED_OFF_MAX
            && let Some(old) = self.in_early.pop_front()
        {
            self.remove_copy(old, "more copies came in before their drags");
        }
        self.in_early.push_back(id);
    }

    fn coming(&mut self, f: Finished) {
        (self.watcher)(&f);
    }

    fn cancel(&mut self, id: u64) {
        if self.started == Some(id) {
            self.ctl.server_cancel(id);
            (self.watcher)(&Finished::ReceiveFailed {
                id,
                why: Reason::CalledOff.to_string(),
            });
            return;
        }
        // Dropped before a drag that came after it: its target reads it.
        if self
            .ctl
            .dropped_not_coming(id, &Reason::CalledOff.to_string())
        {
            return;
        }
        if self.take_early(id) {
            self.remove_copy(id, "it was called off before its drag came");
        }
        self.call_off_early(id);
    }

    /// Copy `id` is called off before its drag came: the drag is not
    /// started, and its files, when they come, are removed.
    fn call_off_early(&mut self, id: u64) {
        if self.called_off.len() == CALLED_OFF_MAX {
            self.called_off.pop_front();
        }
        self.called_off.push_back(id);
    }

    /// `at`: where the cursor was as it went up, when known. The calls wait
    /// for a drag that takes long to begin, and the drop is for there.
    fn up(&mut self, button: u8, at: Option<Spot>) {
        if self.pressed & bit(button) == 0 {
            self.log(format_args!(
                "file drag from a client: button {button} went up but was not put in down here"
            ));
            return;
        }
        self.pressed &= !bit(button);
        // Thrown over, the button was up by the time the drag began: it would
        // drop before the window under the cursor took the drag.
        #[cfg(any(target_os = "linux", test))]
        if !self.apart {
            let follows = lock(&self.sink).starting();
            if let Some(follows) = follows {
                let _ = follows.recv_timeout(FOLLOWS_WAIT);
            }
        }
        if let Some(at) = at {
            self.ctl.late_button(button, false, at);
            return;
        }
        if let Some(Input::Button { button, down }) = self.ctl.cmd(Input::Button {
            button,
            down: false,
        }) {
            // No drag holds it (called off, or never begun): let it go.
            self.host.button(button, down);
        }
    }

    /// A button of the user's after that of a drag, made at `at`
    /// ([`ServerSink::holds`]).
    fn click(&mut self, button: u8, down: bool, at: Option<Spot>) {
        match at {
            Some(at) => self.ctl.late_button(button, down, at),
            None => {
                if let Some(Input::Button { button, down }) =
                    self.ctl.cmd(Input::Button { button, down })
                {
                    self.host.button(button, down);
                }
            }
        }
    }

    fn leave(&mut self) {
        let handing = self
            .started
            .filter(|&id| self.handed_on != Some(id) && (self.carried_on)(id));
        if let Some(id) = handing {
            self.log(format_args!(
                "file drag from a client: copy {id:016x} went on to a client with the cursor"
            ));
            self.handed_on = Some(id);
            self.take_early(id);
            self.ctl.hand_on(id);
            return;
        }
        if self.dragging.load(Ordering::Acquire) {
            self.log(format_args!(
                "file drag from a client: the cursor left the server before the drop"
            ));
        }
        let _ = self.ctl.cmd(Input::Leave);
    }

    fn escape(&mut self) {
        if self.dragging.load(Ordering::Acquire) {
            self.log(format_args!("file drag from a client: Escape here"));
        }
        let _ = self.ctl.cmd(Input::Key {
            code: KEY_ESC,
            down: true,
        });
    }

    fn stop(&mut self) {
        if self.dragging.load(Ordering::Acquire) || self.pressed != 0 {
            self.log(format_args!(
                "file drag from a client: the capture stopped (buttons put in down {:#x}): calling the drag off",
                self.pressed
            ));
        }
        // Off first, so that the button-ups after it do not drop.
        let _ = self.ctl.cmd(Input::Leave);
        if self.apart {
            // One that waited for its drag never went in.
            self.pressed &= self.went_in.buttons();
        }
        for button in 0..u32::BITS as u8 {
            if self.pressed & bit(button) != 0 {
                self.host.button(self.ctl.let_go(button), false);
            }
        }
        self.pressed = 0;
    }
}

enum Call {
    Start {
        /// How many came before, and this one.
        number: u64,
        id: u64,
        names: Vec<String>,
        buttons: u32,
    },
    Files {
        id: u64,
        paths: Vec<PathBuf>,
    },
    Coming(Finished),
    Cancel(u64),
    Up(u8, Option<Spot>),
    Click(u8, bool, Option<Spot>),
    Leave,
    Escape,
    Stop,
}

/// Whether the user's buttons wait for a drop ([`ServerSink::holds`]). Asked
/// on the capture's thread, which must not wait for the others.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
struct Gate {
    held_back: HeldBack,
    /// The button of a drag went up, and nothing said yet that it is in.
    on: AtomicBool,
    /// The calls of buttons not through yet: what comes after goes after
    /// them.
    waiting: Arc<AtomicUsize>,
    /// Bit `n`: button `n` went down here, and is to go up here.
    down: AtomicU32,
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
impl Gate {
    /// A call [`Gate::waiting`] counts is through.
    fn through(waiting: &AtomicUsize) {
        waiting.fetch_sub(1, Ordering::AcqRel);
    }

    fn holds(&self, button: u8, down: bool) -> bool {
        let b = bit(button);
        if !down {
            return self.down.fetch_and(!b, Ordering::AcqRel) & b != 0;
        }
        if !self.on.load(Ordering::Acquire) {
            return false;
        }
        // In this order: a call that is through left the core with what it
        // holds back.
        if self.waiting.load(Ordering::Acquire) == 0 && !self.held_back.now() {
            self.on.store(false, Ordering::Release);
            return false;
        }
        self.down.fetch_or(b, Ordering::AcqRel);
        true
    }
}

/// A [`Dropper`] on a thread of its own, so that the capture hook and the
/// hub never wait for it; calls run in the order they are made.
struct Queued {
    calls: Mutex<Sender<Call>>,
    /// Where the sink's drag tells how it ended, when it does.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    released: Option<ReleaseSlot>,
    /// See [`ServerSink::drops`].
    drops: fn() -> bool,
    /// Where the cursor is, where the host can put a button in at a place it
    /// left since ([`Host::late_button`]).
    cursor: fn() -> Option<Spot>,
    /// See [`Gate::waiting`].
    waiting: Arc<AtomicUsize>,
    /// `None`: nothing of the user's is held back.
    gate: Option<Gate>,
    /// The number of the last [`Call::Start`].
    starts: AtomicU32,
    went_in: Arc<WentIn>,
    /// See [`ServerSink::holds_pointer`].
    #[cfg(target_os = "linux")]
    held: dnd::sink_x11::PointerHeld,
}

impl Queued {
    fn start<H: Host + Clone + 'static>(
        mut d: Dropper<H>,
        released: Option<ReleaseSlot>,
    ) -> Result<Queued, String> {
        let (tx, rx) = mpsc::channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let went_in = d.went_in.clone();
        let count = waiting.clone();
        let gate = d.apart.then(|| Gate {
            held_back: d.ctl.held_back(),
            on: AtomicBool::new(false),
            waiting: waiting.clone(),
            down: AtomicU32::new(0),
        });
        thread::Builder::new()
            .name("server-sink".into())
            .spawn(move || {
                for call in rx {
                    match call {
                        Call::Start {
                            number,
                            id,
                            names,
                            buttons,
                        } => {
                            d.number = number;
                            d.start(id, names, buttons);
                        }
                        Call::Files { id, paths } => d.files(id, paths),
                        Call::Coming(f) => d.coming(f),
                        Call::Cancel(id) => d.cancel(id),
                        Call::Up(button, at) => {
                            d.up(button, at);
                            Gate::through(&waiting);
                        }
                        Call::Click(button, down, at) => {
                            d.click(button, down, at);
                            Gate::through(&waiting);
                        }
                        Call::Leave => d.leave(),
                        Call::Escape => d.escape(),
                        Call::Stop => d.stop(),
                    }
                }
            })
            .map_err(|e| format!("starting the sink thread: {e}"))?;
        Ok(Queued {
            calls: Mutex::new(tx),
            released,
            drops: || true,
            waiting: count,
            gate,
            starts: AtomicU32::new(0),
            went_in,
            #[cfg(windows)]
            cursor: crate::win::sink_spot,
            #[cfg(target_os = "macos")]
            cursor: crate::mac::went_up_at,
            #[cfg(not(any(windows, target_os = "macos")))]
            cursor: || None,
            #[cfg(target_os = "linux")]
            held: Default::default(),
        })
    }

    fn call(&self, call: Call) {
        let _ = lock(&self.calls).send(call);
    }
}

impl SinkFiles for Queued {
    fn files(&self, id: u64, paths: Vec<PathBuf>) {
        self.call(Call::Files { id, paths });
    }

    fn coming(&self, f: Finished) {
        self.call(Call::Coming(f));
    }

    fn cancel(&self, id: u64) {
        self.call(Call::Cancel(id));
    }
}

impl ServerSink for Queued {
    fn start(&self, id: u64, names: Vec<String>, buttons: u32) {
        // 32 bits of it, as [`WentIn`] keeps.
        let number = u64::from(self.starts.fetch_add(1, Ordering::AcqRel).wrapping_add(1));
        self.call(Call::Start {
            number,
            id,
            names,
            buttons,
        });
    }

    fn up(&self, button: u8) {
        self.waiting.fetch_add(1, Ordering::AcqRel);
        if let Some(g) = &self.gate {
            g.on.store(true, Ordering::Release);
        }
        self.call(Call::Up(button, (self.cursor)()));
    }

    fn holds(&self, button: u8, down: bool) -> bool {
        if !self.gate.as_ref().is_some_and(|g| g.holds(button, down)) {
            return false;
        }
        self.waiting.fetch_add(1, Ordering::AcqRel);
        self.call(Call::Click(button, down, (self.cursor)()));
        true
    }

    fn put_down(&self) -> u32 {
        self.went_in.of(self.starts.load(Ordering::Acquire).into())
    }

    fn is_over(&self) -> bool {
        self.went_in
            .is_over(self.starts.load(Ordering::Acquire).into())
    }

    fn leave(&self) {
        self.call(Call::Leave);
    }

    fn escape(&self) {
        self.call(Call::Escape);
    }

    fn stop(&self) {
        self.call(Call::Stop);
    }

    fn on_release(&self, released: Released) {
        if let Some(slot) = &self.released {
            *lock(slot) = Some(released);
        }
    }

    #[cfg(target_os = "linux")]
    fn holds_pointer(&self) -> bool {
        self.held.now()
    }

    fn drops(&self) -> bool {
        (self.drops)()
    }
}

/// Puts the buttons in on Windows, marked so the capture hook passes them on.
#[cfg(windows)]
#[derive(Clone, Copy)]
struct WinHost {
    log: Log,
}

#[cfg(windows)]
impl Host for WinHost {
    fn button(&self, button: u8, down: bool) {
        let what = if down { "down" } else { "up" };
        match crate::win::put_sink_button(button, down) {
            Ok(()) => (self.log)(format_args!(
                "file drag from a client: put button {button} {what} in"
            )),
            Err(e) => (self.log)(format_args!(
                "file drag from a client: putting button {button} {what} in: {e}"
            )),
        }
    }

    /// Windows has the button down at once if it does; behind a window run
    /// as administrator it takes the input and drops it, and says nothing.
    fn got_through(&self) -> bool {
        crate::win::sink_button_is_down()
    }

    /// Windows drops where the button-up was made, wherever the cursor is
    /// by the time the target is asked.
    fn late_button(&self, button: u8, down: bool, at: Option<Spot>) {
        let Some(at) = at else {
            return self.button(button, down);
        };
        let what = if down { "down" } else { "up" };
        match crate::win::put_sink_button_at(button, down, (at.x, at.y)) {
            Ok(()) => (self.log)(format_args!(
                "file drag from a client: put button {button} {what} in at ({}, {}), where it was made",
                at.x, at.y
            )),
            Err(e) => (self.log)(format_args!(
                "file drag from a client: putting button {button} {what} in at ({}, {}): {e}",
                at.x, at.y
            )),
        }
    }

    fn log(&self, args: fmt::Arguments<'_>) {
        (self.log)(args);
    }
}

/// Puts the buttons in on macOS, after the capture's event tap.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
struct MacHost {
    log: Log,
}

#[cfg(target_os = "macos")]
impl Host for MacHost {
    fn button(&self, button: u8, down: bool) {
        let what = if down { "down" } else { "up" };
        match crate::mac::put_sink_button(button, down, None) {
            Ok(()) => (self.log)(format_args!(
                "file drag from a client: put button {button} {what} in"
            )),
            Err(e) => (self.log)(format_args!(
                "file drag from a client: putting button {button} {what} in: {e}"
            )),
        }
    }

    /// The cursor may not be there yet, on a Mac that is behind with the
    /// moves the button-up came after.
    fn late_button(&self, button: u8, down: bool, at: Option<Spot>) {
        let Some(at) = at else {
            return self.button(button, down);
        };
        let what = if down { "down" } else { "up" };
        match crate::mac::put_sink_button(button, down, Some((at.x, at.y))) {
            Ok(()) => (self.log)(format_args!(
                "file drag from a client: put button {button} {what} in at ({}, {}), where it was made",
                at.x, at.y
            )),
            Err(e) => (self.log)(format_args!(
                "file drag from a client: putting button {button} {what} in at ({}, {}): {e}",
                at.x, at.y
            )),
        }
    }

    fn log(&self, args: fmt::Arguments<'_>) {
        (self.log)(args);
    }
}

/// The Wayland sink of a server, which starts a drag only while the
/// RemoteDesktop session can put its press in. A drag that does not start
/// is told as ended, so that the capture lets go of its button.
#[cfg(target_os = "linux")]
struct Pressed {
    inner: Box<dyn DragSink>,
    /// See [`PortalHost::drag`].
    drag: Arc<AtomicU64>,
    ended: dnd::sink_wayland::Ended,
}

#[cfg(target_os = "linux")]
impl Pressed {
    fn can_press(&self) -> Result<(), String> {
        let why = match crate::remote_desktop::pointer_now() {
            crate::remote_desktop::Grant::Yes => return Ok(()),
            crate::remote_desktop::Grant::Pending => {
                "the remote desktop permission is not answered yet"
            }
            crate::remote_desktop::Grant::Ended => "the remote desktop session ended",
            crate::remote_desktop::Grant::No => "no remote desktop session with the pointer",
        };
        (self.ended)(self.drag.load(Ordering::Acquire), false);
        Err(why.into())
    }
}

#[cfg(target_os = "linux")]
impl DragSink for Pressed {
    fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
        self.can_press()?;
        self.inner.begin(paths)
    }

    fn cancel(&mut self) {
        self.inner.cancel();
    }

    fn dropped(&mut self) {
        self.inner.dropped();
    }

    fn streams(&self) -> bool {
        self.inner.streams()
    }

    fn begin_streamed(&mut self, paths: Vec<PathBuf>, feed: Arc<Feed>) -> Result<(), String> {
        self.can_press()?;
        self.inner.begin_streamed(paths, feed)
    }

    fn press_after_begin(&self) -> bool {
        self.inner.press_after_begin()
    }

    fn pressed(&mut self, button: u8) {
        self.inner.pressed(button);
    }

    fn left_only(&self) -> bool {
        self.inner.left_only()
    }

    fn keep(&mut self, lease: dnd::sink::Lease) {
        self.inner.keep(lease);
    }

    fn files_in(&mut self) {
        self.inner.files_in();
    }

    fn taking(&self) -> Option<bool> {
        self.inner.taking()
    }

    fn starting(&mut self) -> Option<Receiver<()>> {
        self.inner.starting()
    }

    fn landing(&mut self, landing: Landing) {
        self.inner.landing(landing);
    }
}

/// No button in [`PortalHost::pressed`].
#[cfg(target_os = "linux")]
const NONE: u8 = u8::MAX;

/// Puts `button` in down for a drag that begins again. Up first: KWin drops
/// a press of a button it has down from here already, as the drag's first
/// press is still when the user's own button-up ended that drag.
#[cfg(target_os = "linux")]
fn down_again(
    button: u8,
    let_go: impl Fn(u8),
    put: impl Fn(u8, bool) -> Result<(), String>,
) -> Result<(), String> {
    let_go(button);
    put(button, true)
}

/// How long the press of a drag waits at most for the capture to be let go
/// of ([`Keeps`]): the capture lets go on its own well before.
#[cfg(target_os = "linux")]
const KEEP_ASK: std::time::Duration = std::time::Duration::from_millis(200);

/// The input capture kept for a file drag that comes back from a client
/// (see `linux::Kept`), and the press of the drag, which would go to the
/// capture and not to the drag's surface while it is: the press asks, the
/// capture lets go, and the press goes in then.
#[cfg(target_os = "linux")]
pub(crate) struct Keeps {
    state: Mutex<Keep>,
    freed: std::sync::Condvar,
}

#[cfg(target_os = "linux")]
enum Keep {
    Free,
    /// Kept; what wakes the capture's thread.
    Kept(Box<dyn Fn() + Send>),
    /// The press waits.
    Asked,
}

#[cfg(target_os = "linux")]
pub(crate) static KEEPS: Keeps = Keeps::new();

#[cfg(target_os = "linux")]
impl Keeps {
    const fn new() -> Keeps {
        Keeps {
            state: Mutex::new(Keep::Free),
            freed: std::sync::Condvar::new(),
        }
    }

    /// The capture is kept from now on; `wake` has its thread look at
    /// [`Keeps::asked`].
    pub(crate) fn keep(&self, wake: Box<dyn Fn() + Send>) {
        *lock(&self.state) = Keep::Kept(wake);
    }

    /// Whether the press waits for the capture to be let go of.
    pub(crate) fn asked(&self) -> bool {
        matches!(*lock(&self.state), Keep::Asked)
    }

    /// The capture is let go of, or gone.
    pub(crate) fn free(&self) {
        *lock(&self.state) = Keep::Free;
        self.freed.notify_all();
    }

    /// Waits until the capture is not kept, `most` at most. Returns at once
    /// when it is not.
    fn ask(&self, most: std::time::Duration) {
        let mut state = lock(&self.state);
        match std::mem::replace(&mut *state, Keep::Asked) {
            Keep::Free => *state = Keep::Free,
            Keep::Asked => {}
            Keep::Kept(wake) => wake(),
        }
        let until = std::time::Instant::now() + most;
        while !matches!(*state, Keep::Free) {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                // Not waited for again: the press after this one goes in
                // at once.
                *state = Keep::Free;
                break;
            }
            state = match self.freed.wait_timeout(state, left) {
                Ok((s, _)) => s,
                Err(e) => e.into_inner().0,
            };
        }
    }
}

/// Puts the buttons in through the RemoteDesktop portal.
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct PortalHost {
    log: Log,
    /// The copy id of the drag that came last, set before anything is done
    /// for it.
    drag: Arc<AtomicU64>,
    /// The button put in down and not let go of yet, or [`NONE`]: the
    /// sink's click lets go of it first.
    pressed: Arc<AtomicU8>,
    /// Told `false` when the press did not go in: no drag comes of it, and
    /// the capture lets go of its button.
    ended: dnd::sink_wayland::Ended,
    /// `remote_desktop::button`.
    put: fn(u8, bool) -> Result<(), String>,
}

#[cfg(target_os = "linux")]
impl Host for PortalHost {
    fn button(&self, button: u8, down: bool) {
        let what = if down { "down" } else { "up" };
        if down {
            self.pressed.store(button, Ordering::Release);
            // It would go to the capture while that is kept.
            KEEPS.ask(KEEP_ASK);
        } else if self
            .pressed
            .compare_exchange(button, NONE, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // The click let go of it already.
            return;
        }
        match (self.put)(button, down) {
            Ok(()) => (self.log)(format_args!(
                "file drag from a client: put button {button} {what} in"
            )),
            Err(e) => {
                (self.log)(format_args!(
                    "file drag from a client: putting button {button} {what} in: {e}"
                ));
                if down {
                    self.pressed.store(NONE, Ordering::Release);
                    (self.ended)(self.drag.load(Ordering::Acquire), false);
                }
            }
        }
    }

    fn log(&self, args: fmt::Arguments<'_>) {
        (self.log)(args);
    }

    fn drag_lease(&self, id: u64) -> dnd::sink::Lease {
        self.drag.store(id, Ordering::Release);
        self.lease(id)
    }
}

/// Puts the buttons in on X11 through XTEST.
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct X11Host {
    log: Log,
    buttons: dnd::sink_x11::XtestButtons,
}

#[cfg(target_os = "linux")]
impl Host for X11Host {
    fn button(&self, button: u8, down: bool) {
        let what = if down { "down" } else { "up" };
        match self.buttons.put(button, down) {
            Ok(()) => (self.log)(format_args!(
                "file drag from a client: put button {button} {what} in"
            )),
            Err(e) => (self.log)(format_args!(
                "file drag from a client: putting button {button} {what} in: {e}"
            )),
        }
    }

    fn log(&self, args: fmt::Arguments<'_>) {
        (self.log)(args);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{BUTTON_LEFT, BUTTON_RIGHT};
    use std::sync::mpsc::Receiver;
    use std::time::{Duration, Instant};

    /// What the fake sink was asked to do.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum SinkCall {
        Begin(Vec<PathBuf>),
        Cancel,
        Dropped,
    }

    struct FakeSink {
        calls: Arc<Mutex<Vec<SinkCall>>>,
        press_after: bool,
        left_only: bool,
        /// Where to tell how the drag begun last ended.
        landing: Arc<Mutex<Option<Landing>>>,
    }

    impl DragSink for FakeSink {
        fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
            lock(&self.calls).push(SinkCall::Begin(paths));
            Ok(())
        }

        fn cancel(&mut self) {
            lock(&self.calls).push(SinkCall::Cancel);
        }

        fn dropped(&mut self) {
            lock(&self.calls).push(SinkCall::Dropped);
        }

        fn press_after_begin(&self) -> bool {
            self.press_after
        }

        fn left_only(&self) -> bool {
            self.left_only
        }

        fn landing(&mut self, landing: Landing) {
            *lock(&self.landing) = Some(landing);
        }
    }

    /// A sink whose drag is to be taken before its button goes up.
    struct TakenLate(FakeSink, Option<Receiver<()>>);

    impl DragSink for TakenLate {
        fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
            self.0.begin(paths)
        }

        fn cancel(&mut self) {
            self.0.cancel();
        }

        fn dropped(&mut self) {
            self.0.dropped();
        }

        fn press_after_begin(&self) -> bool {
            true
        }

        fn starting(&mut self) -> Option<Receiver<()>> {
            self.1.take()
        }
    }

    #[test]
    fn the_button_of_a_drag_thrown_over_goes_up_once_the_drag_is_taken() {
        let sink = FakeSink {
            calls: Arc::default(),
            press_after: true,
            left_only: false,
            landing: Arc::default(),
        };
        let (taken, starting) = mpsc::channel();
        let (tx, buttons) = mpsc::channel();
        let host = FakeHost(tx, Arc::default());
        let sink = Box::new(TakenLate(sink, Some(starting)));
        let mut d = Dropper::new(sink, host, Some(root()), Box::new(|_| {})).unwrap();
        // The cursor came over with the button up already.
        d.start(7, vec!["a.txt".into()], bit(BUTTON_LEFT));
        d.files(7, vec![root().join("a.txt")]);
        let drop = thread::spawn(move || {
            d.up(BUTTON_LEFT, None);
            d
        });
        let wait = Duration::from_secs(5);
        assert_eq!(buttons.recv_timeout(wait), Ok((BUTTON_LEFT, true)));
        let early = buttons.recv_timeout(Duration::from_millis(100));
        assert!(early.is_err(), "let go of before it was taken: {early:?}");
        std::mem::drop(taken);
        assert_eq!(buttons.recv_timeout(wait), Ok((BUTTON_LEFT, false)));
        std::mem::drop(drop.join().unwrap());
    }

    /// A sink that drops at once: begins only with `begin_streamed` and
    /// keeps the feed it got.
    struct StreamSink {
        calls: Arc<Mutex<Vec<SinkCall>>>,
        feed: Arc<Mutex<Option<Arc<Feed>>>>,
    }

    impl DragSink for StreamSink {
        fn begin(&mut self, _paths: Vec<PathBuf>) -> Result<(), String> {
            Err("this test sink only streams".into())
        }

        fn streams(&self) -> bool {
            true
        }

        fn begin_streamed(&mut self, paths: Vec<PathBuf>, feed: Arc<Feed>) -> Result<(), String> {
            lock(&self.calls).push(SinkCall::Begin(paths));
            *lock(&self.feed) = Some(feed);
            Ok(())
        }

        fn cancel(&mut self) {
            lock(&self.calls).push(SinkCall::Cancel);
        }

        fn dropped(&mut self) {
            lock(&self.calls).push(SinkCall::Dropped);
        }

        fn press_after_begin(&self) -> bool {
            true
        }
    }

    /// Records the buttons put in.
    #[derive(Clone)]
    struct FakeHost(Sender<(u8, bool)>, Arc<Mutex<Vec<Spot>>>);

    impl Host for FakeHost {
        fn button(&self, button: u8, down: bool) {
            let _ = self.0.send((button, down));
        }

        fn late_button(&self, button: u8, down: bool, at: Option<Spot>) {
            lock(&self.1).extend(at);
            self.button(button, down);
        }

        fn log(&self, args: fmt::Arguments<'_>) {
            eprintln!("{args}");
        }
    }

    const DOWN: (u8, bool) = (BUTTON_LEFT, true);
    const UP: (u8, bool) = (BUTTON_LEFT, false);
    const LEFT: u32 = 1 << BUTTON_LEFT;

    struct Rig {
        d: Dropper<FakeHost>,
        calls: Arc<Mutex<Vec<SinkCall>>>,
        put: Receiver<(u8, bool)>,
        told: Arc<Mutex<Vec<bool>>>,
        landing: Arc<Mutex<Option<Landing>>>,
    }

    /// A [`Sinking`] that records what it is told.
    fn recorder() -> (Arc<Mutex<Vec<bool>>>, Sinking) {
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = told.clone();
        (told, Box::new(move |on| lock(&t).push(on)))
    }

    fn root() -> PathBuf {
        PathBuf::from("/in")
    }

    fn names() -> Vec<String> {
        vec!["a.txt".into(), "folder".into()]
    }

    fn paths() -> Vec<PathBuf> {
        let dir = root().join(clip::files::dir_name(42));
        vec![dir.join("a.txt"), dir.join("folder")]
    }

    fn rig(press_after: bool) -> Rig {
        rig_of(press_after, false)
    }

    fn rig_of(press_after: bool, left_only: bool) -> Rig {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (tx, put) = mpsc::channel();
        let landing = Arc::new(Mutex::new(None));
        let sink = Box::new(FakeSink {
            calls: calls.clone(),
            press_after,
            left_only,
            landing: landing.clone(),
        });
        let (told, sinking) = recorder();
        let d = Dropper::new(sink, FakeHost(tx, Arc::default()), Some(root()), sinking).unwrap();
        Rig {
            d,
            calls,
            put,
            told,
            landing,
        }
    }

    impl Rig {
        fn calls(&self) -> Vec<SinkCall> {
            lock(&self.calls).clone()
        }

        fn put(&self) -> Vec<(u8, bool)> {
            self.put.try_iter().collect()
        }

        /// What the sink last told of its drag, which it keeps too.
        fn dragging(&self) -> bool {
            let told = lock(&self.told).last() == Some(&true);
            assert_eq!(told, self.d.dragging.load(Ordering::Acquire));
            told
        }

        /// Starts copy 42 with the left button: the drag begins under the
        /// cursor and the press goes in.
        fn start(&mut self) {
            self.d.start(42, names(), LEFT);
            assert_eq!(self.calls(), [SinkCall::Begin(paths())]);
            assert_eq!(self.put(), [DOWN]);
            assert!(self.dragging());
        }
    }

    /// What copy 42 of [`names`] holds, as the file copy tells it.
    fn receiving(got: u64) -> Finished {
        receiving_of(42, got)
    }

    /// What copy `id` of [`names`] holds, as the file copy tells it.
    fn receiving_of(id: u64, got: u64) -> Finished {
        let entries = vec![
            clip::files::Entry {
                name: "a.txt".into(),
                size: 5,
                dir: false,
                src: None,
                meta: Default::default(),
            },
            clip::files::Entry {
                name: "folder".into(),
                size: 0,
                dir: true,
                src: None,
                meta: Default::default(),
            },
        ];
        Finished::Receiving {
            id,
            entries: Arc::from(entries),
            got,
            total: 5,
        }
    }

    struct StreamRig {
        d: Dropper<FakeHost>,
        calls: Arc<Mutex<Vec<SinkCall>>>,
        feed: Arc<Mutex<Option<Arc<Feed>>>>,
        put: Receiver<(u8, bool)>,
        told: Arc<Mutex<Vec<bool>>>,
    }

    fn stream_rig() -> StreamRig {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let feed = Arc::new(Mutex::new(None));
        let (tx, put) = mpsc::channel();
        let sink = Box::new(StreamSink {
            calls: calls.clone(),
            feed: feed.clone(),
        });
        let (told, sinking) = recorder();
        let d = Dropper::new(sink, FakeHost(tx, Arc::default()), Some(root()), sinking).unwrap();
        StreamRig {
            d,
            calls,
            feed,
            put,
            told,
        }
    }

    impl StreamRig {
        fn put(&self) -> Vec<(u8, bool)> {
            self.put.try_iter().collect()
        }

        fn feed(&self) -> Arc<Feed> {
            lock(&self.feed).clone().expect("begun with a feed")
        }

        /// Starts copy 42 with the left button and lets it go, the copy
        /// told as coming before or after the drag came: the drop goes at
        /// once.
        fn dropped(&mut self, told_first: bool) {
            if told_first {
                self.d.coming(receiving(0));
                self.d.start(42, names(), LEFT);
            } else {
                self.d.start(42, names(), LEFT);
                assert!(
                    lock(&self.calls).is_empty(),
                    "begun before the copy was told"
                );
                assert!(self.put().is_empty(), "pressed before the drag began");
                self.d.coming(receiving(0));
            }
            assert_eq!(*lock(&self.calls), [SinkCall::Begin(paths())]);
            assert_eq!(self.put(), [DOWN]);
            assert_eq!(*lock(&self.told), [true]);
            assert_eq!(self.feed().dir(), root().join(clip::files::dir_name(42)));
            self.d.up(BUTTON_LEFT, None);
            assert_eq!(self.put(), [UP], "the drop waited");
            assert_eq!(
                *lock(&self.calls),
                [SinkCall::Begin(paths()), SinkCall::Dropped]
            );
            assert_eq!(*lock(&self.told), [true, false], "still sinking");
            assert_eq!(self.feed().state(), dnd::stream::State::Coming);
        }
    }

    #[test]
    fn a_drop_goes_where_the_button_went_up() {
        let at = Spot {
            x: 300,
            y: 20,
            frac: (0, 0),
        };
        for at in [Some(at), None] {
            let mut r = stream_rig();
            r.d.coming(receiving(0));
            r.d.start(42, names(), LEFT);
            assert_eq!(r.put(), [DOWN]);
            r.d.up(BUTTON_LEFT, at);
            assert_eq!(r.put(), [UP]);
            assert_eq!(*lock(&r.d.host.1), Vec::from_iter(at));
            assert_eq!(
                *lock(&r.calls),
                [SinkCall::Begin(paths()), SinkCall::Dropped]
            );
            // Let go of once.
            r.d.up(BUTTON_LEFT, at);
            assert!(r.put().is_empty());
        }
    }

    #[test]
    fn a_streaming_sink_drops_at_the_release_and_the_copy_comes_after() {
        for told_first in [true, false] {
            let mut r = stream_rig();
            r.dropped(told_first);
            r.d.coming(receiving(3));
            assert_eq!(r.feed().state(), dnd::stream::State::Coming);
            r.d.files(42, paths());
            assert_eq!(r.feed().state(), dnd::stream::State::Done, "{told_first}");
            assert!(r.put().is_empty());
        }
    }

    #[test]
    fn a_cancel_after_a_streamed_drop_stops_its_target_reading() {
        let mut r = stream_rig();
        r.dropped(true);
        r.d.cancel(7);
        assert_eq!(r.feed().state(), dnd::stream::State::Coming, "another copy");
        r.d.cancel(42);
        assert!(
            matches!(r.feed().state(), dnd::stream::State::Failed(_)),
            "{:?}",
            r.feed().state()
        );
        assert!(r.put().is_empty());
        assert_eq!(
            *lock(&r.calls),
            [SinkCall::Begin(paths()), SinkCall::Dropped]
        );
    }

    /// Drops copies `ids` streamed one after another, as a user dragging
    /// one file after another: the feed of each.
    fn drop_each(r: &mut StreamRig, ids: &[u64]) -> Vec<Arc<Feed>> {
        let mut feeds = Vec::new();
        for &id in ids {
            r.d.coming(receiving_of(id, 0));
            r.d.start(id, names(), LEFT);
            r.d.up(BUTTON_LEFT, None);
            assert_eq!(r.put(), [DOWN, UP], "copy {id} dropped at once");
            let f = r.feed();
            assert_eq!(f.id(), id);
            feeds.push(f);
        }
        feeds
    }

    #[test]
    fn a_cancel_of_a_copy_dropped_before_the_last_drag_stops_its_target_reading() {
        let mut r = stream_rig();
        let feeds = drop_each(&mut r, &[41, 42, 43]);
        // The file channel closed: every copy still coming is called off,
        // the one dropped first as well as the last.
        for (i, id) in [41u64, 42, 43].into_iter().enumerate() {
            r.d.cancel(id);
            assert!(
                matches!(feeds[i].state(), dnd::stream::State::Failed(_)),
                "copy {id}: {:?}",
                feeds[i].state()
            );
            // This one's, and the rig's of the last: the drag core let go
            // of it, so its folder can go.
            let held = if id == 43 { 2 } else { 1 };
            assert_eq!(Arc::strong_count(&feeds[i]), held, "copy {id}");
        }
        assert!(r.put().is_empty());
        // Called off after its drop: a later drag of it is not kept from
        // starting.
        assert!(r.d.called_off.is_empty(), "{:?}", r.d.called_off);
    }

    #[test]
    fn many_copies_dropped_one_after_another_each_end_their_own_drop_once() {
        let mut r = stream_rig();
        let ids: Vec<u64> = (1..=8).collect();
        let feeds = drop_each(&mut r, &ids);
        let calls = lock(&r.calls).len();
        for (f, &id) in feeds.iter().zip(&ids) {
            assert_eq!(f.state(), dnd::stream::State::Coming, "copy {id}");
        }
        for (f, &id) in feeds.iter().zip(&ids) {
            r.d.files(id, paths());
            assert_eq!(f.state(), dnd::stream::State::Done, "copy {id}");
        }
        assert!(r.d.in_early.is_empty(), "taken as in before a drag");
        assert!(r.put().is_empty(), "nothing put in again");
        assert_eq!(lock(&r.calls).len(), calls, "no drop again");
    }

    #[test]
    fn the_queued_sink_drops_a_streamed_copy_at_the_release() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let feed = Arc::new(Mutex::new(None));
        let (tx, put) = mpsc::channel();
        let sink = Box::new(StreamSink {
            calls: calls.clone(),
            feed: feed.clone(),
        });
        let (told, sinking) = recorder();
        let d = Dropper::new(sink, FakeHost(tx, Arc::default()), Some(root()), sinking).unwrap();
        let q: Arc<dyn ServerSink> = Arc::new(Queued::start(d, None).unwrap());
        q.coming(receiving(0));
        q.start(42, names(), LEFT);
        q.up(BUTTON_LEFT);
        let wait = Duration::from_secs(60);
        assert_eq!(put.recv_timeout(wait).unwrap(), DOWN);
        assert_eq!(put.recv_timeout(wait).unwrap(), UP, "no files needed");
        let until = Instant::now() + wait;
        while lock(&told).len() < 2 && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(*lock(&told), [true, false]);
        assert_eq!(*lock(&calls), [SinkCall::Begin(paths()), SinkCall::Dropped]);
        let feed = lock(&feed).clone().expect("begun with a feed");
        q.files(42, paths());
        let until = Instant::now() + wait;
        while feed.state() == dnd::stream::State::Coming && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(feed.state(), dnd::stream::State::Done);
    }

    #[test]
    fn files_in_before_the_release_drop_at_the_release() {
        for press_after in [true, false] {
            let mut r = rig(press_after);
            r.start();
            r.d.files(42, paths());
            assert!(r.put().is_empty(), "no drop before the release");
            assert!(r.dragging());
            r.d.up(BUTTON_LEFT, None);
            assert_eq!(r.put(), [UP]);
            assert_eq!(r.calls().last(), Some(&SinkCall::Dropped));
            assert!(!r.dragging());
            // Once.
            r.d.up(BUTTON_LEFT, None);
            assert!(r.put().is_empty());
        }
    }

    #[test]
    fn a_release_before_the_files_waits_for_them() {
        let mut r = rig(true);
        r.start();
        r.d.up(BUTTON_LEFT, None);
        assert!(r.put().is_empty(), "held back");
        assert!(r.dragging());
        // Another copy changes nothing.
        r.d.files(7, Vec::new());
        assert!(r.put().is_empty());
        r.d.files(42, paths());
        assert_eq!(r.put(), [UP]);
        assert_eq!(
            r.calls(),
            [SinkCall::Begin(paths()), SinkCall::Dropped],
            "dropped"
        );
        assert!(!r.dragging());
    }

    #[test]
    fn files_in_before_the_drag_came_are_matched() {
        let mut r = rig(true);
        r.d.files(42, paths());
        r.start();
        r.d.up(BUTTON_LEFT, None);
        assert_eq!(r.put(), [UP]);
        assert_eq!(r.calls().last(), Some(&SinkCall::Dropped));
    }

    /// Records the copies removed, and those told called off.
    fn removals(d: &Dropper<FakeHost>) -> (Arc<Mutex<Vec<u64>>>, Arc<Mutex<Vec<u64>>>) {
        let (removed, told) = (Arc::default(), Arc::default());
        let r: Arc<Mutex<Vec<u64>>> = Arc::clone(&removed);
        *lock(&d.remove) = Arc::new(move |id, dir| {
            assert_eq!(dir, root().join(clip::files::dir_name(id)));
            lock(&r).push(id);
        });
        let t: Arc<Mutex<Vec<u64>>> = Arc::clone(&told);
        *lock(&d.told) = Some(Arc::new(move |id| lock(&t).push(id)));
        (removed, told)
    }

    #[test]
    fn the_copy_of_a_drop_called_off_goes_once_it_is_in() {
        // Called off while the copy still comes: the hub hears of it.
        let mut r = rig(true);
        let (removed, told) = removals(&r.d);
        r.start();
        r.d.escape();
        assert_eq!(r.calls().last(), Some(&SinkCall::Cancel));
        assert_eq!(*lock(&told), [42]);
        assert!(lock(&removed).is_empty(), "not in yet");
        r.d.files(42, paths());
        assert_eq!(*lock(&removed), [42]);
        assert!(r.put().iter().all(|&(_, down)| !down), "no drop");

        // Called off once in: removed at once, nothing to stop.
        let mut r = rig(true);
        let (removed, told) = removals(&r.d);
        r.start();
        r.d.files(42, paths());
        assert!(lock(&removed).is_empty(), "the drag goes on");
        r.d.leave();
        assert_eq!(*lock(&removed), [42]);
        assert!(lock(&told).is_empty());
    }

    /// Records how the core said the drops here ended ([`Landed`]).
    fn landings(d: &Dropper<FakeHost>) -> Arc<Mutex<Vec<(u64, bool)>>> {
        let landed: Arc<Mutex<Vec<(u64, bool)>>> = Arc::default();
        let l = Arc::clone(&landed);
        *lock(&d.landed) = Some(Arc::new(move |id, taken| lock(&l).push((id, taken))));
        landed
    }

    #[test]
    fn a_drag_carried_on_to_a_client_says_nothing_of_its_drop_here() {
        // The client it went on to says how it landed, to its source.
        for in_first in [false, true] {
            let mut r = rig(true);
            r.d = r.d.carrying(Arc::new(|c| c == 42));
            let landed = landings(&r.d);
            r.start();
            if in_first {
                r.d.files(42, paths());
            }
            r.d.leave();
            r.d.up(BUTTON_LEFT, None);
            if !in_first {
                r.d.files(42, paths());
            }
            let landing = lock(&r.landing).take();
            if let Some(l) = landing {
                l.landed(false);
            }
            assert!(lock(&landed).is_empty(), "in first: {in_first}");
        }

        // Not carried on: the cursor leaving calls it off, not taken.
        let mut r = rig(true);
        let landed = landings(&r.d);
        r.start();
        r.d.leave();
        assert_eq!(*lock(&landed), [(42, false)]);
    }

    /// Behind a window run as administrator the capture sees no button-up.
    #[test]
    fn a_drop_the_capture_did_not_see_ends_its_drag_as_the_system_tells() {
        for taken in [true, false] {
            let mut r = rig(true);
            r.d.number = 1;
            r.start();
            let landing = lock(&r.landing).take().expect("begun");
            assert!(!r.d.went_in.is_over(1), "held still");
            landing.landed(taken);
            assert!(r.d.went_in.is_over(1), "{taken}");
            r.d.number = 2;
            r.d.start(43, names(), LEFT);
            assert!(!r.d.went_in.is_over(2), "the next one");
        }
    }

    #[test]
    fn a_drag_carried_on_to_a_client_is_handed_on_and_its_copy_left_alone() {
        let carried = |r: Rig, id: u64| Rig {
            d: r.d.carrying(Arc::new(move |c| c == id)),
            ..r
        };
        for in_first in [false, true] {
            let mut r = carried(rig(true), 42);
            let (removed, told) = removals(&r.d);
            r.start();
            if in_first {
                r.d.files(42, paths());
            }
            r.d.leave();
            assert_eq!(r.calls().last(), Some(&SinkCall::Cancel), "in: {in_first}");
            assert!(!r.dragging());
            // The engine lets go of the button the sink put in down.
            r.d.up(BUTTON_LEFT, None);
            assert_eq!(r.put(), [UP], "no drop");
            if !in_first {
                r.d.files(42, paths());
            }
            r.d.leave();
            assert!(lock(&told).is_empty(), "not called off at its source");
            assert!(lock(&removed).is_empty(), "the hub sends it on");
        }

        // Another copy carried on: this one is called off as before.
        let mut r = carried(rig(true), 7);
        let (removed, told) = removals(&r.d);
        r.start();
        r.d.leave();
        assert_eq!(*lock(&told), [42]);
        r.d.files(42, paths());
        assert_eq!(*lock(&removed), [42]);
    }

    #[test]
    fn a_streamed_drop_s_copy_goes_once_in_and_a_plain_drop_s_stays() {
        let mut r = stream_rig();
        let (removed, told) = removals(&r.d);
        r.dropped(true);
        assert!(lock(&removed).is_empty(), "still coming");
        r.d.files(42, paths());
        // Once the mount the target reads it through lets go of it.
        assert_eq!(*lock(&removed), [42]);
        assert!(lock(&told).is_empty());

        // Dropped as files of their own: the target reads them there.
        let mut r = rig(true);
        let (removed, _) = removals(&r.d);
        r.start();
        r.d.files(42, paths());
        r.d.up(BUTTON_LEFT, None);
        assert_eq!(r.calls().last(), Some(&SinkCall::Dropped));
        assert!(lock(&removed).is_empty());
        // Nor is it removed when the next drag comes and is called off.
        r.d.start(43, names(), LEFT);
        r.d.escape();
        r.d.files(43, paths());
        assert_eq!(*lock(&removed), [43]);
    }

    /// The top-level items of copy `id` of [`names`], in.
    fn paths_of(id: u64) -> Vec<PathBuf> {
        let dir = root().join(clip::files::dir_name(id));
        vec![dir.join("a.txt"), dir.join("folder")]
    }

    #[test]
    fn a_copy_in_whose_drag_is_not_to_come_goes() {
        let mut r = rig(true);
        let (removed, told) = removals(&r.d);
        // In before its drag: kept for it.
        r.d.files(7, paths_of(7));
        assert!(lock(&removed).is_empty());
        // A newer drag came: none is to come for it.
        r.start();
        assert_eq!(*lock(&removed), [7]);
        r.d.escape();
        r.d.files(42, paths());
        assert_eq!(*lock(&removed), [7, 42]);

        // Called off before its drag came, in before or after that.
        r.d.files(8, paths_of(8));
        r.d.cancel(8);
        assert_eq!(*lock(&removed), [7, 42, 8]);
        r.d.cancel(9);
        r.d.files(9, paths_of(9));
        assert_eq!(*lock(&removed), [7, 42, 8, 9]);

        // Its drag came without a button: one with a button may come for
        // it still.
        r.d.files(10, paths_of(10));
        r.d.start(10, names(), 0);
        assert_eq!(*lock(&removed), [7, 42, 8, 9]);

        // More in than are kept: the oldest goes.
        for id in 100..100 + CALLED_OFF_MAX as u64 {
            r.d.files(id, paths_of(id));
        }
        assert_eq!(*lock(&removed), [7, 42, 8, 9, 10]);
        assert_eq!(*lock(&told), [42], "called off while it came");
    }

    #[test]
    fn a_drop_nothing_took_on_the_server_removes_its_copy() {
        let mut r = rig(true);
        let (removed, told) = removals(&r.d);
        r.start();
        r.d.files(42, paths());
        r.d.up(BUTTON_LEFT, None);
        assert_eq!(r.calls().last(), Some(&SinkCall::Dropped));
        assert!(lock(&removed).is_empty(), "its target may read it");
        // Let go where nothing takes files (an X11 sink).
        let landing = lock(&r.landing).take().expect("told by the core");
        landing.landed(false);
        assert_eq!(*lock(&removed), [42]);
        assert!(lock(&told).is_empty());
    }

    #[test]
    fn a_cancel_drops_nothing_and_lets_the_button_go() {
        // Before the release: the drag ends, the release later only lets go.
        let mut r = rig(true);
        r.start();
        r.d.cancel(7);
        assert!(r.dragging(), "another copy");
        r.d.cancel(42);
        assert_eq!(r.calls(), [SinkCall::Begin(paths()), SinkCall::Cancel]);
        assert!(!r.dragging());
        assert!(r.put().is_empty(), "the real button is still down");
        r.d.up(BUTTON_LEFT, None);
        assert_eq!(r.put(), [UP]);
        r.d.files(42, paths());
        assert!(r.put().is_empty());
        assert_eq!(r.calls(), [SinkCall::Begin(paths()), SinkCall::Cancel]);

        // After the release: the held button goes up at the cancel.
        let mut r = rig(true);
        r.start();
        r.d.up(BUTTON_LEFT, None);
        assert!(r.put().is_empty());
        r.d.cancel(42);
        assert_eq!(r.put(), [UP]);
        assert_eq!(r.calls(), [SinkCall::Begin(paths()), SinkCall::Cancel]);
        r.d.files(42, paths());
        assert!(r.put().is_empty());
    }

    #[test]
    fn a_cancel_before_the_drag_came_keeps_it_from_starting() {
        let mut r = rig(true);
        r.d.cancel(42);
        r.d.start(42, names(), LEFT);
        assert!(r.calls().is_empty(), "begun");
        assert!(r.put().is_empty(), "pressed");
        assert!(lock(&r.told).is_empty(), "dragging");
        r.d.up(BUTTON_LEFT, None);
        assert!(r.put().is_empty(), "never pressed here");
        // The cancel counts once.
        r.start();
        r.d.files(42, paths());
        r.d.up(BUTTON_LEFT, None);
        assert_eq!(r.put(), [UP]);

        // A cancel of another copy changes nothing.
        let mut r = rig(true);
        r.d.cancel(7);
        r.start();
    }

    #[test]
    fn a_drag_that_cannot_start_presses_nothing() {
        for bad in [vec!["../x".to_string()], Vec::new()] {
            let mut r = rig(true);
            r.d.start(42, bad.clone(), LEFT);
            assert!(r.calls().is_empty(), "{bad:?}");
            assert!(r.put().is_empty(), "{bad:?}");
            r.d.up(BUTTON_LEFT, None);
            assert!(r.put().is_empty(), "{bad:?}: never pressed here");
            assert!(lock(&r.told).is_empty(), "{bad:?}: never dragging");
        }
        // File copy off.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (tx, put) = mpsc::channel();
        let sink = Box::new(FakeSink {
            calls: calls.clone(),
            press_after: true,
            left_only: false,
            landing: Arc::default(),
        });
        let (_, sinking) = recorder();
        let mut d = Dropper::new(sink, FakeHost(tx, Arc::default()), None, sinking).unwrap();
        d.start(42, names(), LEFT);
        assert!(lock(&calls).is_empty());
        assert!(put.try_iter().next().is_none());
    }

    #[test]
    fn the_lowest_held_button_carries_the_drag() {
        let mut r = rig(true);
        r.d.start(42, names(), 0);
        assert!(r.calls().is_empty(), "no button");
        r.d.start(42, names(), (1 << BUTTON_RIGHT) | LEFT);
        assert_eq!(r.put(), [DOWN]);
        r.d.up(BUTTON_RIGHT, None);
        assert!(r.put().is_empty(), "the right button was never put in");
        r.d.files(42, paths());
        r.d.up(BUTTON_LEFT, None);
        assert_eq!(r.put(), [UP]);
    }

    #[test]
    fn the_cursor_leaving_while_the_drop_waits_calls_it_off() {
        let mut r = rig(true);
        r.start();
        r.d.up(BUTTON_LEFT, None);
        assert!(r.put().is_empty(), "held back");
        r.d.leave();
        assert_eq!(r.put(), [UP], "the held button goes up");
        assert_eq!(r.calls(), [SinkCall::Begin(paths()), SinkCall::Cancel]);
        assert!(!r.dragging());
        // The files coming later drop nothing.
        r.d.files(42, paths());
        assert!(r.put().is_empty());
        assert_eq!(r.calls(), [SinkCall::Begin(paths()), SinkCall::Cancel]);

        // Without a drag going on: nothing.
        let mut r = rig(true);
        r.d.leave();
        assert!(r.put().is_empty());
        assert!(r.calls().is_empty());
        assert!(lock(&r.told).is_empty());
    }

    #[test]
    fn escape_calls_the_drag_off() {
        // While the drop waits: the held button goes up, nothing drops.
        let mut r = rig(true);
        r.start();
        r.d.up(BUTTON_LEFT, None);
        r.d.escape();
        assert_eq!(r.put(), [UP]);
        assert_eq!(r.calls(), [SinkCall::Begin(paths()), SinkCall::Cancel]);
        assert!(!r.dragging());
        r.d.files(42, paths());
        assert!(r.put().is_empty());
        assert_eq!(r.calls(), [SinkCall::Begin(paths()), SinkCall::Cancel]);

        // With the button still down: it goes up when the user lets go.
        let mut r = rig(true);
        r.start();
        r.d.escape();
        assert_eq!(r.calls(), [SinkCall::Begin(paths()), SinkCall::Cancel]);
        assert!(!r.dragging());
        assert!(r.put().is_empty(), "the real button is still down");
        r.d.files(42, paths());
        r.d.up(BUTTON_LEFT, None);
        assert_eq!(r.put(), [UP]);
        assert_eq!(r.calls(), [SinkCall::Begin(paths()), SinkCall::Cancel]);
    }

    #[test]
    fn a_right_button_drag_on_a_mac_lets_go_of_the_left_button_it_put_in() {
        const RIGHT: u32 = 1 << BUTTON_RIGHT;
        // Dropped, let go of after the cursor left, and as the capture stops.
        type End = fn(&mut Rig);
        let ends: [(End, SinkCall); 4] = [
            (
                |r| {
                    r.d.files(42, paths());
                    r.d.up(BUTTON_RIGHT, None);
                },
                SinkCall::Dropped,
            ),
            (
                |r| {
                    r.d.leave();
                    r.d.up(BUTTON_RIGHT, None);
                },
                SinkCall::Cancel,
            ),
            (|r| r.d.stop(), SinkCall::Cancel),
            (
                |r| {
                    r.d.leave();
                    r.d.stop();
                },
                SinkCall::Cancel,
            ),
        ];
        for (i, (end, call)) in ends.into_iter().enumerate() {
            let mut r = rig_of(true, true);
            r.d.start(42, names(), RIGHT);
            assert_eq!(r.put(), [DOWN]);
            end(&mut r);
            assert_eq!(r.put(), [UP], "{i}");
            assert_eq!(r.calls(), [SinkCall::Begin(paths()), call], "{i}");
            // The next, with the left button, presses it.
            r.d.start(43, names(), LEFT);
            assert_eq!(r.put(), [DOWN], "{i}");
        }
    }

    #[test]
    fn the_capture_stopping_calls_the_drag_off_and_lets_go() {
        // With the button still down: it goes up now, after the call-off.
        let mut r = rig(true);
        r.start();
        r.d.stop();
        assert_eq!(r.put(), [UP]);
        assert_eq!(r.calls(), [SinkCall::Begin(paths()), SinkCall::Cancel]);
        assert!(!r.dragging());
        // Its release, should one still come, puts nothing in.
        r.d.up(BUTTON_LEFT, None);
        r.d.files(42, paths());
        assert!(r.put().is_empty());
        assert_eq!(r.calls(), [SinkCall::Begin(paths()), SinkCall::Cancel]);

        // While the drop waits: the held button goes up, once.
        let mut r = rig(true);
        r.start();
        r.d.up(BUTTON_LEFT, None);
        r.d.stop();
        assert_eq!(r.put(), [UP]);
        assert_eq!(r.calls(), [SinkCall::Begin(paths()), SinkCall::Cancel]);
        assert!(!r.dragging());

        // Without a drag going on: nothing.
        let mut r = rig(true);
        r.d.stop();
        assert!(r.put().is_empty());
        assert!(r.calls().is_empty());
    }

    #[test]
    fn the_queued_sink_hands_on_leave_escape_and_stop() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (tx, put) = mpsc::channel();
        let sink = Box::new(FakeSink {
            calls: calls.clone(),
            press_after: true,
            left_only: false,
            landing: Arc::default(),
        });
        let (told, sinking) = recorder();
        let d = Dropper::new(sink, FakeHost(tx, Arc::default()), Some(root()), sinking).unwrap();
        let q: Arc<dyn ServerSink> = Arc::new(Queued::start(d, None).unwrap());
        let wait = Duration::from_secs(60);
        for n in 0..3 {
            q.start(42, names(), LEFT);
            q.up(BUTTON_LEFT);
            match n {
                0 => q.leave(),
                1 => q.escape(),
                _ => q.stop(),
            }
            assert_eq!(put.recv_timeout(wait).unwrap(), DOWN, "{n}");
            assert_eq!(put.recv_timeout(wait).unwrap(), UP, "{n}");
            let until = Instant::now() + wait;
            while lock(&told).len() < 2 * (n + 1) && Instant::now() < until {
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(lock(&calls).last(), Some(&SinkCall::Cancel), "{n}");
            assert_eq!(lock(&told).last(), Some(&false), "{n}");
        }
        assert!(!lock(&calls).contains(&SinkCall::Dropped));
    }

    #[test]
    fn the_queued_sink_runs_the_calls_in_order() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (tx, put) = mpsc::channel();
        let sink = Box::new(FakeSink {
            calls: calls.clone(),
            press_after: true,
            left_only: false,
            landing: Arc::default(),
        });
        let (told, sinking) = recorder();
        let d = Dropper::new(sink, FakeHost(tx, Arc::default()), Some(root()), sinking).unwrap();
        let q: Arc<dyn ServerSink> = Arc::new(Queued::start(d, None).unwrap());
        q.start(42, names(), LEFT);
        q.up(BUTTON_LEFT);
        q.files(42, paths());
        let wait = Duration::from_secs(60);
        assert_eq!(put.recv_timeout(wait).unwrap(), DOWN);
        assert_eq!(put.recv_timeout(wait).unwrap(), UP);
        // The sink hears of the drop right after the button went in.
        let until = Instant::now() + wait;
        while lock(&told).len() < 2 && Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(*lock(&calls), [SinkCall::Begin(paths()), SinkCall::Dropped]);
        assert_eq!(*lock(&told), [true, false]);
    }

    /// A sink that counts how often it was told its files are in.
    struct InSink(Arc<Mutex<Vec<&'static str>>>);

    impl DragSink for InSink {
        fn begin(&mut self, _paths: Vec<PathBuf>) -> Result<(), String> {
            lock(&self.0).push("begin");
            Ok(())
        }

        fn cancel(&mut self) {
            lock(&self.0).push("cancel");
        }

        fn dropped(&mut self) {
            lock(&self.0).push("dropped");
        }

        fn press_after_begin(&self) -> bool {
            true
        }

        fn pressed(&mut self, button: u8) {
            assert_eq!(button, BUTTON_LEFT);
            lock(&self.0).push("down");
        }

        fn files_in(&mut self) {
            lock(&self.0).push("in");
        }
    }

    #[test]
    fn the_sink_hears_of_the_press_and_that_the_files_are_in_before_the_release() {
        let in_rig = || {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let (tx, put) = mpsc::channel();
            let (_, sinking) = recorder();
            let sink = Box::new(InSink(calls.clone()));
            let d =
                Dropper::new(sink, FakeHost(tx, Arc::default()), Some(root()), sinking).unwrap();
            (d, calls, put)
        };
        // In after the drag began: told at once, then dropped at the release.
        let (mut d, calls, put) = in_rig();
        d.start(42, names(), LEFT);
        d.files(7, Vec::new());
        assert_eq!(*lock(&calls), ["begin", "down"], "another copy");
        d.files(42, paths());
        assert_eq!(*lock(&calls), ["begin", "down", "in"]);
        d.up(BUTTON_LEFT, None);
        assert_eq!(*lock(&calls), ["begin", "down", "in", "dropped"]);
        assert_eq!(put.try_iter().collect::<Vec<_>>(), [DOWN, UP]);

        // In before the drag came: told once it began.
        let (mut d, calls, _) = in_rig();
        d.files(42, paths());
        d.start(42, names(), LEFT);
        assert_eq!(*lock(&calls), ["begin", "down", "in"]);
        // Once: a later drag of the same copy is not told again.
        d.up(BUTTON_LEFT, None);
        d.start(42, names(), LEFT);
        assert_eq!(
            *lock(&calls),
            ["begin", "down", "in", "dropped", "begin", "down"]
        );

        // A drag that did not begin is not told.
        let (mut d, calls, _) = in_rig();
        d.files(42, paths());
        d.start(42, Vec::new(), LEFT);
        assert!(lock(&calls).is_empty());
    }

    #[test]
    fn the_queued_sink_hands_on_how_its_drag_ended_where_it_can() {
        let fake = || {
            let (tx, _) = mpsc::channel();
            let sink = Box::new(FakeSink {
                calls: Arc::default(),
                press_after: true,
                left_only: false,
                landing: Arc::default(),
            });
            let (_, sinking) = recorder();
            Dropper::new(sink, FakeHost(tx, Arc::default()), Some(root()), sinking).unwrap()
        };
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        let slot: ReleaseSlot = Arc::default();
        let q = Queued::start(fake(), Some(slot.clone())).unwrap();
        q.on_release(Box::new(move |id, d| lock(&g).push((id, d))));
        let told = lock(&slot);
        let f = told.as_ref().expect("kept");
        f(1, true);
        f(2, false);
        assert_eq!(*lock(&got), [(1, true), (2, false)]);
        assert!(q.drops());

        // A sink that sees the release itself keeps nothing.
        let q = Queued::start(fake(), None).unwrap();
        q.on_release(Box::new(|_, _| panic!("told")));
        assert!(q.drops());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_portal_sink_starts_no_drag_without_the_pointer_and_says_it_ended() {
        // No test opens the remote desktop session: not granted yet.
        assert_eq!(
            crate::remote_desktop::pointer(),
            crate::remote_desktop::Grant::Pending
        );
        let calls = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = told.clone();
        let mut p = Pressed {
            inner: Box::new(FakeSink {
                calls: calls.clone(),
                press_after: true,
                left_only: false,
                landing: Arc::default(),
            }),
            drag: Arc::new(AtomicU64::new(42)),
            ended: Arc::new(move |id, d| lock(&t).push((id, d))),
        };
        assert!(p.press_after_begin());
        assert!(p.begin(paths()).is_err());
        assert!(lock(&calls).is_empty(), "begun");
        assert_eq!(
            *lock(&told),
            [(42, false)],
            "the capture lets go of its button"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_press_of_a_drag_waits_for_the_capture_that_goes_on() {
        use std::time::{Duration, Instant};
        let keeps = Arc::new(Keeps::new());
        // None goes on: at once.
        let t = Instant::now();
        keeps.ask(Duration::from_secs(30));
        assert!(t.elapsed() < Duration::from_secs(5));
        let (wake, woken) = mpsc::channel();
        keeps.keep(Box::new(move || {
            let _ = wake.send(());
        }));
        assert!(!keeps.asked());
        let k = keeps.clone();
        let press = thread::spawn(move || {
            k.ask(Duration::from_secs(30));
            Instant::now()
        });
        woken.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(keeps.asked());
        thread::sleep(Duration::from_millis(30));
        assert!(!press.is_finished(), "it would go to the capture");
        let freed = Instant::now();
        keeps.free();
        assert!(press.join().unwrap() >= freed);
        assert!(!keeps.asked());
        // One that is not let go of: the press does not wait for ever.
        keeps.keep(Box::new(|| {}));
        let t = Instant::now();
        keeps.ask(Duration::from_millis(30));
        assert!(t.elapsed() >= Duration::from_millis(30));
        assert!(!keeps.asked());
        let t = Instant::now();
        keeps.ask(Duration::from_secs(30));
        assert!(t.elapsed() < Duration::from_secs(5), "once");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_drag_that_begins_again_has_its_button_let_go_of_first() {
        let put = Mutex::new(Vec::new());
        let r = down_again(
            BUTTON_LEFT,
            |b| lock(&put).push((b, false)),
            |b, down| {
                lock(&put).push((b, down));
                Ok(())
            },
        );
        assert_eq!(r, Ok(()));
        assert_eq!(*lock(&put), [(BUTTON_LEFT, false), (BUTTON_LEFT, true)]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_press_the_portal_does_not_take_ends_the_drag() {
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = told.clone();
        let mut host = PortalHost {
            log: |_| {},
            drag: Arc::default(),
            pressed: Arc::new(AtomicU8::new(NONE)),
            ended: Arc::new(move |id, d| lock(&t).push((id, d))),
            put: |_, _| Ok(()),
        };
        let _drag = host.drag_lease(41);
        host.button(BUTTON_LEFT, true);
        host.button(BUTTON_LEFT, false);
        assert_eq!(*lock(&told), []);
        let _drag = host.drag_lease(42);
        host.put = |_, _| Err("the session ended".into());
        host.button(BUTTON_LEFT, true);
        assert_eq!(
            *lock(&told),
            [(42, false)],
            "the capture lets go of its button"
        );
        assert_eq!(host.pressed.load(Ordering::Acquire), NONE);
    }

    #[test]
    fn the_queued_sink_keeps_a_cancel_that_came_before_the_drag() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (tx, put) = mpsc::channel();
        let sink = Box::new(FakeSink {
            calls: calls.clone(),
            press_after: true,
            left_only: false,
            landing: Arc::default(),
        });
        let (told, sinking) = recorder();
        let d = Dropper::new(sink, FakeHost(tx, Arc::default()), Some(root()), sinking).unwrap();
        let q: Arc<dyn ServerSink> = Arc::new(Queued::start(d, None).unwrap());
        // The hub calls copy 42 off before the capture hands its drag on.
        q.cancel(42);
        q.start(42, names(), LEFT);
        q.up(BUTTON_LEFT);
        q.start(43, names(), LEFT);
        let wait = Duration::from_secs(60);
        assert_eq!(put.recv_timeout(wait).unwrap(), DOWN);
        let other = root().join(clip::files::dir_name(43));
        let other = vec![other.join("a.txt"), other.join("folder")];
        assert_eq!(*lock(&calls), [SinkCall::Begin(other)], "only 43 began");
        assert_eq!(*lock(&told), [true]);
        assert!(put.try_iter().next().is_none());
    }

    /// A sink begun apart whose steps wait for the test: it begins at a
    /// word, its drag follows the mouse and is over once the senders go.
    struct SlowSink {
        go: Receiver<()>,
        starting: Option<Receiver<()>>,
        ending: Option<Receiver<()>>,
    }

    impl DragSink for SlowSink {
        fn begin(&mut self, _paths: Vec<PathBuf>) -> Result<(), String> {
            let _ = self.go.recv_timeout(Duration::from_secs(60));
            Ok(())
        }

        fn streams(&self) -> bool {
            true
        }

        fn begin_streamed(&mut self, paths: Vec<PathBuf>, _feed: Arc<Feed>) -> Result<(), String> {
            self.begin(paths)
        }

        fn cancel(&mut self) {}

        fn starting(&mut self) -> Option<Receiver<()>> {
            self.starting.take()
        }

        fn ending(&mut self) -> Option<Receiver<()>> {
            self.ending.take()
        }

        fn press_after_begin(&self) -> bool {
            true
        }
    }

    #[test]
    fn the_clicks_after_a_drop_wait_for_it_and_go_in_where_they_were_made() {
        static X: AtomicU32 = AtomicU32::new(0);
        fn cursor() -> Option<Spot> {
            Some(at(X.load(Ordering::SeqCst)))
        }
        fn at(x: u32) -> Spot {
            Spot {
                x: x as i32,
                ..Spot::default()
            }
        }
        let wait = Duration::from_secs(60);
        let right = [(BUTTON_RIGHT, true), (BUTTON_RIGHT, false)];
        // Until which step the clicks come.
        for step in 0..3 {
            let (tx, put) = mpsc::channel();
            let (go, go_rx) = mpsc::channel();
            let (follows, starting) = mpsc::channel::<()>();
            let (over, ending) = mpsc::channel::<()>();
            let sink = Box::new(SlowSink {
                go: go_rx,
                starting: Some(starting),
                ending: Some(ending),
            });
            let placed: Arc<Mutex<Vec<Spot>>> = Arc::default();
            let host = FakeHost(tx, placed.clone());
            let d = Dropper::apart(sink, host, Some(root()), Box::new(|_| {})).unwrap();
            let mut q = Queued::start(d, None).unwrap();
            q.cursor = cursor;
            assert!(!q.holds(BUTTON_LEFT, true), "no drag");
            q.coming(receiving(0));
            q.start(42, names(), LEFT);
            assert!(!q.holds(BUTTON_RIGHT, true), "before the drop");
            assert_eq!(q.put_down(), 0, "its press has yet to go in");
            X.store(5, Ordering::SeqCst);
            q.up(BUTTON_LEFT);
            assert!(!q.holds(BUTTON_RIGHT, false), "went down as it is");
            let click = |x: u32| {
                X.store(x, Ordering::SeqCst);
                for (button, down) in right {
                    assert!(q.holds(button, down), "{step}: {x}");
                }
            };
            click(10);
            if step == 0 {
                click(20);
            }
            go.send(()).unwrap();
            assert_eq!(put.recv_timeout(wait).unwrap(), DOWN);
            if step == 1 {
                click(20);
            }
            assert!(put.try_recv().is_err(), "the drag does not follow yet");
            let until = Instant::now() + wait;
            while q.put_down() != LEFT {
                assert!(Instant::now() < until, "its press went in");
            }
            drop(follows);
            assert_eq!(put.recv_timeout(wait).unwrap(), UP);
            if step == 2 {
                click(20);
            }
            assert!(put.try_recv().is_err(), "the drop is not over");
            drop(over);
            for (button, down) in right.into_iter().chain(right) {
                assert_eq!(put.recv_timeout(wait).unwrap(), (button, down));
            }
            assert_eq!(*lock(&placed), [5, 10, 10, 20, 20].map(at));
            let until = Instant::now() + wait;
            // A press that meets the drag's timer at work is held once more.
            while q.holds(BUTTON_RIGHT, true) {
                assert!(Instant::now() < until, "over");
                assert!(q.holds(BUTTON_RIGHT, false));
                for (button, down) in right {
                    assert_eq!(put.recv_timeout(wait).unwrap(), (button, down));
                }
            }
            assert!(!q.holds(BUTTON_RIGHT, false), "over");
            // The same copy once more: not the press of the drag before.
            q.start(42, names(), LEFT);
            assert_eq!(q.put_down(), 0, "{step}");
        }
    }

    /// [`FakeHost`] behind a window run as administrator.
    #[derive(Clone)]
    struct BlockedHost(FakeHost);

    impl Host for BlockedHost {
        fn button(&self, button: u8, down: bool) {
            self.0.button(button, down);
        }

        fn got_through(&self) -> bool {
            false
        }

        fn log(&self, args: fmt::Arguments<'_>) {
            self.0.log(args);
        }
    }

    /// However soon the sink's `begin` is over.
    #[test]
    fn a_press_that_does_not_get_through_ends_a_drag_that_begins_at_once() {
        for n in 0..300 {
            let (tx, put) = mpsc::channel();
            let (go, go_rx) = mpsc::channel();
            go.send(()).unwrap();
            let sink = Box::new(SlowSink {
                go: go_rx,
                starting: None,
                ending: None,
            });
            let host = BlockedHost(FakeHost(tx, Arc::default()));
            let d = Dropper::apart(sink, host, Some(root()), Box::new(|_| {})).unwrap();
            let q = Queued::start(d, None).unwrap();
            q.coming(receiving(0));
            q.start(42, names(), LEFT);
            let wait = Duration::from_secs(60);
            assert_eq!(put.recv_timeout(wait).unwrap(), DOWN);
            let until = Instant::now() + wait;
            while !q.is_over() {
                assert!(Instant::now() < until, "round {n}: it did not get through");
                thread::yield_now();
            }
            assert_eq!(q.put_down(), 0);
        }
    }

    #[test]
    fn a_drag_whose_press_does_not_get_through_is_over_until_the_next() {
        let (tx, put) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        let sink = Box::new(SlowSink {
            go: go_rx,
            starting: None,
            ending: None,
        });
        let host = BlockedHost(FakeHost(tx, Arc::default()));
        let d = Dropper::apart(sink, host, Some(root()), Box::new(|_| {})).unwrap();
        let q = Queued::start(d, None).unwrap();
        q.coming(receiving(0));
        q.start(42, names(), LEFT);
        assert!(!q.is_over(), "its press has yet to go in");
        go.send(()).unwrap();
        let wait = Duration::from_secs(60);
        assert_eq!(put.recv_timeout(wait).unwrap(), DOWN);
        let until = Instant::now() + wait;
        while !q.is_over() {
            assert!(Instant::now() < until, "it did not get through");
        }
        assert_eq!(q.put_down(), 0);
        q.start(43, names(), LEFT);
        assert!(!q.is_over(), "that of the drag before");
    }

    #[test]
    fn the_capture_stopping_puts_no_button_up_in_that_never_went_down() {
        let (tx, put) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        let sink = Box::new(SlowSink {
            go: go_rx,
            starting: None,
            ending: None,
        });
        let host = FakeHost(tx, Arc::default());
        let mut d = Dropper::apart(sink, host, Some(root()), Box::new(|_| {})).unwrap();
        d.coming(receiving(0));
        d.start(42, names(), LEFT);
        d.stop();
        go.send(()).unwrap();
        drop(d);
        assert_eq!(put.try_iter().count(), 0);
    }
}
