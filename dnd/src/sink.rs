//! The side a file drag ends on: files dragged from another screen onto
//! this one.
//!
//! The server sends `Msg::DragFiles` when a file drag crosses over, between
//! the Enter and the button-down of the drag; the files follow on the file
//! channel. A [`DragSink`] (one per OS) starts a drag of its own here that
//! carries where they will be, before or after that button-down goes in as
//! it asks. A button-down that comes right after an Enter waits up to
//! [`PRESS_WAIT`] for a `DragFiles` behind it. When the button goes up, the drop waits
//! until every file is in and its SHA-256 checked: the button-up is held
//! back until then and injected after, and clicks of that button made
//! meanwhile do not go in, as their button-up would drop. Escape, the
//! cursor leaving, the copy failing, nothing of the files coming for
//! [`HOLD_TIMEOUT`] while the drop waits, or `Msg::DragCancel` from the
//! server call the drag off instead.
//!
//! On a sink that can ([`DragSink::streams`]), a drag drops as soon as the
//! button goes up instead, whatever the size of its copy: the target reads
//! the files while they still come, through a [`Feed`]. The sink needs what
//! the copy holds (names, sizes, folders) when the drag begins; the file
//! copy tells it when the copy starts coming in (`Finished::Receiving`), and
//! the drag waits up to [`ENTRIES_WAIT`] for it, holding its press back
//! meanwhile. Without it by then, the drag begins as one whose drop waits.
//!
//! The copy of a drag is the core's to remove once the drag is over and the
//! copy is in (see [`Copies`]): at once when the drag was called off, and
//! when it dropped streamed, once the target is done reading it (what it
//! reads through, a mount, placeholders or promised files, keeps the folder
//! till then, see `clip::files::keep`), or on Windows [`KEPT_AFTER_DROP`]
//! after the drop with the copy all in at the latest, as Explorer may hold
//! it for as long as it asks whether to replace files (see `sink_win`).
//! A copy dropped as paths goes at
//! once when the sink tells that nothing took the drop
//! ([`DragSink::landing`]); else nothing tells when its target is done
//! with the paths, and it stays for the next copy to remove, or for
//! [`KEPT_AFTER_DROP`].
//!
//! What the user is told of the copy of a drag (its progress, its end)
//! waits until its drop is taken (`clip::files::notice::drop_taken`): when
//! the button goes up, where the drop waits for the files, and once the
//! sink tells that its target took it where it drops at once. A drag called
//! off before its drop, or a drop nothing took, tells nothing of its copy;
//! a copy still coming for a drop nothing took is called off on both sides
//! (see [`Notices`]). A drop that would wait for its files is called off at
//! the button-up when the target under the cursor said it takes nothing
//! ([`DragSink::taking`]), rather than once they are all in. The source
//! hears how the drop ended as it is known (`Msg::DragLanded`), so that it
//! tells its user of the copy only when the drop was taken.
//!
//! A sink's `begin` may wait seconds for its window. With a [`Beginner`]
//! ([`Drag::apart`]) it runs on a thread of its own, and the thread that
//! brings the input goes on: keys, motions and pings pass, and the buttons
//! wait and go in, in order, once the drag began. A drag called off
//! meanwhile ends as soon as its `begin` returns; its press, if it did not
//! go in, stays out with its button-up. The buttons that come after that
//! wait until it refuses its drop, up to [`CANCEL_WAIT`] from the call-off:
//! the sink's window may take them already. A press let in while `begin`
//! still runs starts no drag, as the sink is told of the call-off at once
//! ([`DragSink::watch`]), and its button-up waits again, as long, once
//! `begin` returned. On a sink whose drag follows the mouse only some time
//! after its press ([`DragSink::starting`]) the buttons wait until it does,
//! as a button-up before that is not its own.
//!
//! After the button-up of a drop, the system may go on with the drag for a
//! moment and take a click made meanwhile for its own. On a sink that tells
//! when that is over ([`DragSink::ending`]) the buttons after the drop wait
//! for it, up to [`END_WAIT`], and go in where they were made; the next drag
//! does not wait. So they do, up to [`CANCEL_WAIT`], after a drag called off
//! whose sink has yet to refuse its drop ([`DragSink::cancelling`]); the
//! cursor leaving or coming again, the end of the connection and the next
//! drag, which let buttons go, wait for it in [`DragCtl`], without its lock.
//! A drag of this system's own that crossed to another screen has its
//! button-up held back the same way until it is declined ([`Holder`]), and
//! the cursor leaving, which comes right after, goes in behind it.

use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clip::files::{Entry, Finished, Notice, Reason};
use proto::{BUTTON_LEFT, Msg, Spot};

use crate::cpu::{self, Cpu};
use crate::source::DECLINE_WAIT;
use crate::stream::Feed;

/// Longest a drop waiting for its files hears nothing of them (the button
/// went up, or the last part came) before it is called off.
pub const HOLD_TIMEOUT: Duration = clip::files::STALL;
/// Longest a drag on a sink that streams waits for what its copy holds
/// before it begins anyway, as one whose drop waits for the files.
pub const ENTRIES_WAIT: Duration = Duration::from_secs(1);
/// Evdev code of Escape.
const KEY_ESC: u32 = 1;
/// Copies that ended before their `DragFiles` came, kept to match it.
const EARLY_MAX: usize = 4;
/// Copies of the drags that came last [`Copies`] keeps track of.
const COPIES_MAX: usize = 8;
/// How long the copy of a drop of its paths stays after the drop, when no
/// newer copy removed it first (see the module comment). Nothing tells when
/// its target is done with the paths: this is as long as a copy folder
/// never completed that nothing changed in is left before it is taken for
/// left behind (`clip::files::UNFINISHED_AFTER`).
pub const KEPT_AFTER_DROP: Duration = clip::files::UNFINISHED_AFTER;
/// How long a button-down right after an Enter waits for a `DragFiles`
/// that may come after it (a server that sends the press first).
pub const PRESS_WAIT: Duration = Duration::from_millis(50);
/// Longest a drag begun on a [`Beginner`] may take to begin before it is
/// called off: longer than the sinks themselves wait, up to 10 s and again
/// as long when the one with `begin_streamed` did not start, and up to 20 s
/// once on Windows.
pub const BEGIN_WAIT: Duration = Duration::from_secs(25);
/// How long the buttons made after a drag's press wait for it to begin
/// whatever they are. From then on a press calls the drag off, and goes in
/// with the others: who only waits for the drop gets it, who clicks gets
/// the clicks. On a computer that was busy all the while ([`cpu::busy`]) the
/// drag gets on yet, only later: it is asked again every [`ASK_EVERY`].
pub const CLICK_WAIT: Duration = Duration::from_secs(5);
pub const ASK_EVERY: Duration = Duration::from_millis(100);

/// Longest the buttons after a drop wait for its drag to end
/// ([`DragSink::ending`]).
pub const END_WAIT: Duration = Duration::from_secs(1);
/// Longest a drag called off is waited for to refuse its drop
/// ([`DragSink::cancelling`]).
pub const CANCEL_WAIT: Duration = Duration::from_millis(500);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What [`DragSink::calling_off`] gave for the drag that begins.
type CallingOff = Arc<Mutex<Option<Box<dyn Fn() + Send>>>>;

/// Starts and ends the native drag on this system.
///
/// When `begin` runs, Enter is injected, and so is the button-down of the
/// drag unless [`DragSink::press_after_begin`]; the cursor goes on moving as
/// usual. Calls never overlap; `cancel` only follows a `begin` that went
/// through.
pub trait DragSink: Send {
    /// Starts a drag at the cursor carrying `paths`. They do not exist yet:
    /// they do, complete and checked, by the time the held button-up is
    /// injected. Returns at once (the drag runs on a thread or loop of the
    /// sink's own), or once its window is there ([`Beginner`]); an error
    /// calls the drag off.
    fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String>;

    /// Ends the drag without a drop. The held button-up, if any, is injected
    /// right after this returns and must not drop.
    fn cancel(&mut self);

    /// As `cancel`, which it calls by default, without waiting for the drop
    /// to be refused: told or hung up on once it is. The core keeps every
    /// button, and whatever else may let one go, back until then. `None`: it
    /// is refused already.
    fn cancelling(&mut self) -> Option<Receiver<()>> {
        self.cancel();
        None
    }

    /// Given before the `begin` of each drag a [`Beginner`] begins: `off` is
    /// set once that drag is called off, which may be while it begins and
    /// before any button that comes after goes in. A press the sink sees
    /// from then on must start no drag, and `begin` may give up. Does
    /// nothing by default.
    fn watch(&mut self, off: Arc<AtomicBool>) {
        let _ = off;
    }

    /// The button-up of the drop goes in next. Another program may have let go
    /// of the button before: files that are not in yet are not dropped until
    /// this. Does nothing by default.
    fn dropping(&mut self) {}

    /// The held button-up was just injected: the drop happens.
    fn dropped(&mut self) {}

    /// Asked with `watch`: called when `off` is set, before a button after
    /// that goes in, for a window of the sink's to take none of them. Must
    /// not wait for anything. `None`, the default: nothing to do.
    fn calling_off(&mut self) -> Option<Box<dyn Fn() + Send>> {
        None
    }

    /// Asked right after `pressed` when a [`Beginner`] began the drag: hung
    /// up on once the system's drag follows the mouse. A button-up put in
    /// before that drops wherever the cursor is by then. `None`, the
    /// default: it can go in at once.
    fn starting(&mut self) -> Option<Receiver<()>> {
        None
    }

    /// Asked right after `dropped` when a [`Beginner`] began the drag: hung
    /// up on once the drag is over on this system, which takes the buttons
    /// that come before that for the drag's. `None`, the default: they can
    /// go in at once.
    fn ending(&mut self) -> Option<Receiver<()>> {
        None
    }

    /// True when the sink can drop a copy before it is all in
    /// ([`DragSink::begin_streamed`]). The core then waits up to
    /// [`ENTRIES_WAIT`] for what each copy holds before it begins the drag.
    fn streams(&self) -> bool {
        false
    }

    /// As `begin`, for a copy still coming into
    /// `feed.dir()` (the folder of `paths`): the button-up is injected as
    /// soon as it comes, followed by `dropped`, and the target reads the
    /// files while `feed` says they come. The core tells `feed` when the copy
    /// is in or failed. Only called when [`DragSink::streams`]; an error and
    /// the core begins the drag with `begin` instead.
    fn begin_streamed(&mut self, paths: Vec<PathBuf>, feed: Arc<Feed>) -> Result<(), String> {
        let _ = (paths, feed);
        Err("this sink cannot drop files before they are in".into())
    }

    /// True when the drag's button-down must land on a window of the
    /// sink's own: the core calls `begin` first (it returns once that
    /// window is under the cursor) and injects the button-down after it.
    /// False: the button-down is injected first, then `begin` runs.
    fn press_after_begin(&self) -> bool {
        false
    }

    /// Whether this system drags with the left button alone. The core then
    /// puts the button of a drag, whichever it is, in as the left one, down
    /// and up. Asked once.
    fn left_only(&self) -> bool {
        false
    }

    /// The button-down of the drag begun last went in after `begin`
    /// (`press_after_begin`): `button`. Does nothing by default.
    fn pressed(&mut self, button: u8) {
        let _ = button;
    }

    /// That button-down did not get through ([`Host::got_through`]): the drag
    /// is called off. Does nothing by default.
    fn blocked(&mut self) {}

    /// The files of the drag begun last are all in and checked, while its
    /// button may still be down: a sink that holds back what a target
    /// asks for until the drop may hand it out now. Does nothing by
    /// default.
    fn files_in(&mut self) {}

    /// Whether the window under the cursor takes the drop of the drag
    /// begun last, as its target said last; `None` when that is not known.
    /// Asked as the button goes up while the files still come: a drop
    /// nothing is to take is called off then rather than held until they
    /// are in. Not known by default.
    fn taking(&self) -> Option<bool> {
        None
    }

    /// Where to tell how the drag begun last ended, once its thread knows
    /// ([`Landing::landed`]). Called right after a `begin` that went
    /// through, before `keep`. Tells nothing by default: a drop is then
    /// taken as one its target took.
    fn landing(&mut self, landing: Landing) {
        drop(landing);
    }

    /// Keeps `lease` (see [`Host::lease`]) for as long as other programs can
    /// still see the drag begun last: until the thread that runs it is done.
    /// Called right after a `begin` that went through. Drops it at once by
    /// default.
    fn keep(&mut self, lease: Lease) {
        drop(lease);
    }
}

/// Lets go of a copy's drag when dropped; see [`Host::lease`].
#[derive(Default)]
pub struct Lease(Option<Box<dyn FnOnce() + Send + Sync>>);

impl Lease {
    /// A lease that calls `let_go` when dropped.
    pub fn new(let_go: Box<dyn FnOnce() + Send + Sync>) -> Lease {
        Lease(Some(let_go))
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// Removes the folder `dir` of copy `id`; see [`Drag::removing`].
pub type Remove = Arc<dyn Fn(u64, &Path) + Send + Sync>;

/// Removes the copy folder `dir` on a thread of its own once nothing keeps
/// it (`clip::files::remove_dir`); in place when no thread can be started.
pub fn remove_later(dir: &Path) {
    let theirs = dir.to_path_buf();
    let spawned = thread::Builder::new()
        .name("files-rm".into())
        .spawn(move || clip::files::remove_dir(&theirs));
    if spawned.is_err() {
        clip::files::remove_dir(dir);
    }
}

/// How the drag of a copy ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Over {
    Dropped,
    CalledOff,
}

/// What became of the copy of a drag.
#[derive(Debug, Clone)]
struct Leftover {
    id: u64,
    /// Where it comes in.
    dir: PathBuf,
    /// It came in whole.
    is_in: bool,
    /// Its drag began with `begin_streamed`: the target reads it through
    /// what keeps its folder while it does.
    streamed: bool,
    over: Option<Over>,
    /// What the sink told of the drop ([`Landing::landed`]).
    landed: Option<bool>,
    /// The sink let go of where to tell it without telling.
    untold: bool,
    /// The button went up for its drop: it dropped, or its drop waits for
    /// the files.
    released: bool,
    /// What the user is told of it was let through (`true`) or shut out.
    told: Option<bool>,
    /// Dropped as paths: removed then.
    until: Option<Instant>,
    /// Removed already.
    removed: bool,
}

impl Leftover {
    /// Whether it is to be removed at `now`.
    fn due(&self, now: Instant) -> bool {
        let gone = match self.over {
            Some(Over::CalledOff) => true,
            Some(Over::Dropped) => {
                self.streamed || self.landed == Some(false) || self.until.is_some_and(|t| now >= t)
            }
            None => false,
        };
        self.is_in && gone && !self.removed
    }

    /// Whether what the user is told of it goes from now on, when that is
    /// known and was not decided before (see the module comment).
    fn notices(&self) -> Option<bool> {
        if self.told.is_some() {
            return None;
        }
        if self.landed == Some(false) || self.over == Some(Over::CalledOff) && !self.released {
            return Some(false);
        }
        if !self.released {
            return None;
        }
        if !self.streamed || self.landed == Some(true) || self.untold {
            return Some(true);
        }
        None
    }
}

/// Tells the user of the copy of a drag once its drop is known: `id`,
/// `taken` or not, and whether the copy still comes in (`coming`).
pub(crate) type Notices = Arc<dyn Fn(u64, bool, bool) + Send + Sync>;

/// [`Notices`] of the process: lets through or shuts out what is told of
/// the copy, and calls one still coming off when nothing took its drop, on
/// a thread of its own (the file copy tells the core, whose locks may be
/// held here).
fn notices() -> Notices {
    Arc::new(|id, taken, coming| {
        if taken {
            clip::files::notice::drop_taken(id);
            return;
        }
        clip::files::notice::drop_not_taken(id);
        if coming {
            let spawned = thread::Builder::new()
                .name("files-off".into())
                .spawn(move || clip::files::cancel_copy(id));
            if spawned.is_err() {
                clip::files::cancel_copy(id);
            }
        }
    })
}

/// The copies of the drags that came last, newest last, each removed once
/// its drag is over and it is in: when the drag was called off, dropped
/// streamed, or dropped on nothing that took it, and a while after a drop
/// of its paths (see the module comment).
struct Copies {
    copies: VecDeque<Leftover>,
    remove: Remove,
    notices: Notices,
    /// To the server, as [`Drag`] replies.
    reply: Reply,
}

impl Copies {
    /// The drag of copy `id`, coming into `dir`, came.
    fn came(&mut self, id: u64, dir: &Path) {
        self.copies.retain(|c| c.id != id);
        if self.copies.len() == COPIES_MAX {
            self.copies.pop_front();
        }
        self.copies.push_back(Leftover {
            id,
            dir: dir.to_path_buf(),
            is_in: false,
            streamed: false,
            over: None,
            landed: None,
            untold: false,
            released: false,
            told: None,
            until: None,
            removed: false,
        });
    }

    /// Changes what is known of copy `id`, if its drag came, and removes it
    /// when the time came.
    fn with(&mut self, id: u64, f: impl FnOnce(&mut Leftover)) {
        let Some(c) = self.copies.iter_mut().find(|c| c.id == id) else {
            return;
        };
        f(c);
        if let Some(taken) = c.notices() {
            c.told = Some(taken);
            (lock(&self.reply))(Msg::DragLanded {
                transfer_id: id,
                taken,
            });
            (self.notices)(id, taken, !c.is_in);
        }
        if c.due(Instant::now()) {
            c.removed = true;
            (self.remove)(id, &c.dir);
        }
    }

    /// Removes the copies whose time came by `now`.
    fn sweep(&mut self, now: Instant) {
        for c in self.copies.iter_mut().filter(|c| c.due(now)) {
            c.removed = true;
            (self.remove)(c.id, &c.dir);
        }
    }

    /// When the next copy dropped as paths is to be removed.
    fn next(&self) -> Option<Instant> {
        self.copies
            .iter()
            .filter(|c| c.is_in && !c.removed)
            .filter_map(|c| c.until)
            .min()
    }

    fn over(&mut self, id: u64, over: Over) {
        self.with(id, |c| {
            c.over.get_or_insert(over);
        });
    }
}

/// Where a sink tells how the drag of a copy ended; see
/// [`DragSink::landing`].
/// Let go of without telling, the drop is taken as one its target took.
pub struct Landing {
    id: u64,
    copies: Option<Weak<Mutex<Copies>>>,
    /// Told as the drag ended ([`Landing::telling`]).
    told: Option<Box<dyn FnOnce() + Send>>,
}

impl Landing {
    /// Tells `f` too, as the drag ended, its button seen to go up or not.
    pub fn telling(mut self, f: Box<dyn FnOnce() + Send>) -> Landing {
        self.told = Some(f);
        self
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn of_no_copy(told: impl FnOnce() + Send + 'static) -> Landing {
        Landing {
            id: 0,
            copies: None,
            told: Some(Box::new(told)),
        }
    }

    /// The drag ended, and whether its target took it is told later.
    #[cfg(target_os = "macos")]
    pub(crate) fn ended(&mut self) {
        if let Some(f) = self.told.take() {
            f();
        }
    }

    /// The drag dropped and its target took it (`took`), or it ended with
    /// nothing taking it: let go where nothing takes files, a drop the
    /// target declined, or called off.
    pub fn landed(mut self, took: bool) {
        if let Some(f) = self.told.take() {
            f();
        }
        if let Some(c) = self.copies.take().and_then(|c| c.upgrade()) {
            lock(&c).with(self.id, |c| {
                c.landed.get_or_insert(took);
            });
        }
    }
}

impl Drop for Landing {
    fn drop(&mut self) {
        if let Some(c) = self.copies.take().and_then(|c| c.upgrade()) {
            lock(&c).with(self.id, |c| c.untold = true);
        }
    }
}

/// Where a sink's drag thread holds the [`Lease`] of its drag: let go of
/// once the thread is done ([`Kept::done`]), or at once when it is done
/// already. It tells the [`Landing`] of its drag how the drag ended once
/// it has both that and what the thread knows ([`Kept::landed`]), in
/// either order.
#[derive(Default)]
pub(crate) struct Kept(Mutex<KeptState>);

#[derive(Default)]
struct KeptState {
    done: bool,
    lease: Option<Lease>,
    landing: Option<Landing>,
    landed: Option<bool>,
    /// Told when nothing took the drop.
    not_taken: Option<Box<dyn FnOnce() + Send>>,
}

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
impl Kept {
    pub(crate) fn keep(&self, lease: Lease) {
        let mut k = lock(&self.0);
        if k.done {
            drop(k);
            drop(lease);
        } else {
            k.lease = Some(lease);
        }
    }

    /// See [`DragSink::landing`].
    pub(crate) fn landing(&self, landing: Landing) {
        let landed = {
            let mut k = lock(&self.0);
            if k.landed.is_none() {
                k.landing = Some(landing);
                return;
            }
            k.landed
        };
        if let Some(took) = landed {
            landing.landed(took);
        }
    }

    /// Calls `f` when the drag ends with nothing taking the drop (a mount
    /// nothing is to read, say); at once when it did already.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn if_not_taken(&self, f: Box<dyn FnOnce() + Send>) {
        let mut k = lock(&self.0);
        if k.landed == Some(false) {
            drop(k);
            f();
        } else {
            k.not_taken = Some(f);
        }
    }

    /// The drag thread knows how its drag ended: its target took the drop
    /// (`took`), or nothing took it. Once.
    pub(crate) fn landed(&self, took: bool) {
        let (landing, not_taken) = {
            let mut k = lock(&self.0);
            if k.landed.is_some() {
                return;
            }
            k.landed = Some(took);
            let not_taken = if took { None } else { k.not_taken.take() };
            (k.landing.take(), not_taken)
        };
        if let Some(l) = landing {
            l.landed(took);
        }
        if let Some(f) = not_taken {
            f();
        }
    }

    /// Tells the user that the drag ended as a window run as administrator is
    /// in front. Before [`Kept::landed`].
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn tell_blocked(&self) {
        let id = lock(&self.0).landing.as_ref().map(|l| l.id);
        if let Some(id) = id {
            let why = Reason::AdminInFront;
            clip::files::report(&Notice::DragCalledOff { id, why });
        }
    }

    /// The drag thread is done: nothing of its drag is left to see.
    pub(crate) fn done(&self) {
        let lease = {
            let mut k = lock(&self.0);
            k.done = true;
            k.lease.take()
        };
        drop(lease);
    }
}

/// What the target under the cursor said last of the drop of a sink's
/// drag, kept by its thread for [`DragSink::taking`].
#[derive(Default)]
pub(crate) struct Taking(AtomicU8);

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
impl Taking {
    pub(crate) fn set(&self, takes: Option<bool>) {
        let v = match takes {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        };
        self.0.store(v, Ordering::Release);
    }

    pub(crate) fn get(&self) -> Option<bool> {
        match self.0.load(Ordering::Acquire) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }
}

/// The sink, kept across connections.
pub type SharedSink = Arc<Mutex<Box<dyn DragSink>>>;

/// The paths `names` (top-level names from `DragFiles`) are received at
/// under `dir`, named as the copy names them on this system (see
/// `clip::files::list::local_top_names`); an error when one could leave
/// `dir`.
pub fn paths_in(dir: &Path, names: &[String]) -> Result<Vec<PathBuf>, String> {
    if names.is_empty() {
        return Err("no files".into());
    }
    if let Some(n) = names.iter().find(|n| n.contains('/')) {
        let n = clip::files::list::shown(n);
        return Err(format!("{n} is not a top-level name"));
    }
    Ok(clip::files::list::local_top_names(names)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|n| dir.join(n))
        .collect())
}

/// Runs the `begin`s of a sink on a thread of its own, one after the other,
/// for the [`Drag`]s of every connection in turn (see the module comment).
/// The thread ends once this and the drags using it are gone.
#[derive(Clone)]
pub struct Beginner {
    sink: SharedSink,
    todo: Sender<Todo>,
    /// What the sink says of itself, asked once: it is locked while a drag
    /// begins.
    streams: bool,
    press_after: bool,
    left_only: bool,
}

impl Beginner {
    pub fn start(sink: SharedSink) -> std::io::Result<Beginner> {
        let (tx, todo) = mpsc::channel();
        let (streams, press_after, left_only) = {
            let s = lock(&sink);
            (s.streams(), s.press_after_begin(), s.left_only())
        };
        {
            let sink = sink.clone();
            thread::Builder::new()
                .name("drag-begin".into())
                .spawn(move || begin_loop(&sink, &todo))?;
        }
        Ok(Beginner {
            sink,
            todo: tx,
            streams,
            press_after,
            left_only,
        })
    }

    pub fn sink(&self) -> &SharedSink {
        &self.sink
    }
}

/// What the thread of a [`Beginner`] is given to do.
enum Todo {
    Begin(Begin),
    /// Wait for what [`Held`] says, on a thread of its own: the next drag is
    /// not to begin later for it.
    End(End),
    /// Wait for the drag begun to follow the mouse, on a thread of its own
    /// too.
    Start(Start),
}

/// The buttons after a drag's press wait for it to follow the mouse
/// ([`DragSink::starting`]).
struct Start {
    stage: Arc<Mutex<Stage>>,
    follows: Receiver<()>,
    back: Weak<Shared>,
}

impl Start {
    fn run(&self) {
        // One that takes longer is called off (`Drag::tick`).
        let _ = self.follows.recv_timeout(BEGIN_WAIT);
        if let Some(s) = self.back.upgrade() {
            s.with(|d| d.follows(&self.stage));
        }
    }
}

/// What the buttons held back wait for ([`Ending`]).
struct End {
    /// Which wait, by [`Ending::waits`].
    wait: u64,
    over: Receiver<()>,
    until: Instant,
    back: Weak<Shared>,
}

impl End {
    fn run(&self) {
        let left = self.until.saturating_duration_since(Instant::now());
        let _ = self.over.recv_timeout(left);
        if let Some(s) = self.back.upgrade() {
            s.with(|d| d.ended(self.wait));
        }
    }
}

/// A drag for a [`Beginner`] to begin.
struct Begin {
    id: u64,
    stage: Arc<Mutex<Stage>>,
    /// See [`DragSink::watch`].
    off: Arc<AtomicBool>,
    calling_off: CallingOff,
    paths: Vec<PathBuf>,
    feed: Option<Arc<Feed>>,
    copies: Weak<Mutex<Copies>>,
    lease: Lease,
    /// Whose drag it is, told how it went.
    back: Weak<Shared>,
}

/// Who ends a drag that a [`Beginner`] begins: the last to change this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Going,
    /// `begin` went through: the core's to end.
    Over,
    /// `begin` failed: nothing to end.
    Failed,
    /// Called off before that: the beginner's to end. The buttons are held
    /// back for it by this wait ([`Ending::waits`]).
    Off(u64),
}

/// How a `begin` went.
struct Began {
    r: Result<(), String>,
    /// Why it was not begun with `begin_streamed`, when that was tried.
    not_streamed: Option<String>,
}

impl Begin {
    /// The wait of the drag called off, if it was.
    fn off(&self) -> Option<u64> {
        match *lock(&self.stage) {
            Stage::Off(wait) => Some(wait),
            _ => None,
        }
    }

    /// Begins the drag on `sink`; `None` when it was called off, and then
    /// nothing of it is left on the sink and the buttons wait for it no more.
    fn run(&mut self, sink: &SharedSink) -> Option<Began> {
        let began = self.begin(sink);
        if began.is_none()
            && let Some(wait) = self.off()
        {
            self.ended(wait);
        }
        began
    }

    fn ended(&self, wait: u64) {
        if let Some(s) = self.back.upgrade() {
            s.with(|d| d.ended(wait));
        }
    }

    fn begin(&mut self, shared: &SharedSink) -> Option<Began> {
        let mut sink = lock(shared);
        if self.off().is_some() {
            return None;
        }
        sink.watch(self.off.clone());
        *lock(&self.calling_off) = sink.calling_off();
        let paths = std::mem::take(&mut self.paths);
        let streamed = self
            .feed
            .take()
            .map(|f| sink.begin_streamed(paths.clone(), f));
        let (r, not_streamed) = match streamed {
            Some(Ok(())) => (Ok(()), None),
            Some(Err(_)) if self.off().is_some() => return None,
            Some(Err(e)) => (sink.begin(paths), Some(e)),
            None => (sink.begin(paths), None),
        };
        if r.is_ok() {
            sink.landing(Landing {
                id: self.id,
                copies: Some(self.copies.clone()),
                told: None,
            });
            sink.keep(std::mem::take(&mut self.lease));
        }
        let wait = {
            let mut stage = lock(&self.stage);
            match *stage {
                Stage::Off(wait) => wait,
                _ => {
                    *stage = if r.is_ok() {
                        Stage::Over
                    } else {
                        Stage::Failed
                    };
                    return Some(Began { r, not_streamed });
                }
            }
        };
        // The core is locked before the sink.
        drop(sink);
        if r.is_ok() {
            self.cancel(shared, wait);
        }
        None
    }

    /// Ends the drag, called off as it began. The core holds the buttons
    /// back before the sink is asked, by `wait` if that is not over, until
    /// the drop is refused.
    fn cancel(&self, sink: &SharedSink, wait: u64) {
        let until = Instant::now() + CANCEL_WAIT;
        // The core is not kept while it waits: its connection may end.
        let wait = self
            .back
            .upgrade()
            .map(|s| s.with(|d| d.hold_begun(wait, until)));
        let refused = lock(sink).cancelling();
        if let Some(refused) = refused {
            let left = until.saturating_duration_since(Instant::now());
            let _ = refused.recv_timeout(left);
        }
        if let Some(wait) = wait {
            self.ended(wait);
        }
    }
}

fn begin_loop(sink: &SharedSink, todo: &Receiver<Todo>) {
    for t in todo {
        match t {
            Todo::Begin(mut b) => {
                if let Some(began) = b.run(sink)
                    && let Some(s) = b.back.upgrade()
                {
                    s.with(|d| d.begun(&b.stage, began));
                }
            }
            Todo::End(e) => {
                // Without a thread the buttons go in once their time is up
                // (`Drag::tick`).
                let _ = thread::Builder::new()
                    .name("drag-end".into())
                    .spawn(move || e.run());
            }
            Todo::Start(s) => {
                let (stage, back) = (s.stage.clone(), s.back.clone());
                let spawned = thread::Builder::new()
                    .name("drag-start".into())
                    .spawn(move || s.run());
                if spawned.is_err()
                    && let Some(back) = back.upgrade()
                {
                    back.with(|d| d.follows(&stage));
                }
            }
        }
    }
}

/// A button held back while its drag begins, and where the cursor was then
/// ([`Host::place`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Late {
    button: u8,
    down: bool,
    at: Option<Spot>,
}

/// A drag that a [`Beginner`] begins right now.
struct Beginning {
    stage: Arc<Mutex<Stage>>,
    /// See [`DragSink::watch`].
    off: Arc<AtomicBool>,
    /// Its press went in before it.
    pressed: bool,
    /// Its press, held back until it began.
    press: Option<u8>,
    /// Buttons after that press, held back in order.
    after: Vec<Late>,
    /// From when on a press among `after` calls the drag off
    /// ([`CLICK_WAIT`]).
    click: Instant,
    /// What the processors had done as it came to begin.
    cpu: Option<Cpu>,
    /// See [`DragSink::calling_off`].
    calling_off: CallingOff,
    /// The cursor left after the drop.
    left: bool,
    until: Instant,
}

impl Beginning {
    /// `click` when a press waits among the buttons after the drag's own.
    fn clicked(&self) -> Option<Instant> {
        self.after.iter().any(|l| l.down).then_some(self.click)
    }
}

/// What the buttons after a drag wait for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// The drag that dropped to be over ([`DragSink::ending`]).
    Dropped,
    /// The drag called off to refuse its drop ([`DragSink::cancelling`]): a
    /// button-up before would drop.
    CalledOff,
    /// The drag called off while it begins to be ended by its [`Beginner`]:
    /// the sink's window may take the buttons. What else lets a button go
    /// does not wait for it, as no press made since starts it
    /// ([`DragSink::watch`]).
    Beginning,
    /// This system's own drag, which crossed to another screen, to be
    /// declined ([`Holder::hold`]): a button-up before would drop it here.
    Crossed,
    /// This system's own drag, maybe, let go as it came to a border, to be
    /// seen there and to cross ([`Holder::thrown`]).
    Thrown,
}

/// A drag that is done with, but for what is [`Held`] back for it.
struct Ending {
    /// What is waited for, by number: over once all of it is.
    waits: Vec<u64>,
    why: Held,
    /// Buttons after the drop, held back in order.
    after: Vec<Late>,
    /// The cursor left after them.
    left: bool,
    /// The press of a refused drag is forgotten once they are in.
    forget: bool,
    /// The core's leases on the drags called off, kept until they are in.
    leases: Vec<Arc<Lease>>,
    since: Instant,
    until: Instant,
}

/// What a [`Drag`] needs to know of an input command on its way in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// The cursor came onto this screen.
    Enter,
    Button {
        button: u8,
        down: bool,
    },
    /// A key, by evdev code.
    Key {
        code: u32,
        down: bool,
    },
    /// The cursor left this screen.
    Leave,
    /// The input goes to this client's other connection.
    Passed,
    /// The connection to the server ended.
    Disconnected,
    /// Anything else (motion, wheel): passed on.
    Other,
}

/// An input command on its way to the injector, which a [`Drag`] passes on
/// or holds back.
pub trait Command: Copy {
    fn input(&self) -> Input;

    /// This command, of a mouse button, for `button` instead.
    fn with_button(self, button: u8) -> Self;
}

impl Command for Input {
    fn input(&self) -> Input {
        *self
    }

    fn with_button(self, button: u8) -> Input {
        match self {
            Input::Button { down, .. } => Input::Button { button, down },
            other => other,
        }
    }
}

/// What a [`Drag`] needs of the program it runs in.
pub trait Host: Send {
    /// Puts a mouse button in on this system: the presses and button-ups
    /// the drag held back.
    fn button(&self, button: u8, down: bool);

    /// Whether the press just put in with [`Host::button`] got through: not
    /// one that Windows keeps from a window run as administrator. True by
    /// default.
    fn got_through(&self) -> bool {
        true
    }

    /// Where the button on its way in was made; `None` when not known.
    fn place(&self) -> Option<Spot> {
        None
    }

    /// [`Host::button`] for one held back while a drag began, made at `at`
    /// ([`Host::place`] of then): the cursor may have moved on since. As
    /// `button` by default.
    fn late_button(&self, button: u8, down: bool, at: Option<Spot>) {
        let _ = at;
        self.button(button, down);
    }

    /// The buttons held back are all in: the cursor goes back to where it
    /// is by now.
    fn late_over(&self) {}

    /// Whether a drop made before the cursor left may still go in after
    /// that, where it was made ([`Host::late_button`]): the leaving waits for
    /// it then. False by default: the drag is called off.
    fn leaves_after_drop(&self) -> bool {
        false
    }

    /// The cursor left this screen, held back behind the button-up of a drag
    /// that crossed ([`Holder::hold`]).
    fn leave(&self) {}

    /// Given once, as the drag core starts: holds buttons back for a drag of
    /// this system's own that crosses. Does nothing by default.
    fn holder(&self, holder: Holder) {
        let _ = holder;
    }

    /// Writes a log line with the program's prefix.
    fn log(&self, args: fmt::Arguments<'_>);

    /// A lease on copy `id`: the drag of it is the sink's own until every
    /// lease on it is let go. The core holds one from the copy's `DragFiles`
    /// until it is done with the drag, and hands one to the sink
    /// ([`DragSink::keep`]) once its drag began. None by default.
    fn lease(&self, id: u64) -> Lease {
        let _ = id;
        Lease::default()
    }

    /// [`Host::lease`] for the core's own lease, asked for once for each
    /// `DragFiles`: when it is let go of, that drag is over, with the
    /// buttons it put in let go of or on their way in.
    fn drag_lease(&self, id: u64) -> Lease {
        self.lease(id)
    }
}

/// The drag going on.
#[derive(Clone)]
struct Active {
    id: u64,
    /// The sink's `begin` went through (else it waits for the press).
    begun: bool,
    /// The copy is in and checked.
    done: bool,
    /// The button whose up is held back, and until when (moved on by every
    /// part of the copy that comes).
    held: Option<(u8, Instant)>,
    /// The copy of a drag begun with `begin_streamed`: it drops at once.
    feed: Option<Arc<Feed>>,
    /// Its button-down went in after `begin` (see [`DragSink::pressed`]).
    pressed: bool,
    /// The core's lease on the copy, let go of with the drag.
    _lease: Arc<Lease>,
}

/// A drag on a sink that streams, waiting for what its copy holds.
struct Sizing {
    paths: Vec<PathBuf>,
    dir: PathBuf,
    /// Its press, held back until it begins.
    press: Option<u8>,
    /// Buttons after that press, held back in order (the button-up of a
    /// drop let go of before the drag began, say): they go in as they came
    /// once it began.
    after: Vec<Late>,
    until: Instant,
}

/// Why a drag is called off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// Here (Escape, the cursor left, the copy failed, timeout): the server
    /// is told.
    Here,
    /// By the server, or the connection ended: nobody is told.
    Quiet,
}

/// Whether the user is told that a drag was called off (see
/// [`clip::files::report`]). A drag the user ends (Escape, moving away) is
/// not told unless its drop was waiting for the files; one whose files did
/// not come is told by the file copy itself.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Tell {
    /// When the drop was waiting for the files.
    Held(Reason),
    Always(Reason),
    Never,
}

impl Tell {
    /// What to tell, if anything, for a drag whose drop was waiting when
    /// `held`.
    fn reason(self, held: bool) -> Option<Reason> {
        match self {
            Tell::Always(r) => Some(r),
            Tell::Held(r) if held => Some(r),
            Tell::Held(_) | Tell::Never => None,
        }
    }
}

/// A drag refused before its press went in: that press and its button-up
/// do not go in either, or they would click what is under the cursor (an
/// icon of the dock the drag could not begin over, say).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// Its press is still to come, until then.
    Press(Instant),
    /// Its press was held back: the button-up of that button.
    Up(u8),
}

/// Where a [`Drag`] sends its messages to the server; shared with what
/// tells how the drops of its copies ended, on the sink's threads.
type Reply = Arc<Mutex<Box<dyn Fn(Msg) + Send>>>;

/// The drag state of one connection; see the module comment.
pub struct Drag {
    sink: SharedSink,
    host: Box<dyn Host>,
    /// To the server.
    reply: Reply,
    active: Option<Active>,
    /// The paths of an active drag that waits for its press to begin, and
    /// its feed when it drops at once.
    waiting: Option<(Vec<PathBuf>, Option<Arc<Feed>>)>,
    /// The active drag waits for what its copy holds.
    sizing: Option<Sizing>,
    /// Begins the drags apart from the threads that call in here, if set.
    apart: Option<Beginner>,
    /// What the processors have done so far.
    cpu: fn() -> Option<Cpu>,
    /// The active drag begins there right now.
    beginning: Option<Beginning>,
    /// The active drag, when it began before its press came: the buttons
    /// after that wait for it all the same.
    unpressed: Option<Beginning>,
    /// The drag dropped last is not over yet: the buttons after it wait.
    ending: Option<Ending>,
    /// How many waits there were ([`Ending::waits`]).
    waits: u64,
    /// Itself among its threads, for that to call back.
    back: Weak<Shared>,
    /// A button held back while it began goes in now, made there.
    late: Option<Option<Spot>>,
    /// What copies coming in hold, newest last, until a drag takes one or
    /// it ends: that may come before `DragFiles`.
    heard: VecDeque<(u64, Arc<[Entry]>)>,
    /// Copies dropped before they were in, still coming. Each stays until
    /// its copy ends (the file copy tells every copy coming in how it
    /// ended) or the connection does: as many as come in at once, which the
    /// file copy bounds. The sender sends a few at once and the others when
    /// a slot is free; their drops wait meanwhile.
    flowing: VecDeque<Arc<Feed>>,
    /// Until when a button-down counts as following an Enter right away.
    after_enter: Option<Instant>,
    /// A button-down that followed an Enter, held until `DragFiles` comes
    /// or the time passes, then injected.
    press: Option<(u8, Instant)>,
    /// Copies that ended before their `DragFiles` came, newest last: the
    /// file channel is a connection of its own.
    early: VecDeque<(u64, bool)>,
    /// What a drag refused before its press went in holds back.
    refused: Option<Refused>,
    /// The button whose press went in as the left one, for a drag of a sink
    /// that drags with that alone ([`DragSink::left_only`]): its button-up
    /// goes in as the left one's, however the drag ended.
    as_left: Option<u8>,
    /// The left button itself went down meanwhile, which stayed out: its
    /// button-up does too.
    left_out: bool,
    /// What became of the copies of the drags that came, to remove them.
    copies: Arc<Mutex<Copies>>,
}

impl Drag {
    pub fn new(
        sink: SharedSink,
        host: impl Host + 'static,
        reply: Box<dyn Fn(Msg) + Send>,
    ) -> Drag {
        let reply: Reply = Arc::new(Mutex::new(reply));
        Drag {
            sink,
            host: Box::new(host),
            reply: reply.clone(),
            active: None,
            waiting: None,
            sizing: None,
            apart: None,
            beginning: None,
            unpressed: None,
            ending: None,
            waits: 0,
            back: Weak::new(),
            late: None,
            heard: VecDeque::new(),
            flowing: VecDeque::new(),
            after_enter: None,
            press: None,
            early: VecDeque::new(),
            refused: None,
            as_left: None,
            left_out: false,
            cpu: cpu::now,
            copies: Arc::new(Mutex::new(Copies {
                copies: VecDeque::new(),
                remove: Arc::new(|_, dir| remove_later(dir)),
                notices: notices(),
                reply,
            })),
        }
    }

    /// Removes the copies of its drags with `remove` (see the module
    /// comment) instead of [`remove_later`] alone.
    pub fn removing(self, remove: Remove) -> Drag {
        lock(&self.copies).remove = remove;
        self
    }

    /// Has `beginner`, of the same sink, begin the drags on its thread (see
    /// the module comment), once this runs in a [`DragCtl`].
    pub fn apart(mut self, beginner: &Beginner) -> Drag {
        self.apart = Some(beginner.clone());
        self
    }

    fn streams(&self) -> bool {
        match &self.apart {
            Some(b) => b.streams,
            None => lock(&self.sink).streams(),
        }
    }

    fn press_after_begin(&self) -> bool {
        match &self.apart {
            Some(b) => b.press_after,
            None => lock(&self.sink).press_after_begin(),
        }
    }

    fn left_only(&self) -> bool {
        match &self.apart {
            Some(b) => b.left_only,
            None => lock(&self.sink).left_only(),
        }
    }

    fn copy(&self, id: u64, f: impl FnOnce(&mut Leftover)) {
        lock(&self.copies).with(id, f);
    }

    fn reply(&self, m: Msg) {
        (lock(&self.reply))(m);
    }

    fn over(&self, id: u64, over: Over) {
        lock(&self.copies).over(id, over);
    }

    #[cfg(test)]
    pub fn active(&self) -> bool {
        self.active.is_some()
    }

    /// Whether commands have to come through [`Drag::cmd`]; otherwise only
    /// an Enter does.
    pub fn busy(&self) -> bool {
        self.active.is_some()
            || self.press.is_some()
            || self.after_enter.is_some()
            || self.refused.is_some()
            || self.ending.is_some()
            || self.as_left.is_some()
            || self.left_out
    }

    fn button(&mut self, button: u8, down: bool) {
        if let Some(button) = self.put_as(button, down) {
            self.put_in(button, down);
        }
    }

    fn put_in(&self, button: u8, down: bool) {
        match self.late {
            Some(at) => self.host.late_button(button, down, at),
            None => self.host.button(button, down),
        }
    }

    /// The press of the active drag, `button`, is about to go in: as the
    /// left one where the sink drags with that alone.
    fn drag_press(&mut self, button: u8) {
        if self.as_left.is_some_and(|b| b != button) {
            // The button-up of a drag before was missed.
            self.left_up();
        }
        if button != BUTTON_LEFT && self.left_only() {
            self.host.log(format_args!(
                "button {button} of the drag goes in as the left one, which drags here"
            ));
            self.as_left = Some(button);
        }
    }

    /// The button that `button`, on its way in, goes in as; `None`: it stays
    /// out. While the button of a drag is in as the left one, the left one
    /// itself stays out: let go of, it would drop.
    fn put_as(&mut self, button: u8, down: bool) -> Option<u8> {
        if self.as_left == Some(button) {
            if down && self.active.is_none() {
                // Pressed anew, for no drag: its button-up was missed.
                self.left_up();
                return Some(button);
            }
            if !down {
                self.as_left = None;
            }
            return Some(BUTTON_LEFT);
        }
        if button != BUTTON_LEFT {
            return Some(button);
        }
        if self.as_left.is_some() {
            self.left_out = down;
            return None;
        }
        // Down since before the drag's button went up.
        let out = std::mem::take(&mut self.left_out) && !down;
        (!out).then_some(button)
    }

    /// Lets go of the left button, if the button of a drag is in as it.
    fn left_up(&mut self) {
        if self.as_left.take().is_some() {
            self.put_in(BUTTON_LEFT, false);
        }
    }

    /// Where the button on its way in was made.
    fn place(&self) -> Option<Spot> {
        self.late.unwrap_or_else(|| self.host.place())
    }

    /// Injects the held button-down, if any.
    fn let_press_go(&mut self) {
        if let Some((button, _)) = self.press.take() {
            self.button(button, true);
        }
    }

    /// The drag was refused before `press` went in (`None`: before it
    /// came): neither it nor its button-up goes in.
    fn refuse_press(&mut self, press: Option<u8>, now: Instant) {
        self.refused = Some(match press {
            Some(button) => Refused::Up(button),
            None => Refused::Press(now + PRESS_WAIT),
        });
    }

    /// Forgets the press of a refused drag; once the buttons held back are
    /// in when there are any, as its button-up may be among them.
    fn forget_refused(&mut self) {
        match &mut self.ending {
            Some(e) if !e.after.is_empty() => e.forget = true,
            _ => self.refused = None,
        }
    }

    /// Starts the sink's drag of the active one, dropping at once when
    /// `feed`: `Err` calls it off.
    fn begin(&mut self, paths: Vec<PathBuf>, feed: Option<Arc<Feed>>) -> Result<(), String> {
        let streamed = feed
            .as_ref()
            .map(|f| lock(&self.sink).begin_streamed(paths.clone(), f.clone()));
        let (r, feed) = match (streamed, feed) {
            (Some(Ok(())), feed) => (Ok(()), feed),
            (Some(Err(e)), Some(f)) => {
                self.log_not_streamed(f.id(), &e);
                (lock(&self.sink).begin(paths), None)
            }
            _ => (lock(&self.sink).begin(paths), None),
        };
        if let (Ok(()), Some(id)) = (&r, self.active.as_ref().map(|a| a.id)) {
            lock(&self.sink).landing(Landing {
                id,
                copies: Some(Arc::downgrade(&self.copies)),
                told: None,
            });
            lock(&self.sink).keep(self.host.lease(id));
        }
        self.began(r, feed)
    }

    fn log_not_streamed(&self, id: u64, why: &str) {
        self.host.log(format_args!(
            "drag of copy {id:016x} cannot drop before its files are in: {why}; its drop waits for them"
        ));
    }

    /// The sink's `begin` of the active drag returned `r`, which this hands
    /// on; it drops at once when `feed`.
    fn began(&mut self, r: Result<(), String>, feed: Option<Arc<Feed>>) -> Result<(), String> {
        match (&r, self.active.as_mut()) {
            (Ok(()), Some(a)) => {
                a.begun = true;
                let id = a.id;
                if feed.is_some() {
                    lock(&self.copies).with(id, |c| c.streamed = true);
                }
                match feed {
                    Some(f) => {
                        let size = clip::files::notice::size_text(f.total());
                        a.feed = Some(f);
                        self.host.log(format_args!(
                            "drag of copy {id:016x} started; {size}: it drops as soon as the button goes up"
                        ));
                    }
                    None => self
                        .host
                        .log(format_args!("drag of copy {id:016x} started")),
                }
            }
            (Err(e), Some(a)) => {
                let id = a.id;
                self.host
                    .log(format_args!("drag of copy {id:016x} refused: {e}"));
                self.active = None;
                self.over(id, Over::CalledOff);
                self.reply(Msg::DragCancel { transfer_id: id });
            }
            _ => {}
        }
        r
    }

    /// Has `beginner` begin the active drag, with its `press` to go in
    /// after, or gone in before when `pressed`; [`Drag::begun`] is told.
    fn begin_apart(
        &mut self,
        beginner: &Beginner,
        paths: Vec<PathBuf>,
        press: Option<u8>,
        pressed: bool,
        feed: Option<Arc<Feed>>,
    ) {
        let Some(a) = self.active.as_mut() else {
            return;
        };
        // Told how the copy goes from now on.
        a.feed = feed.clone();
        self.unpressed = None;
        let stage = Arc::new(Mutex::new(Stage::Going));
        let off = Arc::new(AtomicBool::new(false));
        let calling_off = CallingOff::default();
        let begin = Begin {
            id: a.id,
            stage: stage.clone(),
            off: off.clone(),
            calling_off: calling_off.clone(),
            paths,
            feed,
            copies: Arc::downgrade(&self.copies),
            lease: self.host.lease(a.id),
            back: self.back.clone(),
        };
        self.beginning = Some(Beginning {
            stage: stage.clone(),
            off,
            pressed,
            press,
            after: Vec::new(),
            click: Instant::now() + CLICK_WAIT,
            cpu: (self.cpu)(),
            calling_off,
            left: false,
            until: Instant::now() + BEGIN_WAIT,
        });
        if beginner.todo.send(Todo::Begin(begin)).is_err() {
            let r = Err("the thread that begins drags is gone".into());
            self.begun(
                &stage,
                Began {
                    r,
                    not_streamed: None,
                },
            );
        }
    }

    /// The `begin` of `stage` returned, before its drag was called off: the
    /// press goes in, and the buttons that came since.
    fn begun(&mut self, stage: &Arc<Mutex<Stage>>, began: Began) {
        let theirs = |b: &mut Beginning| Arc::ptr_eq(&b.stage, stage);
        let Some(mut b) = self.beginning.take_if(theirs) else {
            return;
        };
        let Some(a) = self.active.as_mut() else {
            return;
        };
        let (id, mut feed) = (a.id, a.feed.take());
        if let Some(e) = began.not_streamed {
            self.log_not_streamed(id, &e);
            feed = None;
        }
        let ok = self.began(began.r, feed).is_ok();
        if ok && let Some(button) = b.press {
            self.drag_press(button);
            self.button(button, true);
            if !self.host.got_through() {
                self.beginning = Some(b);
                self.blocked();
                return;
            }
            self.pressed(button);
            if self.waits_to_follow(stage) {
                (b.pressed, b.press) = (true, None);
                self.beginning = Some(b);
                return;
            }
        } else if !ok && !b.pressed {
            self.refuse_press(b.press, Instant::now());
        } else if ok && !b.pressed {
            self.unpressed = Some(b);
            return;
        }
        self.put_late(b.after, Instant::now());
        self.leave_after(b.left);
    }

    /// The press of the active drag goes in, after it began: the buttons
    /// that come now wait for it to follow the mouse.
    fn pressed_late(&mut self, now: Instant) {
        let Some(mut b) = self.unpressed.take() else {
            return;
        };
        if self.waits_to_follow(&b.stage) {
            b.pressed = true;
            b.click = now + CLICK_WAIT;
            b.cpu = (self.cpu)();
            b.until = now + BEGIN_WAIT;
            self.beginning = Some(b);
        }
    }

    /// Whether the buttons after the press of the drag of `stage`, just put
    /// in, are to wait for [`Drag::follows`].
    fn waits_to_follow(&self, stage: &Arc<Mutex<Stage>>) -> bool {
        let Some(beginner) = &self.apart else {
            return false;
        };
        let Some(follows) = lock(&self.sink).starting() else {
            return false;
        };
        let start = Start {
            stage: stage.clone(),
            follows,
            back: self.back.clone(),
        };
        beginner.todo.send(Todo::Start(start)).is_ok()
    }

    /// The drag of `stage` follows the mouse, or is over already: the
    /// buttons that came since its press go in.
    fn follows(&mut self, stage: &Arc<Mutex<Stage>>) {
        let theirs = |b: &mut Beginning| Arc::ptr_eq(&b.stage, stage);
        if let Some(b) = self.beginning.take_if(theirs) {
            self.put_late(b.after, Instant::now());
            self.leave_after(b.left);
        }
    }

    /// The cursor `left` after buttons that just went in: it leaves now, or
    /// with those held back still.
    fn leave_after(&mut self, left: bool) {
        if !left {
            return;
        }
        if let Some(e) = &mut self.ending {
            e.left = true;
        } else if self.cmd(Input::Leave, Instant::now()).is_some() {
            self.host.leave();
        }
    }

    /// Whether buttons are held back now, for whatever comes after them to
    /// wait as well.
    fn holds_back(&self) -> bool {
        self.beginning.is_some() || self.ending.is_some() || self.sizing.is_some()
    }

    /// Takes the buttons `after`, held back while a drag began, through
    /// [`Drag::cmd`], each made where it was. While others are held back for
    /// a drag that is done with, these, made before them, wait ahead of them.
    fn put_late(&mut self, after: Vec<Late>, now: Instant) {
        if after.is_empty() {
            return;
        }
        if let Some(e) = &mut self.ending {
            e.after.splice(0..0, after);
            return;
        }
        for Late { button, down, at } in after {
            self.late = Some(at);
            if let Some(Input::Button { button, down }) =
                self.take(Input::Button { button, down }, now)
            {
                self.button(button, down);
            }
        }
        self.late = None;
        self.host.late_over();
    }

    /// The button-up of a drop just went in: the buttons after it are held
    /// back until the sink's drag is over, when it tells.
    fn drop_ends(&mut self) {
        let Some(beginner) = &self.apart else {
            return;
        };
        let Some(over) = lock(&self.sink).ending() else {
            return;
        };
        let todo = beginner.todo.clone();
        self.hold_back(&todo, over, END_WAIT, Held::Dropped);
    }

    /// Holds the buttons back until `over` tells, for up to `wait`.
    fn hold_back(&mut self, todo: &Sender<Todo>, over: Receiver<()>, wait: Duration, why: Held) {
        let until = Instant::now() + wait;
        let end = End {
            wait: self.waits + 1,
            over,
            until,
            back: self.back.clone(),
        };
        // With nobody to hear it, one that could drop waits its time out.
        if todo.send(Todo::End(end)).is_ok() || why != Held::Dropped {
            self.hold_until(until, why);
        }
    }

    /// Holds the buttons back until [`Drag::ended`] is told of the wait this
    /// returns, or `until`; with those held back already, until both are
    /// over.
    fn hold_until(&mut self, until: Instant, why: Held) -> u64 {
        self.waits += 1;
        match &mut self.ending {
            Some(e) => {
                e.waits.push(self.waits);
                e.until = e.until.max(until);
                if matches!(e.why, Held::Dropped | Held::Beginning | Held::Thrown) {
                    e.why = why;
                }
            }
            None => {
                self.ending = Some(Ending {
                    waits: vec![self.waits],
                    why,
                    after: Vec::new(),
                    left: false,
                    forget: false,
                    leases: Vec::new(),
                    since: Instant::now(),
                    until,
                });
            }
        }
        self.waits
    }

    /// The drag called off as it began has begun, and is to refuse its
    /// drop: `wait` goes on for that, no longer than it was to, or when it
    /// is over a new one, `until` then. Returns which.
    fn hold_begun(&mut self, wait: u64, until: Instant) -> u64 {
        match &mut self.ending {
            Some(e) if e.waits.contains(&wait) => {
                if e.why == Held::Beginning {
                    e.why = Held::CalledOff;
                }
                wait
            }
            _ => self.hold_until(until, Held::CalledOff),
        }
    }

    /// How long a drag that a button-up could still drop may take to refuse
    /// it; `None` when there is none, or when that is not to be waited for: on a
    /// Mac one that crossed may be long in coming ([`DECLINE_WAIT`]), and the
    /// cursor that comes back is not to wait for it, nor is its button to stay
    /// down with the connection gone.
    fn refusing(&self, now: Instant) -> Option<Duration> {
        let refuses = |e: &&Ending| match e.why {
            Held::Dropped | Held::Beginning | Held::Thrown => false,
            Held::Crossed => !cfg!(target_os = "macos"),
            _ => true,
        };
        let e = self.ending.as_ref().filter(refuses)?;
        Some(e.until.saturating_duration_since(now))
    }

    /// See [`Holder::hold`]: `declined` again when nothing waits for it here.
    fn crossed(&mut self, declined: Receiver<()>) -> Option<Receiver<()>> {
        let Some(beginner) = &self.apart else {
            return Some(declined);
        };
        let todo = beginner.todo.clone();
        // The button-up of the one thrown over waits on.
        if self.ending.as_ref().is_none_or(|e| e.why != Held::Thrown) {
            self.end_over();
        }
        self.hold_back(&todo, declined, DECLINE_WAIT, Held::Crossed);
        None
    }

    /// See [`Holder::thrown`]. Not while others are held back.
    fn thrown(&mut self, over: Receiver<()>, wait: Duration) {
        if let Some(beginner) = self.apart.as_ref().filter(|_| !self.holds_back()) {
            let todo = beginner.todo.clone();
            self.hold_back(&todo, over, wait, Held::Thrown);
        }
    }

    /// The cursor left: true when that waits, with the button-up before it,
    /// for the drag that crossed to be declined, or for the one dropped to
    /// begin ([`Host::leaves_after_drop`]).
    fn leaves_later(&mut self) -> bool {
        let after_drop = self.host.leaves_after_drop();
        if let Some(e) = &mut self.ending {
            let crossed = matches!(e.why, Held::Crossed | Held::Thrown);
            e.left |= crossed;
            return crossed;
        }
        let dropped = |b: &&mut Beginning| after_drop && b.after.first().is_some_and(|l| !l.down);
        let b = self.beginning.as_mut().filter(dropped);
        b.map(|b| b.left = true).is_some()
    }

    /// The button-up `cmd` of `button` came as its drag was called off: it
    /// goes on once that refuses its drop.
    fn up_called_off<C: Command>(&mut self, cmd: C, button: u8) -> Option<C> {
        let at = self.place();
        let Some(e) = &mut self.ending else {
            return Some(cmd);
        };
        e.after.push(Late {
            button,
            down: false,
            at,
        });
        None
    }

    /// What `wait` is for is over, or was waited for long enough.
    fn ended(&mut self, wait: u64) {
        let Some(e) = &mut self.ending else {
            return;
        };
        let before = e.waits.len();
        e.waits.retain(|&w| w != wait);
        if e.waits.is_empty() && before > 0 {
            self.end_over();
        }
    }

    /// Puts the buttons in that waited for the last drag to end.
    fn end_over(&mut self) {
        let Some(e) = self.ending.take() else {
            return;
        };
        let (n, ms) = (e.after.len(), e.since.elapsed().as_millis());
        match e.why {
            Held::Dropped if n > 0 => self.host.log(format_args!(
                "{n} button event(s) right after a drop waited for its drag to end, {ms} ms after the drop"
            )),
            Held::CalledOff | Held::Beginning if n > 0 => self.host.log(format_args!(
                "{n} button event(s) waited {ms} ms for the drag called off to refuse its drop"
            )),
            Held::Crossed if e.since.elapsed() >= DECLINE_WAIT => self.host.log(format_args!(
                "file drag: the drop target did not decline the drag in time"
            )),
            _ => {}
        }
        self.put_late(e.after, Instant::now());
        if e.forget {
            self.refused = None;
        }
        self.leave_after(e.left);
        drop(e.leases);
    }

    /// Puts the buttons in that wait for a drag still beginning to end, for
    /// what lets buttons go to come after them. Those that follow wait on.
    fn put_begun(&mut self) {
        let Some(mut e) = self.ending.take_if(|e| e.why == Held::Beginning) else {
            return;
        };
        self.put_late(std::mem::take(&mut e.after), Instant::now());
        self.ending = Some(e);
    }

    /// Begins the active drag with its press, if it came, before or after
    /// the sink's `begin` as [`DragSink::press_after_begin`] says.
    fn start(&mut self, paths: Vec<PathBuf>, press: Option<u8>, feed: Option<Arc<Feed>>) {
        let after = self.press_after_begin();
        if let Some(beginner) = self.apart.clone()
            && (after || press.is_some())
        {
            if let (Some(button), false) = (press, after) {
                self.drag_press(button);
                self.button(button, true);
            }
            let held = press.filter(|_| after);
            self.begin_apart(&beginner, paths, held, !after, feed);
            return;
        }
        match (press, after) {
            (Some(button), true) => {
                if self.begin(paths, feed).is_ok() {
                    self.drag_press(button);
                    self.button(button, true);
                    self.pressed(button);
                } else {
                    self.refuse_press(Some(button), Instant::now());
                }
            }
            (Some(button), false) => {
                self.drag_press(button);
                self.button(button, true);
                let _ = self.begin(paths, feed);
            }
            (None, true) => {
                if self.begin(paths, feed).is_err() {
                    self.refuse_press(None, Instant::now());
                }
            }
            (None, false) => self.waiting = Some((paths, feed)),
        }
    }

    /// Tells the sink of the active drag, begun, which button went down
    /// for it after `begin`; once.
    fn pressed(&mut self, button: u8) {
        let Some(a) = self.active.as_mut().filter(|a| a.begun && !a.pressed) else {
            return;
        };
        a.pressed = true;
        if self.press_after_begin() {
            lock(&self.sink).pressed(button);
        }
    }

    /// Begins the drag that waited for what its copy holds: dropping at
    /// once with `entries`, as one whose drop waits without. The buttons it
    /// held back go through [`Drag::cmd`] after, in order.
    fn listed(&mut self, entries: Option<Arc<[Entry]>>, now: Instant) {
        let Some(s) = self.sizing.take() else {
            return;
        };
        let Some(id) = self.active.as_ref().map(|a| a.id) else {
            return;
        };
        let feed = entries.map(|e| Feed::new(id, s.dir.clone(), e));
        self.start(s.paths, s.press, feed);
        self.put_late(s.after, now);
    }

    /// `Msg::DragFiles`: copy `id` of `names` is on its way into `dir`
    /// (`None`: file copy is off here). The drag's button-down comes next,
    /// or came right before; it is injected before or after the sink's
    /// `begin` as [`DragSink::press_after_begin`] says.
    pub fn files(&mut self, id: u64, names: &[String], dir: Option<&Path>) {
        self.files_at(id, names, dir, Instant::now());
    }

    fn files_at(&mut self, id: u64, names: &[String], dir: Option<&Path>, now: Instant) {
        self.end_over();
        // Let go of at once when the drag is refused.
        let lease = Arc::new(self.host.drag_lease(id));
        self.make_way();
        self.after_enter = None;
        self.refused = None;
        if let Some(d) = dir {
            let is_in = self.early.iter().any(|&(e, ok)| e == id && ok);
            let mut c = lock(&self.copies);
            c.came(id, d);
            c.with(id, |c| c.is_in = is_in);
        }
        let paths = match dir {
            Some(d) => paths_in(d, names).map(|p| (p, d)),
            None => Err("file copy is off".into()),
        };
        let (paths, dir) = match paths {
            Ok(p) => p,
            Err(e) => {
                self.host
                    .log(format_args!("drag of copy {id:016x} refused: {e}"));
                let press = self.press.take().map(|(b, _)| b);
                self.refuse_press(press, now);
                self.over(id, Over::CalledOff);
                self.reply(Msg::DragCancel { transfer_id: id });
                return;
            }
        };
        self.active = Some(Active {
            id,
            begun: false,
            done: false,
            held: None,
            feed: None,
            pressed: false,
            _lease: lease,
        });
        let press = self.press.take().map(|(b, _)| b);
        if self.streams() {
            match self.heard.iter().position(|(h, _)| *h == id) {
                Some(i) => {
                    let (_, entries) = self.heard.remove(i).expect("found above");
                    let feed = Feed::new(id, dir.to_path_buf(), entries);
                    self.start(paths, press, Some(feed));
                }
                None => {
                    self.sizing = Some(Sizing {
                        paths,
                        dir: dir.to_path_buf(),
                        press,
                        after: Vec::new(),
                        until: now + ENTRIES_WAIT,
                    });
                }
            }
        } else {
            self.start(paths, press, None);
        }
        if self.active.is_none() {
            return;
        }
        if let Some(i) = self.early.iter().position(|(e, _)| *e == id) {
            let (_, ok) = self.early.remove(i).expect("found above");
            self.copied(id, ok, now);
        }
    }

    /// `Msg::DragCancel` from the server.
    pub fn server_cancel(&mut self, id: u64) {
        if self.active.as_ref().is_some_and(|a| a.id == id) {
            self.call_off(Why::Quiet, "called off by the server");
        }
    }

    /// The press of the drag did not get through ([`Host::got_through`]): it
    /// is called off, and the user told.
    fn blocked(&mut self) {
        lock(&self.sink).blocked();
        let tell = Tell::Always(Reason::AdminInFront);
        self.call_off_as(Why::Here, &Reason::AdminInFront.to_string(), tell);
    }

    /// The drag of copy `id` goes on somewhere else (the server carried it
    /// on to a client with the cursor): called off here without telling
    /// anyone, and its copy is no longer this core's, neither to tell of
    /// nor to call off nor to remove.
    pub fn hand_on(&mut self, id: u64) {
        lock(&self.copies).copies.retain(|c| c.id != id);
        self.heard.retain(|(h, _)| *h != id);
        self.early.retain(|(e, _)| *e != id);
        if self.active.as_ref().is_some_and(|a| a.id == id) {
            self.call_off_as(Why::Quiet, "carried on to a client", Tell::Never);
        }
    }

    /// A command from the server on its way to the injector: returns it, or
    /// what is to go in for it, when it goes on now, `None` when the drag
    /// holds it back or injected it itself.
    pub fn cmd<C: Command>(&mut self, cmd: C, now: Instant) -> Option<C> {
        let cmd = self.take(cmd, now)?;
        match cmd.input() {
            Input::Button { button, down } => {
                let put = self.put_as(button, down)?;
                Some(if put == button {
                    cmd
                } else {
                    cmd.with_button(put)
                })
            }
            // Nothing of before is down any more.
            Input::Enter => {
                self.left_up();
                self.left_out = false;
                Some(cmd)
            }
            _ => Some(cmd),
        }
    }

    /// The button that `button` is down as here, for one who lets go of it
    /// now without [`Drag::cmd`].
    fn let_go(&mut self, button: u8) -> u8 {
        match self.as_left.take_if(|b| *b == button) {
            Some(_) => BUTTON_LEFT,
            None => button,
        }
    }

    /// [`Drag::cmd`], the button as the server says it.
    fn take<C: Command>(&mut self, cmd: C, now: Instant) -> Option<C> {
        // Whatever comes after a held press goes after it.
        self.let_press_go();
        let after_enter = self.after_enter.take().filter(|t| now < *t);
        let input = cmd.input();
        match input {
            Input::Button { button, down } if self.ending.is_some() => {
                let at = self.place();
                let e = self.ending.as_mut().expect("checked above");
                // Made after the cursor left, it is not for this screen.
                if !e.left {
                    e.after.push(Late { button, down, at });
                }
                // `DragFiles` may be behind this press still.
                self.after_enter = after_enter.filter(|_| down);
                return None;
            }
            Input::Enter | Input::Leave | Input::Passed | Input::Disconnected => self.end_over(),
            // The left one itself, while a drag's button is in as it: let
            // go of, it would drop. Not the press a new drag waits for.
            Input::Button {
                button: BUTTON_LEFT,
                down,
            } if self.as_left.is_some() && self.active.as_ref().is_none_or(|a| a.pressed) => {
                self.left_out = down;
                return None;
            }
            _ => {}
        }
        if let Input::Enter = input {
            if self.active.is_some() {
                self.call_off(Why::Here, "the cursor entered again");
                self.put_begun();
            }
            self.after_enter = Some(now + PRESS_WAIT);
            self.forget_refused();
            return Some(cmd);
        }
        if let Some(r) = self.refused {
            match (r, input) {
                (Refused::Press(until), _) if now >= until => self.refused = None,
                (Refused::Press(_), Input::Button { button, down: true }) => {
                    self.host
                        .log(format_args!("the press of the refused drag does not go in"));
                    self.refused = Some(Refused::Up(button));
                    return None;
                }
                (
                    Refused::Up(b),
                    Input::Button {
                        button,
                        down: false,
                    },
                ) if button == b => {
                    self.host
                        .log(format_args!("nor does the button-up of the refused drag"));
                    self.refused = None;
                    return None;
                }
                // Pressed anew: its button-up was missed.
                (Refused::Up(b), Input::Button { button, down: true }) if button == b => {
                    self.refused = None;
                }
                (_, Input::Leave | Input::Passed | Input::Disconnected) => self.refused = None,
                _ => {}
            }
        }
        let Some(mut a) = self.active.clone() else {
            if let (Input::Button { button, down: true }, Some(until)) = (input, after_enter) {
                self.press = Some((button, until));
                return None;
            }
            return Some(cmd);
        };
        match input {
            Input::Button { button, down } if self.beginning.is_some() => {
                let at = self.place();
                let b = self.beginning.as_mut().expect("checked above");
                match (b.pressed || b.press.is_some(), down) {
                    (false, true) => b.press = Some(button),
                    // Made after the cursor left, it is not for this screen.
                    (true, _) if b.left => {}
                    (true, _) => {
                        b.after.push(Late { button, down, at });
                        self.click_ends(now);
                    }
                    (false, false) => {
                        // Its press never came: nothing to drop.
                        self.call_off(Why::Here, "the button went up before the drag began");
                        return self.up_called_off(cmd, button);
                    }
                }
                None
            }
            Input::Button { button, down } if self.sizing.is_some() => {
                let at = self.place();
                let s = self.sizing.as_mut().expect("checked above");
                match (s.press, down) {
                    (None, true) => s.press = Some(button),
                    (Some(_), _) => s.after.push(Late { button, down, at }),
                    (None, false) => {
                        // Its press never came: nothing to drop.
                        self.call_off(Why::Here, "the button went up before the drag began");
                        return Some(cmd);
                    }
                }
                None
            }
            Input::Button { button, down: true } if !a.begun => {
                match self.waiting.take() {
                    Some((paths, feed)) => self.start(paths, Some(button), feed),
                    None => self.button(button, true),
                }
                None
            }
            Input::Button { down: false, .. } if !a.begun => {
                // Its press never came: nothing to drop.
                self.call_off(Why::Here, "the button went up before the drag began");
                Some(cmd)
            }
            // The system still has it down for the drop that waits: its
            // button-up would drop files that are not in yet.
            Input::Button { button, .. } if a.held.is_some_and(|(b, _)| b == button) => None,
            Input::Button {
                button,
                down: false,
            } if a.held.is_none() => {
                if a.done {
                    self.drop_now(button, now);
                    return None;
                }
                if a.feed.is_some() {
                    self.drop_streamed(button);
                    return None;
                }
                if lock(&self.sink).taking() == Some(false) {
                    // Its press went in: the sink's cancel makes the
                    // button-up drop nothing.
                    self.call_off_as(
                        Why::Here,
                        "the button went up where nothing takes files",
                        Tell::Never,
                    );
                    return self.up_called_off(cmd, button);
                }
                self.host.log(format_args!(
                    "drop of copy {:016x} waits for the files",
                    a.id
                ));
                a.held = Some((button, now + HOLD_TIMEOUT));
                self.copy(a.id, |c| c.released = true);
                self.active = Some(a);
                None
            }
            Input::Button { button, down: true } if !a.pressed => {
                self.drag_press(button);
                self.pressed(button);
                self.pressed_late(now);
                Some(cmd)
            }
            Input::Key {
                code: KEY_ESC,
                down: true,
            } => {
                self.call_off(Why::Here, "Escape");
                Some(cmd)
            }
            Input::Leave => {
                self.call_off(Why::Here, "the cursor left");
                self.put_begun();
                self.forget_refused();
                Some(cmd)
            }
            // A drop still waiting for its files would land wherever the
            // cursor is by then. The server is told: it may still have them
            // sent.
            Input::Passed => {
                self.call_off(
                    Why::Here,
                    "the input went to this client's other connection",
                );
                self.put_begun();
                self.forget_refused();
                Some(cmd)
            }
            Input::Disconnected => {
                self.call_off_as(
                    Why::Quiet,
                    "disconnected",
                    Tell::Held(Reason::ConnectionLost),
                );
                self.put_begun();
                self.forget_refused();
                Some(cmd)
            }
            _ => Some(cmd),
        }
    }

    /// The file copy says how copy `id` goes, or how it ended. True when it
    /// is this drag's or one dropped before it was in (it is then not put on
    /// the clipboard, and a newer clipboard change leaves it).
    pub fn finished(&mut self, f: &Finished) -> bool {
        let (id, ok) = match f {
            Finished::Receiving { id, entries, .. } => {
                self.receiving(*id, entries, Instant::now());
                return self.ours(*id);
            }
            Finished::Received { id, .. } => (*id, true),
            Finished::ReceiveFailed { id, .. } => (*id, false),
            _ => return false,
        };
        // Before its drag may end in here (a drop that waited for it), as
        // one whose copy is in.
        if ok {
            self.copy(id, |c| c.is_in = true);
        }
        self.heard.retain(|(h, _)| *h != id);
        if let Some(i) = self.flowing.iter().position(|f| f.id() == id) {
            let feed = self.flowing.remove(i).expect("found above");
            match f {
                Finished::ReceiveFailed { why, .. } => {
                    self.host.log(format_args!(
                        "files of copy {id:016x}, dropped before they were in, did not come: {why}"
                    ));
                    feed.fail(why);
                }
                _ => {
                    self.host.log(format_args!(
                        "files of copy {id:016x} in: the drop reads them to the end"
                    ));
                    feed.done();
                }
            }
            return true;
        }
        if self.active.as_ref().is_some_and(|a| a.id == id) {
            if let Finished::ReceiveFailed { why, .. } = f {
                self.host
                    .log(format_args!("files of the drag of copy {id:016x}: {why}"));
            }
            self.copied(id, ok, Instant::now());
            return true;
        }
        if self.early.len() == EARLY_MAX {
            self.early.pop_front();
        }
        self.early.push_back((id, ok));
        false
    }

    /// Copy `id`, dropped before it was in, is not coming (`why`): its
    /// target stops reading it at once. False when no such drop waits for
    /// it.
    pub fn dropped_not_coming(&mut self, id: u64, why: &str) -> bool {
        let Some(i) = self.flowing.iter().position(|f| f.id() == id) else {
            return false;
        };
        let feed = self.flowing.remove(i).expect("found above");
        self.host.log(format_args!(
            "files of copy {id:016x}, dropped before they were in, did not come: {why}"
        ));
        feed.fail(why);
        true
    }

    /// Whether copy `id` is this drag's or one dropped before it was in.
    fn ours(&self, id: u64) -> bool {
        self.active.as_ref().is_some_and(|a| a.id == id)
            || self.flowing.iter().any(|f| f.id() == id)
    }

    /// Copy `id` of `entries` is coming in: a part of it came at `now`.
    pub fn receiving(&mut self, id: u64, entries: &Arc<[Entry]>, now: Instant) {
        if let Some(f) = self.flowing.iter().find(|f| f.id() == id) {
            f.progress();
            return;
        }
        let Some(a) = self.active.as_mut().filter(|a| a.id == id) else {
            if !self.heard.iter().any(|(h, _)| *h == id) {
                if self.heard.len() == EARLY_MAX {
                    self.heard.pop_front();
                }
                self.heard.push_back((id, entries.clone()));
            }
            return;
        };
        if let Some((button, _)) = a.held {
            a.held = Some((button, now + HOLD_TIMEOUT));
        }
        if let Some(f) = &a.feed {
            f.progress();
        }
        if self.sizing.is_some() {
            self.listed(Some(entries.clone()), now);
        }
    }

    /// When [`Drag::tick`] has something to do.
    pub fn deadline(&self) -> Option<Instant> {
        let held = self.active.as_ref().and_then(|a| a.held).map(|(_, t)| t);
        let press = self.press.map(|(_, t)| t);
        let sizing = self.sizing.as_ref().map(|s| s.until);
        let beginning = self
            .beginning
            .as_ref()
            .map(|b| b.clicked().map_or(b.until, |t| t.min(b.until)));
        let ending = self.ending.as_ref().map(|e| e.until);
        let copy = lock(&self.copies).next();
        [held, press, sizing, beginning, ending, copy]
            .into_iter()
            .flatten()
            .min()
    }

    /// Injects a held press whose `DragFiles` did not come, begins a drag
    /// whose entries did not come, calls the drag off when the drop heard
    /// nothing of its files for too long, and removes the copies dropped as
    /// paths whose time came.
    pub fn tick(&mut self, now: Instant) {
        lock(&self.copies).sweep(now);
        if self.press.is_some_and(|(_, t)| now >= t) {
            self.let_press_go();
        }
        if self.after_enter.is_some_and(|t| now >= t) {
            self.after_enter = None;
        }
        if self.ending.as_ref().is_some_and(|e| now >= e.until) {
            self.end_over();
        }
        if self.sizing.as_ref().is_some_and(|s| now >= s.until) {
            if let Some(a) = &self.active {
                self.host.log(format_args!(
                    "drag of copy {:016x}: what it holds did not come in {} s; its drop waits for the files",
                    a.id,
                    ENTRIES_WAIT.as_secs()
                ));
            }
            self.listed(None, now);
        }
        self.click_ends(now);
        if self.beginning.as_ref().is_some_and(|b| now >= b.until) {
            let secs = BEGIN_WAIT.as_secs();
            self.call_off_as(
                Why::Here,
                &format!("it did not begin in {secs} s"),
                Tell::Never,
            );
        }
        if self
            .active
            .as_ref()
            .and_then(|a| a.held)
            .is_some_and(|(_, t)| now >= t)
        {
            let secs = HOLD_TIMEOUT.as_secs();
            self.call_off_as(
                Why::Here,
                &format!("no part of the files came for {secs} s"),
                Tell::Always(Reason::Timeout { secs }),
            );
        }
    }

    /// Calls off the drag still beginning after [`CLICK_WAIT`] when a press
    /// after its own waits for it.
    fn click_ends(&mut self, now: Instant) {
        let late = |b: &&mut Beginning| b.clicked().is_some_and(|t| now >= t);
        if let Some(b) = self.beginning.as_mut().filter(late) {
            if cpu::busy(b.cpu, (self.cpu)()) {
                b.click = now + ASK_EVERY;
                return;
            }
            let secs = CLICK_WAIT.as_secs();
            self.call_off_as(
                Why::Here,
                &format!("a button was pressed, and it had not begun in {secs} s"),
                Tell::Never,
            );
        }
    }

    /// The connection ends.
    pub fn close(&mut self) {
        self.let_press_go();
        self.end_over();
        self.after_enter = None;
        self.refused = None;
        if self.active.is_some() {
            self.call_off_as(
                Why::Quiet,
                "the connection ended",
                Tell::Held(Reason::ConnectionLost),
            );
            self.put_begun();
            self.refused = None;
        }
        // Their end is not heard any more.
        for f in self.flowing.drain(..) {
            f.fail(&Reason::ConnectionLost.to_string());
        }
        self.heard.clear();
    }

    fn copied(&mut self, id: u64, ok: bool, now: Instant) {
        let Some(mut a) = self.active.clone().filter(|a| a.id == id) else {
            return;
        };
        if !ok {
            self.call_off_as(Why::Here, "the files did not come", Tell::Never);
            return;
        }
        if let Some(f) = &a.feed {
            f.done();
        }
        match a.held {
            Some((button, _)) => self.drop_now(button, now),
            None => {
                a.done = true;
                self.active = Some(a);
                // In whole before its entries were heard: nothing to stream.
                self.listed(None, now);
            }
        }
    }

    fn drop_now(&mut self, button: u8, now: Instant) {
        let Some(a) = self.active.take() else {
            return;
        };
        self.host
            .log(format_args!("files of copy {:016x} in: dropping", a.id));
        lock(&self.sink).dropping();
        self.button(button, false);
        lock(&self.sink).dropped();
        self.drop_ends();
        self.copy(a.id, |c| {
            c.over.get_or_insert(Over::Dropped);
            c.released = true;
            if !c.streamed {
                c.until = Some(now + KEPT_AFTER_DROP);
            }
        });
    }

    /// Drops the active drag, begun with `begin_streamed`, while its files
    /// still come.
    fn drop_streamed(&mut self, button: u8) {
        let Some(a) = self.active.take() else {
            return;
        };
        self.host.log(format_args!(
            "drop of copy {:016x} goes now; the files follow",
            a.id
        ));
        self.button(button, false);
        lock(&self.sink).dropped();
        self.drop_ends();
        self.copy(a.id, |c| {
            c.over.get_or_insert(Over::Dropped);
            c.released = true;
        });
        if let Some(f) = a.feed {
            self.flowing.push_back(f);
        }
    }

    /// Has the sink end its drag without a drop. With a [`Beginner`], whose
    /// thread waits until the drop is refused, the buttons are held back till
    /// then.
    fn cancel(&mut self) {
        let Some(beginner) = &self.apart else {
            lock(&self.sink).cancel();
            return;
        };
        let todo = beginner.todo.clone();
        let refused = lock(&self.sink).cancelling();
        if let Some(refused) = refused {
            self.hold_back(&todo, refused, CANCEL_WAIT, Held::CalledOff);
        }
    }

    /// Calls the drag going on off for the next one.
    fn make_way(&mut self) {
        if self.active.is_some() {
            self.call_off(Why::Here, "a new drag came");
        }
    }

    fn call_off(&mut self, why: Why, reason: &str) {
        self.call_off_as(why, reason, Tell::Held(Reason::CalledOff));
    }

    fn call_off_as(&mut self, why: Why, reason: &str, tell: Tell) {
        let Some(mut a) = self.active.take() else {
            return;
        };
        self.waiting = None;
        self.unpressed = None;
        let sizing = self.sizing.take();
        let beginning = self.beginning.take();
        if let Some(b) = &beginning {
            // Begun, though not told yet: ended below. Else the beginner
            // ends it as `begin` returns.
            b.off.store(true, Ordering::SeqCst);
            if let Some(f) = lock(&b.calling_off).take() {
                f();
            }
            let mut stage = lock(&b.stage);
            match *stage {
                Stage::Going => {
                    let until = Instant::now() + CANCEL_WAIT;
                    *stage = Stage::Off(self.hold_until(until, Held::Beginning));
                }
                was => a.begun = was == Stage::Over,
            }
        }
        self.host.log(format_args!(
            "drag of copy {:016x} called off: {reason}",
            a.id
        ));
        if let Some(why) = tell.reason(a.held.is_some()) {
            clip::files::report(&Notice::DragCalledOff { id: a.id, why });
        }
        if let Some(f) = &a.feed {
            f.fail(&format!("the drag was called off: {reason}"));
        }
        if a.begun {
            self.cancel();
        }
        if (a.begun || beginning.is_some())
            && let Some(e) = &mut self.ending
        {
            e.leases.push(a._lease.clone());
        }
        if let Some((button, _)) = a.held {
            match &mut self.ending {
                // Let go of wherever the cursor is by then: it drops nothing.
                // Made before any other held back.
                Some(e) => {
                    let up = Late {
                        button,
                        down: false,
                        at: None,
                    };
                    e.after.insert(0, up);
                }
                None => self.button(button, false),
            }
        }
        self.over(a.id, Over::CalledOff);
        if why == Why::Here {
            self.reply(Msg::DragCancel { transfer_id: a.id });
        }
        // What was held back until it began: its press does not go in, nor
        // does the button-up of that.
        let (press, after, left) = match (beginning, sizing) {
            (Some(b), _) => (b.press, b.after, b.left),
            (None, Some(s)) => (s.press, s.after, false),
            (None, None) => return,
        };
        if let Some(button) = press {
            self.refused = Some(Refused::Up(button));
        }
        self.put_late(after, Instant::now());
        self.leave_after(left);
    }
}

struct Shared {
    drag: Mutex<Drag>,
    /// `drag` has a drag going on: commands skip the lock otherwise.
    busy: AtomicBool,
    wake: Condvar,
    stop: AtomicBool,
}

impl Shared {
    fn with<R>(&self, f: impl FnOnce(&mut Drag) -> R) -> R {
        self.run(lock(&self.drag), f)
    }

    /// As `with`, once a drag called off before refuses its drop; returns
    /// once one that `f` calls off does too.
    fn with_refused<R>(&self, f: impl FnOnce(&mut Drag) -> R) -> R {
        let r = self.run(self.refused(), f);
        drop(self.refused());
        r
    }

    /// Waits until no drag called off could still drop, the lock let go of
    /// meanwhile.
    fn refused(&self) -> MutexGuard<'_, Drag> {
        let mut d = lock(&self.drag);
        while let Some(left) = d.refusing(Instant::now()) {
            if left.is_zero() {
                self.run(d, Drag::end_over);
                d = lock(&self.drag);
            } else {
                let r = self.wake.wait_timeout(d, left);
                d = r.unwrap_or_else(|e| e.into_inner()).0;
            }
        }
        d
    }

    fn run<R>(&self, mut d: MutexGuard<'_, Drag>, f: impl FnOnce(&mut Drag) -> R) -> R {
        let r = f(&mut d);
        self.busy.store(d.busy(), Ordering::Release);
        drop(d);
        self.wake.notify_all();
        r
    }
}

/// Holds back what lets go of the button of a drag of this system's own
/// that crossed to another screen, in the [`DragCtl`] it is from.
pub struct Holder(Weak<Shared>);

impl Holder {
    /// Keeps the buttons that come from now on, and the cursor leaving after
    /// them, back until `declined` tells or is hung up on, for up to
    /// [`DECLINE_WAIT`]; everything else goes on. Gives `declined` back when
    /// that cannot be: the caller is to wait for it.
    pub fn hold(&self, declined: Receiver<()>) -> Option<Receiver<()>> {
        let Some(s) = self.0.upgrade() else {
            return Some(declined);
        };
        s.run(s.refused(), |d| d.crossed(declined))
    }

    /// Keeps them back the same way until `over` tells or is hung up on, for
    /// up to `wait`, or until the drag crossed and was declined
    /// ([`Holder::hold`]): the button-up that comes next may be of a drag
    /// that is not seen at the border yet.
    pub fn thrown(&self, over: Receiver<()>, wait: Duration) {
        if let Some(s) = self.0.upgrade() {
            s.run(lock(&s.drag), |d| d.thrown(over, wait));
        }
    }
}

/// Whether a [`DragCtl`] holds buttons back.
pub struct HeldBack(Weak<Shared>);

impl HeldBack {
    /// True too while the drag is at work: it may put some in right now.
    /// Never waits for it.
    pub fn now(&self) -> bool {
        self.0.upgrade().is_some_and(|s| match s.drag.try_lock() {
            Ok(d) => d.holds_back(),
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Poisoned(d)) => d.into_inner().holds_back(),
        })
    }
}

/// [`Drag`] for the threads of one connection, with a thread of its own
/// for [`HOLD_TIMEOUT`].
pub struct DragCtl {
    shared: Arc<Shared>,
    timer: Option<JoinHandle<()>>,
}

impl DragCtl {
    pub fn start(drag: Drag) -> std::io::Result<DragCtl> {
        let shared = Arc::new_cyclic(|back| Shared {
            drag: Mutex::new(Drag {
                back: back.clone(),
                ..drag
            }),
            busy: AtomicBool::new(false),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        lock(&shared.drag)
            .host
            .holder(Holder(Arc::downgrade(&shared)));
        let timer = {
            let s = shared.clone();
            thread::Builder::new()
                .name("drag-timer".into())
                .spawn(move || timer_loop(&s))?
        };
        Ok(DragCtl {
            shared,
            timer: Some(timer),
        })
    }

    /// See [`Drag::cmd`]. Without a drag going on, and but for an Enter
    /// and what follows right after it: one atomic load.
    pub fn cmd<C: Command>(&self, cmd: C) -> Option<C> {
        self.cmd_at(cmd, Instant::now)
    }

    /// [`DragCtl::cmd`] for a button made at `at` a while ago, put in here
    /// when the drag does not take it ([`Host::late_button`]).
    pub fn late_button(&self, button: u8, down: bool, at: Spot) {
        self.shared.with(|d| {
            d.late = Some(Some(at));
            let put = d.take(Input::Button { button, down }, Instant::now());
            if let Some(Input::Button { button, down }) = put {
                d.button(button, down);
            }
            d.late = None;
            d.host.late_over();
        });
    }

    /// To ask whether buttons are held back, from a thread that must not
    /// wait.
    pub fn held_back(&self) -> HeldBack {
        HeldBack(Arc::downgrade(&self.shared))
    }

    /// Whether [`DragCtl::cmd`] hands back any command but an Enter as it
    /// is, without waiting for the drag.
    pub fn idle(&self) -> bool {
        !self.shared.busy.load(Ordering::Acquire)
    }

    /// [`DragCtl::cmd`] with the clock passed in, read only on the slow
    /// path.
    fn cmd_at<C: Command>(&self, cmd: C, now: impl FnOnce() -> Instant) -> Option<C> {
        if !self.shared.busy.load(Ordering::Acquire) && !matches!(cmd.input(), Input::Enter) {
            return Some(cmd);
        }
        match cmd.input() {
            Input::Leave if self.shared.with(Drag::leaves_later) => None,
            // Each lets go of the buttons held down: a drop, were it to
            // overtake a drag being called off.
            Input::Enter | Input::Leave | Input::Passed | Input::Disconnected => {
                self.shared.with_refused(|d| d.cmd(cmd, now()))
            }
            _ => self.shared.with(|d| d.cmd(cmd, now())),
        }
    }

    pub fn files(&self, id: u64, names: &[String], dir: Option<&Path>) {
        self.shared.with_refused(Drag::make_way);
        self.shared.with(|d| d.files(id, names, dir));
    }

    /// [`DragCtl::files`] with its press already made, as [`DragCtl::cmd`]
    /// takes it. At once: were the sink's `begin` over between the two, the
    /// press would go in without a look at whether it got through
    /// ([`Host::got_through`]).
    pub fn files_pressed(
        &self,
        id: u64,
        names: &[String],
        dir: Option<&Path>,
        button: u8,
    ) -> Option<Input> {
        self.shared.with_refused(Drag::make_way);
        self.shared.with(|d| {
            d.files(id, names, dir);
            let press = Input::Button { button, down: true };
            if d.busy() {
                d.cmd(press, Instant::now())
            } else {
                Some(press)
            }
        })
    }

    pub fn server_cancel(&self, id: u64) {
        self.shared.with(|d| d.server_cancel(id));
    }

    /// See [`Drag::let_go`].
    pub fn let_go(&self, button: u8) -> u8 {
        self.shared.with(|d| d.let_go(button))
    }

    /// See [`Drag::hand_on`].
    pub fn hand_on(&self, id: u64) {
        self.shared.with(|d| d.hand_on(id));
    }

    /// See [`Drag::dropped_not_coming`].
    pub fn dropped_not_coming(&self, id: u64, why: &str) -> bool {
        self.shared.with(|d| d.dropped_not_coming(id, why))
    }

    /// See [`Drag::close`].
    fn close(&self) {
        self.shared.with_refused(Drag::close);
    }

    /// A handle for the file copy's watcher.
    pub fn watcher(&self) -> clip::files::Watcher {
        let s = Arc::downgrade(&self.shared);
        Box::new(move |f| s.upgrade().is_some_and(|s| s.with(|d| d.finished(f))))
    }
}

impl Drop for DragCtl {
    fn drop(&mut self) {
        self.close();
        {
            let _d = lock(&self.shared.drag);
            self.shared.stop.store(true, Ordering::Release);
        }
        self.shared.wake.notify_all();
        if let Some(t) = self.timer.take() {
            let _ = t.join();
        }
    }
}

fn timer_loop(s: &Shared) {
    let mut d = lock(&s.drag);
    loop {
        if s.stop.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        match d.deadline() {
            Some(t) if now >= t => {
                d.tick(now);
                s.busy.store(d.busy(), Ordering::Release);
            }
            Some(t) => {
                d = s
                    .wake
                    .wait_timeout(d, t - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            None => d = s.wake.wait(d).unwrap_or_else(|e| e.into_inner()),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::Input as Cmd;
    use super::*;
    use proto::BUTTON_RIGHT;
    use std::fmt;
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc::{self, Receiver, Sender};

    impl Host for Sender<Cmd> {
        fn button(&self, button: u8, down: bool) {
            let _ = self.send(Cmd::Button { button, down });
        }

        fn log(&self, args: fmt::Arguments<'_>) {
            eprintln!("{args}");
        }
    }

    /// What a fake sink was asked to do.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Call {
        Begin(Vec<PathBuf>),
        /// `begin_streamed`, with the size of the copy.
        Streamed(Vec<PathBuf>, u64),
        Cancel,
        Dropped,
    }

    /// Records its calls; refuses `begin` when `refuse` is set. Streams when
    /// `streams`, refusing that when `refuse_stream`; keeps the last feed.
    #[derive(Clone, Default)]
    pub(crate) struct FakeSink {
        pub calls: Arc<Mutex<Vec<Call>>>,
        pub refuse: bool,
        pub press_after: bool,
        pub left_only: bool,
        pub streams: bool,
        pub refuse_stream: bool,
        pub feed: Arc<Mutex<Option<Arc<Feed>>>>,
        /// The leases kept, as by the thread of a drag that runs on.
        pub kept: Arc<Mutex<Vec<Lease>>>,
        /// The buttons `pressed` told.
        pub pressed: Arc<Mutex<Vec<u8>>>,
        /// Where to tell how the drag begun last ended.
        pub landing: Arc<Mutex<Option<Landing>>>,
        /// What [`DragSink::taking`] says.
        pub taking: Arc<Mutex<Option<bool>>>,
        /// What [`DragSink::ending`] gives, once.
        pub ending: Arc<Mutex<Option<Receiver<()>>>>,
        /// What [`DragSink::starting`] gives, once.
        pub starting: Arc<Mutex<Option<Receiver<()>>>>,
        /// What tells that a drag called off refuses its drop, once: at once
        /// without.
        pub refused: Arc<Mutex<Option<Receiver<()>>>>,
        /// What [`DragSink::watch`] gave last.
        pub off: Arc<Mutex<Arc<AtomicBool>>>,
    }

    impl DragSink for FakeSink {
        fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
            lock(&self.calls).push(Call::Begin(paths));
            if self.refuse {
                return Err("refused".into());
            }
            Ok(())
        }

        fn streams(&self) -> bool {
            self.streams
        }

        fn begin_streamed(&mut self, paths: Vec<PathBuf>, feed: Arc<Feed>) -> Result<(), String> {
            lock(&self.calls).push(Call::Streamed(paths, feed.total()));
            if self.refuse_stream {
                return Err("no virtual files".into());
            }
            *lock(&self.feed) = Some(feed);
            Ok(())
        }

        fn cancel(&mut self) {
            if let Some(refused) = self.cancelling() {
                let _ = refused.recv_timeout(CANCEL_WAIT);
            }
        }

        fn cancelling(&mut self) -> Option<Receiver<()>> {
            lock(&self.calls).push(Call::Cancel);
            lock(&self.refused).take()
        }

        fn watch(&mut self, off: Arc<AtomicBool>) {
            *lock(&self.off) = off;
        }

        fn dropped(&mut self) {
            lock(&self.calls).push(Call::Dropped);
        }

        fn press_after_begin(&self) -> bool {
            self.press_after
        }

        fn left_only(&self) -> bool {
            self.left_only
        }

        fn keep(&mut self, lease: Lease) {
            lock(&self.kept).push(lease);
        }

        fn pressed(&mut self, button: u8) {
            lock(&self.pressed).push(button);
        }

        fn landing(&mut self, landing: Landing) {
            *lock(&self.landing) = Some(landing);
        }

        fn taking(&self) -> Option<bool> {
            *lock(&self.taking)
        }

        fn ending(&mut self) -> Option<Receiver<()>> {
            lock(&self.ending).take()
        }

        fn starting(&mut self) -> Option<Receiver<()>> {
            lock(&self.starting).take()
        }
    }

    struct Rig {
        drag: Drag,
        calls: Arc<Mutex<Vec<Call>>>,
        injected: Receiver<Cmd>,
        replies: Receiver<Msg>,
        landed: Receiver<Msg>,
    }

    /// Replies to `replies` but `Msg::DragLanded`, which goes to `landed`:
    /// what the source hears of how a drop ended, apart from the rest.
    fn replying(replies: mpsc::Sender<Msg>, landed: mpsc::Sender<Msg>) -> Box<dyn Fn(Msg) + Send> {
        let (replies, landed) = (Mutex::new(replies), Mutex::new(landed));
        Box::new(move |m| {
            let to = if matches!(m, Msg::DragLanded { .. }) {
                &landed
            } else {
                &replies
            };
            let _ = lock(to).send(m);
        })
    }

    fn rig_with(sink: FakeSink) -> Rig {
        let calls = sink.calls.clone();
        let (inject, injected) = mpsc::channel();
        let (reply_tx, replies) = mpsc::channel();
        let (landed_tx, landed) = mpsc::channel();
        let drag = Drag::new(
            Arc::new(Mutex::new(Box::new(sink))),
            inject,
            replying(reply_tx, landed_tx),
        );
        Rig {
            drag,
            calls,
            injected,
            replies,
            landed,
        }
    }

    fn rig() -> Rig {
        rig_with(FakeSink::default())
    }

    fn dir() -> PathBuf {
        PathBuf::from("/in/000000000000002a")
    }

    fn names() -> Vec<String> {
        vec!["a.txt".into(), "folder".into()]
    }

    const UP: Cmd = Cmd::Button {
        button: BUTTON_LEFT,
        down: false,
    };
    const DOWN: Cmd = Cmd::Button {
        button: BUTTON_LEFT,
        down: true,
    };
    const ENTER: Cmd = Cmd::Enter;

    fn failed(id: u64) -> Finished {
        Finished::ReceiveFailed {
            id,
            why: "gone".into(),
        }
    }

    fn received(id: u64) -> Finished {
        Finished::Received {
            id,
            paths: Vec::new(),
        }
    }

    impl Rig {
        fn calls(&self) -> Vec<Call> {
            lock(&self.calls).clone()
        }

        fn injected(&self) -> Vec<Cmd> {
            self.injected.try_iter().collect()
        }

        fn replies(&self) -> Vec<Msg> {
            self.replies.try_iter().collect()
        }

        fn landed(&self) -> Vec<Msg> {
            self.landed.try_iter().collect()
        }

        /// DragFiles then the press, as the server sends them: the press
        /// goes in before the sink begins.
        fn begin(&mut self) {
            self.drag.files(42, &names(), Some(&dir()));
            assert!(self.drag.active());
            assert_eq!(self.drag.cmd(DOWN, Instant::now()), None);
            assert_eq!(self.injected(), [DOWN]);
            assert_eq!(
                lock(&self.calls).last(),
                Some(&Call::Begin(vec![
                    dir().join("a.txt"),
                    dir().join("folder")
                ]))
            );
        }
    }

    #[test]
    fn the_button_up_waits_for_the_files_then_drops() {
        let mut r = rig();
        let now = Instant::now();
        r.begin();
        assert_eq!(
            r.calls(),
            [Call::Begin(vec![dir().join("a.txt"), dir().join("folder")])]
        );
        // Moves, keys and other buttons go on while the drag does.
        let key = Cmd::Key {
            code: 30,
            down: true,
        };
        assert_eq!(r.drag.cmd(key, now), Some(key));
        assert_eq!(r.drag.cmd(UP, now), None, "held back");
        assert!(r.injected().is_empty());
        assert_eq!(r.drag.deadline(), Some(now + HOLD_TIMEOUT));
        // Another copy ending changes nothing.
        assert!(!r.drag.finished(&received(7)));
        assert!(r.injected().is_empty());

        assert!(r.drag.finished(&received(42)), "taken off the clipboard");
        assert_eq!(r.injected(), [UP]);
        assert_eq!(r.calls().last(), Some(&Call::Dropped));
        assert!(!r.drag.active());
        assert!(r.replies().is_empty());
        // Back to passing everything on.
        assert_eq!(r.drag.cmd(UP, now), Some(UP));
    }

    #[test]
    fn a_click_while_a_drop_waits_for_its_files_does_not_let_it_go() {
        let right = |down| Cmd::Button {
            button: BUTTON_RIGHT,
            down,
        };
        for ok in [true, false] {
            let mut r = rig();
            let now = Instant::now();
            r.begin();
            assert_eq!(r.drag.cmd(UP, now), None);
            for c in [DOWN, UP, DOWN, UP] {
                assert_eq!(r.drag.cmd(c, now), None, "{c:?} would drop it");
            }
            for c in [right(true), right(false)] {
                assert_eq!(r.drag.cmd(c, now), Some(c), "another button");
            }
            assert!(r.injected().is_empty());
            assert!(r.drag.active());
            let f = if ok { received(42) } else { failed(42) };
            assert!(r.drag.finished(&f));
            assert_eq!(r.injected(), [UP], "once, the files in: {ok}");
            let end = if ok { Call::Dropped } else { Call::Cancel };
            assert_eq!(r.calls()[1..], [end]);
            for c in [DOWN, UP] {
                assert_eq!(r.drag.cmd(c, now), Some(c), "a click after it");
            }
        }
    }

    const fn right(down: bool) -> Cmd {
        Cmd::Button {
            button: BUTTON_RIGHT,
            down,
        }
    }

    /// A sink that drags with the left button alone, as on macOS, and the
    /// buttons down there as the injector has them.
    struct LeftOnly {
        r: Rig,
        /// The buttons that went in, in order, and those down now.
        put: Vec<Cmd>,
        down: Vec<u8>,
    }

    impl LeftOnly {
        fn new(sink: FakeSink) -> LeftOnly {
            LeftOnly {
                r: rig_with(FakeSink {
                    press_after: true,
                    left_only: true,
                    ..sink
                }),
                put: Vec::new(),
                down: Vec::new(),
            }
        }

        /// Has the injector take what the drag puts in, and then `c`.
        fn inject(&mut self, c: Option<Cmd>) {
            for c in self.r.injected().into_iter().chain(c) {
                match c {
                    Cmd::Button { button, down } => {
                        self.down.retain(|b| *b != button);
                        if down {
                            self.down.push(button);
                        }
                        self.put.push(c);
                    }
                    // It lets go of what it holds.
                    Cmd::Leave | Cmd::Disconnected => self.down.clear(),
                    _ => {}
                }
            }
        }

        fn cmd(&mut self, c: Cmd) {
            let c = self.r.drag.cmd(c, Instant::now());
            self.inject(c);
        }

        fn finished(&mut self, f: &Finished) {
            assert!(self.r.drag.finished(f));
            self.inject(None);
        }

        /// What went in since the last call.
        fn put(&mut self) -> Vec<Cmd> {
            std::mem::take(&mut self.put)
        }

        /// A drag with the right button comes over and begins.
        fn begin(&mut self) {
            self.r.drag.files(42, &names(), Some(&dir()));
            self.cmd(right(true));
            assert_eq!(self.put(), [DOWN], "the press of the drag");
        }
    }

    #[test]
    fn a_right_button_drag_drops_with_the_left_one_where_that_alone_drags() {
        // The files in before the button goes up, and after.
        for early in [true, false] {
            let mut l = LeftOnly::new(FakeSink::default());
            l.begin();
            if early {
                l.finished(&received(42));
            }
            l.cmd(right(false));
            if !early {
                assert_eq!(l.put(), [], "the drop waits for the files");
                l.finished(&received(42));
            }
            assert_eq!(l.put(), [UP], "early {early}");
            assert_eq!(l.r.calls().last(), Some(&Call::Dropped));
            assert!(!l.r.drag.busy(), "nothing left over");
        }
        // The press comes before the drag, or the drag begins without it.
        let mut l = LeftOnly::new(FakeSink::default());
        l.cmd(ENTER);
        l.cmd(right(true));
        l.r.drag.files(42, &names(), Some(&dir()));
        l.inject(None);
        assert_eq!(l.put(), [DOWN]);
        l.cmd(right(false));
        l.finished(&received(42));
        assert_eq!(l.put(), [UP]);
        // Elsewhere the button goes in as it is.
        let mut l = LeftOnly::new(FakeSink::default());
        l.r = rig_with(FakeSink {
            press_after: true,
            ..FakeSink::default()
        });
        l.r.drag.files(42, &names(), Some(&dir()));
        l.cmd(right(true));
        l.finished(&received(42));
        l.cmd(right(false));
        assert_eq!(l.put(), [right(true), right(false)]);
    }

    #[test]
    fn no_button_stays_down_however_a_right_button_drag_ends() {
        const ESC: Cmd = Cmd::Key {
            code: KEY_ESC,
            down: true,
        };
        type End = fn(&mut LeftOnly);
        let ends: [(&str, End); 8] = [
            ("Escape", |l| l.cmd(ESC)),
            ("called off by the server", |l| {
                l.r.drag.server_cancel(42);
                l.inject(None);
            }),
            ("handed on", |l| {
                l.r.drag.hand_on(42);
                l.inject(None);
            }),
            ("the copy failed", |l| l.finished(&failed(42))),
            ("the cursor left", |l| l.cmd(Cmd::Leave)),
            ("disconnected", |l| l.cmd(Cmd::Disconnected)),
            ("entered again", |l| l.cmd(ENTER)),
            ("the connection closed", |l| {
                l.r.drag.close();
                l.inject(None);
            }),
        ];
        for (how, end) in ends {
            // Before the button goes up, and while the drop waits.
            for up_first in [false, true] {
                let mut l = LeftOnly::new(FakeSink::default());
                l.begin();
                if up_first {
                    l.cmd(right(false));
                }
                end(&mut l);
                if !up_first {
                    l.cmd(right(false));
                }
                assert_eq!(l.down, [], "{how}, up first: {up_first}");
                let put = l.put();
                assert!(!put.contains(&DOWN), "{how}: {put:?}");
                assert_eq!(l.r.calls().last(), Some(&Call::Cancel), "{how}");
                // Clicks after it are what they are.
                l.cmd(ENTER);
                l.put();
                let clicks = [DOWN, UP, right(true), right(false)];
                for c in clicks {
                    l.cmd(c);
                }
                assert_eq!(l.put(), clicks, "{how}, up first: {up_first}");
                assert_eq!(l.down, []);
            }
        }
        // One whose button-up was missed, with a click after: let go first.
        let mut l = LeftOnly::new(FakeSink::default());
        l.begin();
        l.cmd(ESC);
        l.cmd(right(true));
        assert_eq!(l.put(), [UP, right(true)]);
        // And one refused puts nothing in.
        let mut l = LeftOnly::new(FakeSink {
            refuse: true,
            ..FakeSink::default()
        });
        l.r.drag.files(42, &names(), Some(&dir()));
        for c in [right(true), right(false)] {
            l.cmd(c);
        }
        assert_eq!(l.put(), []);
    }

    #[test]
    fn the_left_button_does_not_let_a_drag_made_with_the_right_one_go() {
        for files_in in [false, true] {
            let mut l = LeftOnly::new(FakeSink::default());
            l.begin();
            if files_in {
                l.finished(&received(42));
            }
            // Clicked meanwhile, and let go of having been down before.
            for c in [DOWN, UP, UP] {
                l.cmd(c);
                assert_eq!(l.put(), [], "files in: {files_in}");
            }
            assert!(l.r.drag.active());
            assert_eq!(l.down, [BUTTON_LEFT]);
            // Down as the drag drops, it goes up after.
            l.cmd(DOWN);
            l.cmd(right(false));
            if !files_in {
                l.finished(&received(42));
            }
            assert_eq!(l.put(), [UP]);
            assert_eq!(l.r.calls().last(), Some(&Call::Dropped));
            l.cmd(UP);
            assert_eq!(l.put(), [], "its press stayed out");
            for c in [DOWN, UP] {
                l.cmd(c);
            }
            assert_eq!(l.put(), [DOWN, UP]);
        }
        // Nor once it was called off, its button still down.
        let mut l = LeftOnly::new(FakeSink::default());
        l.begin();
        l.r.drag.server_cancel(42);
        l.inject(None);
        l.put();
        for c in [DOWN, UP] {
            l.cmd(c);
        }
        assert_eq!((l.put(), l.down.clone()), (vec![], vec![BUTTON_LEFT]));
        // Nor let go of as the next drag waits for its press.
        l.cmd(DOWN);
        l.r.drag.files(43, &names(), Some(&dir()));
        l.cmd(UP);
        l.finished(&received(43));
        assert_eq!((l.put(), l.down.clone()), (vec![], vec![BUTTON_LEFT]));
        l.cmd(right(false));
        assert_eq!(l.put(), [UP]);
    }

    #[test]
    fn a_click_right_after_a_right_button_drag_called_off_goes_in() {
        let (refuses, refused) = mpsc::channel();
        let a = apart_with(FakeSink {
            press_after: true,
            left_only: true,
            refused: Arc::new(Mutex::new(Some(refused))),
            ..FakeSink::default()
        });
        a.ctl.files(42, &names(), Some(&dir()));
        a.began.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(a.ctl.cmd(right(true)), None);
        a.go.send(Ok(())).unwrap();
        let next = || {
            let got = a.injected.recv_timeout(Duration::from_secs(5));
            got.map(|(c, _)| c)
        };
        assert_eq!(next(), Ok(DOWN));
        a.ctl.server_cancel(42);
        // Its button-up waits for the refusal, and the click for that.
        for c in [right(false), DOWN, UP, right(true), right(false)] {
            assert_eq!(a.ctl.cmd(c), None, "{c:?}");
        }
        assert!(a.injected.try_recv().is_err());
        refuses.send(()).unwrap();
        for c in [UP, DOWN, UP, right(true), right(false)] {
            assert_eq!(next(), Ok(c));
        }
    }

    #[test]
    fn buttons_of_no_right_button_drag_are_left_as_they_are() {
        let mut l = LeftOnly::new(FakeSink::default());
        let plain = [right(true), right(false), DOWN, right(true), right(false)];
        for c in plain.into_iter().chain([UP]) {
            l.cmd(c);
        }
        assert_eq!(l.put()[..5], plain);
        // A right click while the left button drags.
        l.put();
        l.r.drag.files(42, &names(), Some(&dir()));
        for c in [DOWN, right(true)] {
            l.cmd(c);
        }
        assert_eq!(l.put(), [DOWN, right(true)]);
        l.cmd(UP);
        l.finished(&received(42));
        l.cmd(right(false));
        assert_eq!(l.put(), [UP, right(false)]);
    }

    #[test]
    fn files_in_before_the_button_up_drop_at_once() {
        let mut r = rig();
        r.begin();
        assert!(r.drag.finished(&received(42)));
        assert!(r.drag.active());
        assert!(r.injected().is_empty());
        let right_up = Cmd::Button {
            button: BUTTON_RIGHT,
            down: false,
        };
        assert_eq!(r.drag.cmd(right_up, Instant::now()), None);
        assert_eq!(r.injected(), [right_up], "injected by the drag");
        assert_eq!(r.calls().last(), Some(&Call::Dropped));
        assert!(!r.drag.active());
    }

    #[test]
    fn files_in_before_drag_files_came_are_matched() {
        let mut r = rig();
        assert!(!r.drag.finished(&received(42)));
        r.begin();
        assert_eq!(r.drag.cmd(UP, Instant::now()), None);
        assert_eq!(r.injected(), [UP]);
        assert!(!r.drag.active());
    }

    #[test]
    fn a_failed_copy_calls_the_drag_off_and_lets_the_button_go() {
        let mut r = rig();
        r.begin();
        assert_eq!(r.drag.cmd(UP, Instant::now()), None);
        assert!(r.drag.finished(&Finished::ReceiveFailed {
            id: 42,
            why: "SHA-256 does not match".into()
        }));
        assert_eq!(r.calls().last(), Some(&Call::Cancel));
        assert_eq!(r.injected(), [UP], "after the cancel");
        assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
        assert!(!r.drag.active());
    }

    #[test]
    fn escape_and_leave_call_the_drag_off() {
        let esc = Cmd::Key {
            code: KEY_ESC,
            down: true,
        };
        for (cmd, held) in [(esc, false), (Cmd::Leave, false), (Cmd::Leave, true)] {
            let mut r = rig();
            let now = Instant::now();
            r.begin();
            if held {
                assert_eq!(r.drag.cmd(UP, now), None);
            }
            assert_eq!(r.drag.cmd(cmd, now), Some(cmd), "passed on too");
            assert_eq!(r.calls().last(), Some(&Call::Cancel));
            let up: &[Cmd] = if held { &[UP] } else { &[] };
            assert_eq!(r.injected(), up);
            assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
            assert!(!r.drag.active());
            // The files coming later go to the clipboard as a copy.
            assert!(!r.drag.finished(&received(42)));
        }
    }

    #[test]
    fn a_drop_that_waits_as_the_input_goes_to_the_other_connection_is_told_off() {
        for held in [false, true] {
            let mut r = rig();
            let now = Instant::now();
            r.begin();
            if held {
                assert_eq!(r.drag.cmd(UP, now), None);
            }
            assert_eq!(r.drag.cmd(Cmd::Passed, now), Some(Cmd::Passed));
            assert_eq!(r.calls().last(), Some(&Call::Cancel));
            assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
            assert!(!r.drag.active());
        }
        // One dropped, or called off by the server, is not told again.
        for dropped in [false, true] {
            let mut r = rig();
            let now = Instant::now();
            r.begin();
            if dropped {
                assert!(r.drag.finished(&received(42)));
                assert_eq!(r.drag.cmd(UP, now), None);
                assert_eq!(r.injected(), [UP]);
            } else {
                r.drag.server_cancel(42);
            }
            assert_eq!(r.drag.cmd(Cmd::Passed, now), Some(Cmd::Passed));
            assert_eq!(r.replies(), []);
        }
    }

    #[test]
    fn the_drop_waits_no_longer_than_the_timeout() {
        let mut r = rig();
        let now = Instant::now();
        r.begin();
        r.drag.tick(now + HOLD_TIMEOUT * 2);
        assert!(r.drag.active(), "no timeout before the button-up");
        assert_eq!(r.drag.cmd(UP, now), None);
        r.drag.tick(now + HOLD_TIMEOUT - Duration::from_millis(1));
        assert!(r.drag.active());
        r.drag.tick(now + HOLD_TIMEOUT);
        assert!(!r.drag.active());
        assert_eq!(r.injected(), [UP]);
        assert_eq!(r.calls().last(), Some(&Call::Cancel));
        assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
    }

    #[test]
    fn the_server_or_the_end_of_the_connection_call_it_off_without_a_reply() {
        let mut r = rig();
        r.begin();
        r.drag.server_cancel(7);
        assert!(r.drag.active(), "another copy");
        assert_eq!(r.drag.cmd(UP, Instant::now()), None);
        r.drag.server_cancel(42);
        assert!(!r.drag.active());
        assert_eq!(r.injected(), [UP]);
        assert!(r.replies().is_empty());

        r.begin();
        assert_eq!(
            r.drag.cmd(Cmd::Disconnected, Instant::now()),
            Some(Cmd::Disconnected)
        );
        assert!(!r.drag.active());
        r.begin();
        r.drag.close();
        assert!(!r.drag.active());
        assert!(r.replies().is_empty());
    }

    #[test]
    fn coming_back_over_a_window_that_takes_files_drops_nothing() {
        // The files are in and the cursor is over a window that would take
        // them when the server's cursor comes back with the button held:
        // the server calls the drag off before that button goes up.
        let mut r = rig();
        let now = Instant::now();
        r.begin();
        assert!(r.drag.finished(&received(42)));
        r.drag.server_cancel(42);
        assert!(!r.drag.active());
        assert_eq!(r.drag.cmd(UP, now), Some(UP), "a plain button-up now");
        assert_eq!(r.drag.cmd(Cmd::Leave, now), Some(Cmd::Leave));
        assert_eq!(
            r.calls(),
            [
                Call::Begin(vec![dir().join("a.txt"), dir().join("folder")]),
                Call::Cancel
            ],
            "cancelled before the button-up, never dropped"
        );
        assert!(r.injected().is_empty(), "nothing held to let go");
        assert!(r.replies().is_empty());
    }

    #[test]
    fn a_refused_or_bad_drag_is_called_off_at_once() {
        let mut r = rig_with(FakeSink {
            refuse: true,
            ..FakeSink::default()
        });
        r.drag.files(42, &names(), Some(&dir()));
        assert!(r.drag.active(), "begins at the press");
        assert_eq!(r.drag.cmd(DOWN, Instant::now()), None);
        assert_eq!(r.injected(), [DOWN]);
        assert!(!r.drag.active());
        assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
        assert_eq!(r.drag.cmd(UP, Instant::now()), Some(UP));
        assert_eq!(r.calls().len(), 1, "no cancel without a begin");

        let mut r = rig();
        for bad in [
            vec!["../x".to_string()],
            vec!["a/b".into()],
            vec!["C:x".into()],
            Vec::new(),
        ] {
            r.drag.files(42, &bad, Some(&dir()));
            assert!(!r.drag.active(), "{bad:?}");
        }
        r.drag.files(42, &names(), None);
        assert!(!r.drag.active(), "file copy off");
        assert!(r.calls().is_empty(), "the sink never saw them");
        assert_eq!(r.replies().len(), 5);
    }

    #[test]
    fn a_drag_refused_before_its_press_went_in_clicks_nothing() {
        // (press after begin, press held after Enter before DragFiles)
        for (after, early) in [(true, false), (true, true), (false, true)] {
            let mut r = rig_with(FakeSink {
                refuse: true,
                press_after: after,
                ..FakeSink::default()
            });
            let now = Instant::now();
            assert_eq!(r.drag.cmd(ENTER, now), Some(ENTER));
            if early {
                assert_eq!(r.drag.cmd(DOWN, now), None);
            }
            r.drag.files_at(42, &names(), Some(&dir()), now);
            assert_eq!(r.calls().len(), 1, "begun at once");
            if !after {
                // Its press went in first: so does its button-up.
                assert_eq!(r.injected(), [DOWN], "the press went in first");
                assert_eq!(r.drag.cmd(UP, now), Some(UP), "its up goes in too");
                continue;
            }
            assert!(!r.drag.active());
            assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
            if !early {
                assert_eq!(r.drag.cmd(DOWN, now), None, "early {early}");
            }
            let motion = Cmd::Other;
            assert_eq!(r.drag.cmd(motion, now), Some(motion));
            assert_eq!(r.drag.cmd(UP, now), None, "early {early}");
            assert!(r.injected().is_empty(), "early {early}");
            assert!(!r.drag.busy());
            // Back to passing everything on.
            assert_eq!(r.drag.cmd(DOWN, now), Some(DOWN));
            assert_eq!(r.drag.cmd(UP, now), Some(UP));
        }
    }

    #[test]
    fn a_bad_drag_clicks_nothing_either() {
        for early in [false, true] {
            let mut r = rig();
            let now = Instant::now();
            assert_eq!(r.drag.cmd(ENTER, now), Some(ENTER));
            if early {
                assert_eq!(r.drag.cmd(DOWN, now), None);
            }
            r.drag.files_at(42, &names(), None, now);
            assert!(!r.drag.active());
            if !early {
                assert_eq!(r.drag.cmd(DOWN, now), None);
            }
            assert_eq!(r.drag.cmd(UP, now), None, "early {early}");
            assert!(r.injected().is_empty(), "early {early}");
        }
    }

    #[test]
    fn what_a_refused_drag_holds_back_ends_with_the_cursor_or_in_time() {
        let sink = || FakeSink {
            refuse: true,
            press_after: true,
            ..FakeSink::default()
        };
        // Its press does not come in time: a later one is the user's.
        let mut r = rig_with(sink());
        let now = Instant::now();
        r.drag.files_at(42, &names(), Some(&dir()), now);
        let later = now + PRESS_WAIT + Duration::from_secs(5);
        assert_eq!(r.drag.cmd(DOWN, later), Some(DOWN));
        assert_eq!(r.drag.cmd(UP, later), Some(UP));
        assert!(!r.drag.busy());
        // The cursor leaves or enters before the button goes up.
        for end in [Cmd::Leave, ENTER] {
            let mut r = rig_with(sink());
            r.drag.files_at(42, &names(), Some(&dir()), now);
            assert_eq!(r.drag.cmd(DOWN, now), None);
            assert_eq!(r.drag.cmd(end, now), Some(end));
            r.drag.tick(now + PRESS_WAIT);
            assert_eq!(r.drag.cmd(UP, now + PRESS_WAIT), Some(UP), "{end:?}");
        }
    }

    #[test]
    fn a_streamed_drag_refused_clicks_nothing() {
        let mut r = rig_with(FakeSink {
            refuse: true,
            refuse_stream: true,
            ..streaming()
        });
        let now = Instant::now();
        r.drag.files_at(42, &names(), Some(&dir()), now);
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert_eq!(r.drag.cmd(UP, now), None);
        r.drag.receiving(42, &entries(7), now);
        assert_eq!(ids(&r), ["streamed", "begin"]);
        assert!(!r.drag.active());
        assert!(r.injected().is_empty());
        assert!(!r.drag.busy());
    }

    #[test]
    fn a_sink_that_wants_the_press_on_its_window_begins_first() {
        let mut r = rig_with(FakeSink {
            press_after: true,
            ..FakeSink::default()
        });
        let now = Instant::now();
        assert_eq!(r.drag.cmd(ENTER, now), Some(ENTER));
        r.drag.files(42, &names(), Some(&dir()));
        assert!(matches!(r.calls()[..], [Call::Begin(_)]));
        assert_eq!(r.drag.cmd(DOWN, now), Some(DOWN), "after the begin");
        assert_eq!(r.drag.cmd(UP, now), None);
        assert!(r.drag.finished(&received(42)));
        assert_eq!(r.injected(), [UP]);
    }

    #[test]
    fn a_sink_that_wants_the_press_on_its_window_hears_which_button_went_in() {
        let right = Cmd::Button {
            button: BUTTON_RIGHT,
            down: true,
        };
        // Held after the Enter until DragFiles, or coming after it.
        for early in [true, false] {
            let sink = FakeSink {
                press_after: true,
                ..FakeSink::default()
            };
            let pressed = sink.pressed.clone();
            let mut r = rig_with(sink);
            let now = Instant::now();
            assert_eq!(r.drag.cmd(ENTER, now), Some(ENTER));
            if early {
                assert_eq!(r.drag.cmd(right, now), None);
            }
            r.drag.files(42, &names(), Some(&dir()));
            if !early {
                assert_eq!(r.drag.cmd(right, now), Some(right));
            }
            assert_eq!(*lock(&pressed), [BUTTON_RIGHT], "early {early}");
            // Once.
            assert_eq!(r.drag.cmd(DOWN, now), Some(DOWN));
            assert_eq!(*lock(&pressed), [BUTTON_RIGHT]);
        }
        // A sink that takes the press before `begin` is not told.
        let sink = FakeSink::default();
        let pressed = sink.pressed.clone();
        let mut r = rig_with(sink);
        r.begin();
        assert_eq!(r.drag.cmd(DOWN, Instant::now()), Some(DOWN));
        assert!(lock(&pressed).is_empty());
    }

    #[test]
    fn a_press_right_after_enter_waits_for_drag_files() {
        for after in [false, true] {
            let mut r = rig_with(FakeSink {
                press_after: after,
                ..FakeSink::default()
            });
            let now = Instant::now();
            assert_eq!(r.drag.cmd(ENTER, now), Some(ENTER));
            assert_eq!(r.drag.cmd(DOWN, now), None, "held");
            assert_eq!(r.drag.deadline(), Some(now + PRESS_WAIT));
            assert!(r.injected().is_empty());
            r.drag.files(42, &names(), Some(&dir()));
            assert_eq!(r.injected(), [DOWN]);
            assert!(matches!(r.calls()[..], [Call::Begin(_)]));
            // Which went first is told apart by a sink that records both.
            assert!(r.drag.active());
        }
    }

    #[test]
    fn a_press_after_enter_without_drag_files_goes_in_order_or_in_time() {
        let mut r = rig();
        let now = Instant::now();
        r.drag.cmd(ENTER, now);
        assert_eq!(r.drag.cmd(DOWN, now), None);
        r.drag.tick(now + PRESS_WAIT - Duration::from_millis(1));
        assert!(r.injected().is_empty());
        r.drag.tick(now + PRESS_WAIT);
        assert_eq!(r.injected(), [DOWN]);
        assert!(!r.drag.busy());

        // Anything after it goes after it.
        r.drag.cmd(ENTER, now);
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert_eq!(r.drag.cmd(UP, now), Some(UP));
        assert_eq!(r.injected(), [DOWN]);

        // A press later than that is not held.
        r.drag.cmd(ENTER, now);
        assert_eq!(r.drag.cmd(DOWN, now + PRESS_WAIT), Some(DOWN));
        assert!(r.calls().is_empty());
    }

    /// Says whether the press was injected when `begin` ran.
    struct OrderSink {
        injected: Arc<Mutex<Receiver<Cmd>>>,
        press_after: bool,
        pressed_at_begin: Arc<Mutex<Option<bool>>>,
    }

    impl DragSink for OrderSink {
        fn begin(&mut self, _paths: Vec<PathBuf>) -> Result<(), String> {
            let pressed = lock(&self.injected).try_iter().any(|c| c == DOWN);
            *lock(&self.pressed_at_begin) = Some(pressed);
            Ok(())
        }

        fn cancel(&mut self) {}

        fn press_after_begin(&self) -> bool {
            self.press_after
        }
    }

    #[test]
    fn the_press_goes_in_before_or_after_begin_as_the_sink_asks() {
        // (press after begin, press held after Enter before DragFiles)
        for (after, early) in [(false, false), (false, true), (true, false), (true, true)] {
            let (inject, injected) = mpsc::channel();
            let injected = Arc::new(Mutex::new(injected));
            let pressed_at_begin = Arc::new(Mutex::new(None));
            let sink = OrderSink {
                injected: injected.clone(),
                press_after: after,
                pressed_at_begin: pressed_at_begin.clone(),
            };
            let mut d = Drag::new(
                Arc::new(Mutex::new(Box::new(sink))),
                inject,
                Box::new(|_| {}),
            );
            let now = Instant::now();
            assert_eq!(d.cmd(ENTER, now), Some(ENTER));
            if early {
                assert_eq!(d.cmd(DOWN, now), None);
            }
            d.files(42, &names(), Some(&dir()));
            if !early {
                let passed = d.cmd(DOWN, now);
                // The core passes it on itself when it goes after begin.
                if after {
                    assert_eq!(passed, Some(DOWN));
                } else {
                    assert_eq!(passed, None);
                }
            }
            assert_eq!(
                *lock(&pressed_at_begin),
                Some(!after),
                "press after begin {after}, early {early}"
            );
        }
    }

    #[test]
    fn a_new_drag_replaces_one_going_on() {
        let mut r = rig();
        r.begin();
        r.drag.files(43, &names(), Some(&dir()));
        assert!(r.drag.active());
        assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
        assert!(!r.drag.finished(&received(42)));
        assert!(r.drag.finished(&received(43)));
    }

    /// How long the test waits for the timer thread to act: only a bound
    /// against hanging, it acts as soon as it gets the CPU.
    const THREAD_WAIT: Duration = Duration::from_secs(60);

    #[test]
    fn the_controller_holds_the_button_up_across_threads_and_times_out() {
        let sink = FakeSink::default();
        let calls = sink.calls.clone();
        let (inject, injected) = mpsc::channel();
        let (reply_tx, replies) = mpsc::channel();
        let ctl = DragCtl::start(Drag::new(
            Arc::new(Mutex::new(Box::new(sink))),
            inject,
            replying(reply_tx, mpsc::channel().0),
        ))
        .unwrap();
        assert_eq!(ctl.cmd(UP), Some(UP), "no drag: passed on");
        ctl.files(42, &names(), Some(&dir()));
        assert_eq!(ctl.cmd(DOWN), None);
        assert_eq!(injected.try_recv().unwrap(), DOWN);
        assert_eq!(ctl.cmd(UP), None);
        let watcher = ctl.watcher();
        let t = thread::spawn(move || watcher(&received(42)));
        assert!(t.join().unwrap());
        // The watcher injected it before it returned.
        assert_eq!(injected.try_recv().unwrap(), UP);
        assert_eq!(lock(&calls).last(), Some(&Call::Dropped));

        // The timer thread calls a drop off that waits too long: wound back
        // here by putting the deadline in the past.
        ctl.files(43, &names(), Some(&dir()));
        assert_eq!(ctl.cmd(DOWN), None);
        assert_eq!(injected.try_recv().unwrap(), DOWN);
        assert_eq!(ctl.cmd(UP), None);
        ctl.shared.with(|d| {
            if let Some(a) = &mut d.active {
                a.held = Some((BUTTON_LEFT, Instant::now()));
            }
        });
        assert_eq!(injected.recv_timeout(THREAD_WAIT).unwrap(), UP);
        assert_eq!(
            replies.recv_timeout(THREAD_WAIT).unwrap(),
            Msg::DragCancel { transfer_id: 43 }
        );
        // The timer thread clears `busy` after the reply, still holding the
        // lock: taking it here waits for that.
        drop(lock(&ctl.shared.drag));
        assert!(!ctl.shared.busy.load(Ordering::Acquire));

        // A press right after an Enter is let go by the timer thread. Both
        // carry the same time so the press counts as right after the Enter
        // however long this thread is kept off the CPU between them.
        let now = Instant::now();
        assert_eq!(ctl.cmd_at(ENTER, || now), Some(ENTER));
        assert_eq!(ctl.cmd_at(DOWN, || now), None);
        assert_eq!(injected.recv_timeout(THREAD_WAIT).unwrap(), DOWN);

        // Dropping it in the middle of a drag calls it off quietly.
        ctl.files(44, &names(), Some(&dir()));
        assert_eq!(ctl.cmd(DOWN), None);
        drop(ctl);
        assert_eq!(lock(&calls).last(), Some(&Call::Cancel));
        assert!(replies.try_recv().is_err());
    }

    #[test]
    fn only_a_drop_left_waiting_or_timed_out_is_told() {
        let lost = Reason::ConnectionLost;
        assert_eq!(Tell::Held(lost.clone()).reason(true), Some(lost.clone()));
        assert_eq!(
            Tell::Held(lost).reason(false),
            None,
            "moved away before the drop"
        );
        let late = Reason::Timeout { secs: 60 };
        assert_eq!(Tell::Always(late.clone()).reason(false), Some(late));
        assert_eq!(Tell::Never.reason(true), None, "the file copy tells it");
    }

    fn streaming() -> FakeSink {
        FakeSink {
            streams: true,
            press_after: true,
            ..FakeSink::default()
        }
    }

    /// What copy 42 (`names()`) holds: `size` bytes in `a.txt`, and a folder.
    fn entries(size: u64) -> Arc<[Entry]> {
        let file = |name: &str, size| Entry {
            name: name.into(),
            size,
            dir: false,
            src: None,
            meta: Default::default(),
        };
        let folder = |name: &str| Entry {
            name: name.into(),
            size: 0,
            dir: true,
            src: None,
            meta: Default::default(),
        };
        Arc::from(vec![
            file("a.txt", size),
            folder("folder"),
            file("folder/b", 0),
        ])
    }

    fn ids(r: &Rig) -> Vec<&'static str> {
        r.calls()
            .iter()
            .map(|c| match c {
                Call::Begin(_) => "begin",
                Call::Streamed(..) => "streamed",
                Call::Cancel => "cancel",
                Call::Dropped => "dropped",
            })
            .collect()
    }

    #[test]
    fn a_streamed_copy_drops_as_soon_as_the_button_goes_up() {
        let sink = streaming();
        let feed = sink.feed.clone();
        let mut r = rig_with(sink);
        let now = Instant::now();
        r.drag.files_at(42, &names(), Some(&dir()), now);
        assert!(r.calls().is_empty(), "waits for what it holds");
        assert_eq!(r.drag.deadline(), Some(now + ENTRIES_WAIT));
        assert_eq!(r.drag.cmd(DOWN, now), None, "the press waits with it");
        assert!(r.injected().is_empty());

        r.drag.receiving(7, &entries(9), now);
        assert!(r.calls().is_empty(), "another copy");
        r.drag.receiving(42, &entries(7), now);
        assert_eq!(
            r.calls(),
            [Call::Streamed(
                vec![dir().join("a.txt"), dir().join("folder")],
                7
            )]
        );
        assert_eq!(r.injected(), [DOWN], "after the begin");
        let f = lock(&feed).clone().unwrap();
        assert_eq!(f.dir(), dir());
        assert_eq!(f.entries().len(), 3);

        assert_eq!(r.drag.cmd(UP, now), None, "injected by the drag");
        assert_eq!(r.injected(), [UP], "at once");
        assert_eq!(ids(&r), ["streamed", "dropped"]);
        assert!(!r.drag.active());
        assert_eq!(r.drag.deadline(), None, "nothing to time out");
        assert_eq!(f.state(), crate::stream::State::Coming);

        // The copy ends after the drop: the feed hears it, the clipboard
        // does not get it.
        assert!(r.drag.finished(&received(42)));
        assert_eq!(f.state(), crate::stream::State::Done);
        assert!(r.replies().is_empty());
    }

    #[test]
    fn a_streamed_copy_failing_after_the_drop_fails_its_feed() {
        let sink = streaming();
        let feed = sink.feed.clone();
        let mut r = rig_with(sink);
        let now = Instant::now();
        // The entries came before DragFiles: the drag begins at once.
        r.drag.receiving(42, &entries(7), now);
        r.drag.files_at(42, &names(), Some(&dir()), now);
        assert_eq!(ids(&r), ["streamed"]);
        assert_eq!(r.drag.cmd(DOWN, now), Some(DOWN), "after the begin");
        assert_eq!(r.drag.cmd(UP, now), None);
        assert_eq!(r.injected(), [UP]);
        let f = lock(&feed).clone().unwrap();
        r.drag.receiving(42, &entries(7), now);
        assert!(r.drag.finished(&Finished::ReceiveFailed {
            id: 42,
            why: "the file channel closed".into()
        }));
        assert_eq!(
            f.state(),
            crate::stream::State::Failed("the file channel closed".into())
        );
        assert!(!r.drag.finished(&received(42)), "forgotten");
    }

    #[test]
    fn copies_dropped_one_after_another_all_go_on_coming() {
        let sink = streaming();
        let feed = sink.feed.clone();
        let mut r = rig_with(sink);
        let now = Instant::now();
        let mut feeds = Vec::new();
        for id in 1..=12u64 {
            let dir = PathBuf::from("/in").join(format!("{id:016x}"));
            r.drag.receiving(id, &entries(7), now);
            r.drag.files_at(id, &names(), Some(&dir), now);
            assert_eq!(r.drag.cmd(DOWN, now), Some(DOWN));
            assert_eq!(r.drag.cmd(UP, now), None, "copy {id}");
            assert_eq!(r.injected(), [UP], "copy {id} dropped at once");
            feeds.push(lock(&feed).clone().unwrap());
        }
        for (i, f) in feeds.iter().enumerate() {
            assert_eq!(f.state(), crate::stream::State::Coming, "copy {}", i + 1);
        }
        // Each hears its own end, the first ones too.
        assert!(r.drag.finished(&received(1)));
        assert!(r.drag.finished(&Finished::ReceiveFailed {
            id: 2,
            why: "the file channel closed".into()
        }));
        assert_eq!(feeds[0].state(), crate::stream::State::Done);
        assert_eq!(
            feeds[1].state(),
            crate::stream::State::Failed("the file channel closed".into())
        );
        for (i, f) in feeds.iter().enumerate().skip(2) {
            assert_eq!(f.state(), crate::stream::State::Coming, "copy {}", i + 1);
            assert!(r.drag.finished(&received(i as u64 + 1)));
            assert_eq!(f.state(), crate::stream::State::Done, "copy {}", i + 1);
        }
        assert!(r.replies().is_empty());
    }

    #[test]
    fn a_sink_that_streams_drops_every_copy_at_once_whatever_its_size() {
        for size in [0, 5, 1 << 40] {
            let mut r = rig_with(streaming());
            let now = Instant::now();
            r.drag.files_at(42, &names(), Some(&dir()), now);
            r.drag.receiving(42, &entries(size), now);
            assert_eq!(
                r.calls(),
                [Call::Streamed(
                    vec![dir().join("a.txt"), dir().join("folder")],
                    size
                )]
            );
            assert_eq!(r.drag.cmd(DOWN, now), Some(DOWN));
            assert_eq!(r.drag.cmd(UP, now), None);
            assert_eq!(r.injected(), [UP], "size {size}: at once");
            assert_eq!(ids(&r), ["streamed", "dropped"]);
        }

        // In whole before the button-up: dropped at once as well.
        let mut r = rig_with(streaming());
        let now = Instant::now();
        r.drag.files_at(42, &names(), Some(&dir()), now);
        r.drag.receiving(42, &entries(5), now);
        assert!(r.drag.finished(&received(42)));
        assert_eq!(r.drag.cmd(DOWN, now), Some(DOWN));
        assert_eq!(r.drag.cmd(UP, now), None);
        assert_eq!(r.injected(), [UP]);
        assert_eq!(ids(&r), ["streamed", "dropped"]);
    }

    #[test]
    fn a_sink_that_does_not_stream_holds_the_drop_whatever_the_size() {
        let mut r = rig();
        let now = Instant::now();
        r.drag.receiving(42, &entries(1 << 40), now);
        r.drag.files_at(42, &names(), Some(&dir()), now);
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert_eq!(ids(&r), ["begin"]);
        assert_eq!(r.drag.cmd(UP, now), None, "held back");
        assert_eq!(r.injected(), [DOWN]);
        assert_eq!(r.drag.deadline(), Some(now + HOLD_TIMEOUT));
        assert!(r.drag.finished(&received(42)));
        assert_eq!(r.injected(), [UP]);
    }

    #[test]
    fn a_drag_whose_entries_do_not_come_begins_as_one_that_waits() {
        for streams in [false, true] {
            let mut r = rig_with(FakeSink {
                streams,
                ..FakeSink::default()
            });
            let now = Instant::now();
            assert_eq!(r.drag.cmd(ENTER, now), Some(ENTER));
            assert_eq!(r.drag.cmd(DOWN, now), None);
            r.drag.files_at(42, &names(), Some(&dir()), now);
            if !streams {
                // Begins right away, as it always did.
                assert_eq!(r.injected(), [DOWN]);
                assert_eq!(ids(&r), ["begin"]);
                continue;
            }
            assert!(r.injected().is_empty(), "the press waits for the entries");
            r.drag.tick(now + ENTRIES_WAIT - Duration::from_millis(1));
            assert!(r.calls().is_empty());
            r.drag.tick(now + ENTRIES_WAIT);
            assert_eq!(r.injected(), [DOWN], "before the begin");
            assert_eq!(ids(&r), ["begin"]);
            // Entries that come late change nothing.
            r.drag.receiving(42, &entries(7), now + ENTRIES_WAIT);
            assert_eq!(r.drag.cmd(UP, now), None, "held back");
            assert!(r.injected().is_empty());
        }
    }

    #[test]
    fn a_sink_that_cannot_stream_this_copy_begins_it_as_one_that_waits() {
        let mut r = rig_with(FakeSink {
            refuse_stream: true,
            ..streaming()
        });
        let now = Instant::now();
        r.drag.files_at(42, &names(), Some(&dir()), now);
        r.drag.receiving(42, &entries(7), now);
        assert_eq!(ids(&r), ["streamed", "begin"]);
        assert!(r.drag.active());
        assert_eq!(r.drag.cmd(DOWN, now), Some(DOWN));
        assert_eq!(r.drag.cmd(UP, now), None);
        assert!(r.injected().is_empty(), "waits for the files");
    }

    #[test]
    fn a_drag_called_off_while_it_waits_for_its_entries_leaves_no_button_down() {
        // How it ends, whether the button is up by then, and whether the
        // server is told.
        let ends: [(&str, bool, bool); 9] = [
            ("escape", false, true),
            ("escape", true, true),
            ("leave", false, true),
            ("leave", true, true),
            ("disconnected", false, false),
            ("server", false, false),
            ("server", true, false),
            ("copy", false, true),
            ("copy", true, true),
        ];
        for (how, up, told) in ends {
            let mut r = rig_with(streaming());
            let now = Instant::now();
            r.drag.files_at(42, &names(), Some(&dir()), now);
            assert_eq!(r.drag.cmd(DOWN, now), None);
            if up {
                assert_eq!(r.drag.cmd(UP, now), None, "{how}");
            }
            match how {
                "escape" => assert_eq!(r.drag.cmd(ESC, now), Some(ESC)),
                "leave" => assert_eq!(r.drag.cmd(Cmd::Leave, now), Some(Cmd::Leave)),
                "disconnected" => {
                    let gone = Cmd::Disconnected;
                    assert_eq!(r.drag.cmd(gone, now), Some(gone));
                }
                "server" => r.drag.server_cancel(42),
                _ => r.drag.copied(42, false, now),
            }
            if !up && !matches!(how, "leave" | "disconnected") {
                assert_eq!(r.drag.cmd(UP, now), None, "{how}: its press did not go in");
            }
            assert!(r.injected().is_empty(), "{how}, {up}");
            assert!(r.calls().is_empty(), "never begun: nothing to cancel");
            let cancel = [Msg::DragCancel { transfer_id: 42 }];
            assert_eq!(r.replies(), cancel[..told.into()], "{how}");
            assert_eq!(r.drag.deadline(), None, "{how}");
            // The next click goes in whole.
            for click in [DOWN, UP] {
                assert_eq!(r.drag.cmd(click, now), Some(click), "{how}, {up}");
            }
        }
    }

    #[test]
    fn a_click_behind_a_drag_called_off_while_it_waits_for_its_entries_goes_in() {
        let mut r = rig_with(streaming());
        let now = Instant::now();
        r.drag.files_at(42, &names(), Some(&dir()), now);
        for cmd in [DOWN, UP, DOWN, UP] {
            assert_eq!(r.drag.cmd(cmd, now), None);
        }
        assert_eq!(r.drag.cmd(ESC, now), Some(ESC));
        assert_eq!(r.injected(), [DOWN, UP], "the click after that of the drag");
    }

    #[test]
    fn a_streamed_copy_called_off_before_the_drop_fails_its_feed() {
        let sink = streaming();
        let feed = sink.feed.clone();
        let mut r = rig_with(sink);
        let now = Instant::now();
        r.drag.receiving(42, &entries(7), now);
        r.drag.files_at(42, &names(), Some(&dir()), now);
        let esc = Cmd::Key {
            code: KEY_ESC,
            down: true,
        };
        assert_eq!(r.drag.cmd(esc, now), Some(esc));
        assert_eq!(ids(&r), ["streamed", "cancel"]);
        let f = lock(&feed).clone().unwrap();
        assert!(matches!(f.state(), crate::stream::State::Failed(_)));
        assert!(!r.drag.finished(&received(42)), "to the clipboard");
    }

    #[test]
    fn a_drop_that_keeps_hearing_of_its_files_waits_past_the_timeout() {
        let mut r = rig();
        let now = Instant::now();
        r.begin();
        assert_eq!(r.drag.cmd(UP, now), None);
        let later = now + HOLD_TIMEOUT - Duration::from_secs(10);
        // Another copy coming does not count.
        r.drag.receiving(7, &entries(1), later);
        assert_eq!(r.drag.deadline(), Some(now + HOLD_TIMEOUT));
        r.drag.receiving(42, &entries(1), later);
        assert_eq!(r.drag.deadline(), Some(later + HOLD_TIMEOUT));
        r.drag.tick(now + HOLD_TIMEOUT);
        assert!(r.drag.active(), "a part came 10 s before");
        r.drag.tick(later + HOLD_TIMEOUT - Duration::from_millis(1));
        assert!(r.drag.active());
        r.drag.tick(later + HOLD_TIMEOUT);
        assert!(!r.drag.active(), "nothing came for the whole time");
        assert_eq!(r.injected(), [UP]);
        assert_eq!(r.calls().last(), Some(&Call::Cancel));
        assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
    }

    #[test]
    fn the_controller_hands_the_watcher_s_progress_to_the_drag() {
        let sink = streaming();
        let calls = sink.calls.clone();
        let (inject, injected) = mpsc::channel();
        let ctl = DragCtl::start(Drag::new(
            Arc::new(Mutex::new(Box::new(sink))),
            inject,
            Box::new(|_| {}),
        ))
        .unwrap();
        let watcher = ctl.watcher();
        ctl.files(42, &names(), Some(&dir()));
        assert_eq!(ctl.cmd(DOWN), None);
        let coming = Finished::Receiving {
            id: 42,
            entries: entries(7),
            got: 0,
            total: 7,
        };
        assert!(watcher(&coming), "the drag's: kept off the clipboard");
        assert!(matches!(lock(&calls)[..], [Call::Streamed(..)]));
        assert_eq!(injected.try_recv().unwrap(), DOWN);
        assert_eq!(ctl.cmd(UP), None);
        assert_eq!(injected.try_recv().unwrap(), UP);
        let part = Finished::Receiving {
            id: 42,
            entries: entries(7),
            got: 3,
            total: 7,
        };
        assert!(watcher(&part), "dropped, still coming: still the drag's");
        let other = Finished::Receiving {
            id: 43,
            entries: entries(7),
            got: 0,
            total: 7,
        };
        assert!(!watcher(&other), "another copy is not");
        assert!(watcher(&received(42)), "off the clipboard");
    }

    #[test]
    fn a_button_up_while_the_entries_are_awaited_drops_once_they_come() {
        let mut r = rig_with(streaming());
        let now = Instant::now();
        r.drag.files_at(42, &names(), Some(&dir()), now);
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert_eq!(r.drag.cmd(UP, now), None, "held, not a click");
        assert!(r.injected().is_empty());
        assert!(r.drag.active());
        assert!(r.replies().is_empty());
        r.drag.receiving(42, &entries(7), now);
        assert_eq!(r.injected(), [DOWN, UP], "in order, at once");
        assert_eq!(ids(&r), ["streamed", "dropped"]);
        assert!(!r.drag.active());
        assert!(r.drag.finished(&received(42)));
        assert!(r.replies().is_empty());
    }

    #[test]
    fn a_button_up_while_entries_never_come_waits_for_the_files() {
        for refuse_stream in [false, true] {
            let mut r = rig_with(FakeSink {
                refuse_stream,
                ..streaming()
            });
            let now = Instant::now();
            r.drag.files_at(42, &names(), Some(&dir()), now);
            assert_eq!(r.drag.cmd(DOWN, now), None);
            assert_eq!(r.drag.cmd(UP, now), None);
            let then = now + ENTRIES_WAIT;
            if refuse_stream {
                // The entries come, but the sink cannot take them.
                r.drag.receiving(42, &entries(7), now);
                assert_eq!(ids(&r), ["streamed", "begin"]);
            } else {
                r.drag.tick(then);
                assert_eq!(ids(&r), ["begin"]);
            }
            assert_eq!(r.injected(), [DOWN], "the up is held for the files");
            assert!(r.drag.active());
            assert!(r.drag.deadline().is_some());
            assert!(r.drag.finished(&received(42)));
            assert_eq!(r.injected(), [UP]);
            assert_eq!(r.calls().last(), Some(&Call::Dropped));
            assert!(r.replies().is_empty());
        }
    }

    #[test]
    fn buttons_while_the_entries_are_awaited_keep_their_order() {
        let right_down = Cmd::Button {
            button: BUTTON_RIGHT,
            down: true,
        };
        // Pressed twice: down, up, down. Then called off, or begun.
        for call_off in [false, true] {
            let mut r = rig_with(streaming());
            let now = Instant::now();
            r.drag.files_at(42, &names(), Some(&dir()), now);
            assert_eq!(r.drag.cmd(DOWN, now), None);
            assert_eq!(r.drag.cmd(UP, now), None);
            assert_eq!(r.drag.cmd(DOWN, now), None);
            assert_eq!(r.drag.cmd(right_down, now), None);
            assert!(r.injected().is_empty(), "none slips ahead");
            let all = [DOWN, UP, DOWN, right_down];
            if call_off {
                assert_eq!(r.drag.cmd(Cmd::Leave, now), Some(Cmd::Leave));
                assert_eq!(r.injected(), all[2..], "not those of the drag");
            } else {
                r.drag.receiving(42, &entries(7), now);
                assert_eq!(ids(&r), ["streamed", "dropped"]);
                assert_eq!(r.injected(), all);
            }
        }

        // An up without a press before it is no drag.
        let mut r = rig_with(streaming());
        let now = Instant::now();
        r.drag.files_at(42, &names(), Some(&dir()), now);
        assert_eq!(r.drag.cmd(UP, now), Some(UP));
        assert!(!r.drag.active());
        assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
    }

    /// Puts the buttons in and counts the leases out on each copy.
    struct LeaseHost {
        inject: Sender<Cmd>,
        out: Arc<Mutex<Vec<(u64, i32)>>>,
    }

    impl Host for LeaseHost {
        fn button(&self, button: u8, down: bool) {
            self.inject.button(button, down);
        }

        fn log(&self, args: fmt::Arguments<'_>) {
            eprintln!("{args}");
        }

        fn lease(&self, id: u64) -> Lease {
            let add = move |out: &Mutex<Vec<(u64, i32)>>, by: i32| {
                let mut out = lock(out);
                match out.iter_mut().find(|(i, _)| *i == id) {
                    Some((_, n)) => *n += by,
                    None => out.push((id, by)),
                }
            };
            add(&self.out, 1);
            let out = self.out.clone();
            Lease::new(Box::new(move || add(&out, -1)))
        }
    }

    #[test]
    fn a_copy_is_held_from_drag_files_until_the_core_and_the_sink_are_done_with_it() {
        let sink = FakeSink {
            press_after: true,
            ..FakeSink::default()
        };
        let (kept, calls) = (sink.kept.clone(), sink.calls.clone());
        let (inject, _injected) = mpsc::channel();
        let out: Arc<Mutex<Vec<(u64, i32)>>> = Arc::default();
        let leases = |id: u64| {
            lock(&out)
                .iter()
                .find(|(i, _)| *i == id)
                .map_or(0, |(_, n)| *n)
        };
        let mut d = Drag::new(
            Arc::new(Mutex::new(Box::new(sink))),
            LeaseHost {
                inject,
                out: out.clone(),
            },
            Box::new(|_| {}),
        );
        // Three folders and fifty files: one drag of the sink.
        let mut names: Vec<String> = (0..3).map(|i| format!("Folder {i}")).collect();
        names.extend((0..50).map(|i| format!("file {i}.txt")));
        d.files(42, &names, Some(&dir()));
        let begun: Vec<Call> = lock(&calls).clone();
        assert_eq!(
            begun,
            [Call::Begin(names.iter().map(|n| dir().join(n)).collect())]
        );
        assert_eq!(leases(42), 2, "the core's and the sink's");
        d.cmd(
            Cmd::Key {
                code: 1,
                down: true,
            },
            Instant::now(),
        );
        assert_eq!(leases(42), 1, "the sink's drag still runs");
        lock(&kept).clear();
        assert_eq!(leases(42), 0);

        // Cut off with a drag going on, and refused at once.
        d.files(43, &names, Some(&dir()));
        d.close();
        lock(&kept).clear();
        assert_eq!(leases(43), 0);
        d.files(44, &["../x".to_string()], Some(&dir()));
        assert_eq!(leases(44), 0);
        d.files(45, &names, None);
        assert_eq!(leases(45), 0);
    }

    /// A folder of its own under the temporary folder, removed with it.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let p = std::env::temp_dir().join(format!(
                "floe-dnd-{name}-{}-{:?}",
                std::process::id(),
                thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Scratch(p)
        }

        /// The folder copy `id` comes into, with `a.txt` in it.
        fn copy(&self, id: u64) -> PathBuf {
            let dir = self.0.join(clip::files::dir_name(id));
            std::fs::create_dir_all(dir.join("folder")).unwrap();
            std::fs::write(dir.join("a.txt"), b"alpha").unwrap();
            dir
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Whether `dir` is gone within a few seconds (it goes on a thread of
    /// its own).
    fn goes(dir: &Path) -> bool {
        let until = Instant::now() + Duration::from_secs(5);
        while dir.exists() && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        !dir.exists()
    }

    /// Whether `dir` is still there a little while later.
    fn stays(dir: &Path) -> bool {
        thread::sleep(Duration::from_millis(300));
        dir.exists()
    }

    fn received_in(id: u64, dir: &Path) -> Finished {
        Finished::Received {
            id,
            paths: vec![dir.join("a.txt"), dir.join("folder")],
        }
    }

    #[test]
    fn the_copy_of_a_drag_called_off_goes_once_it_is_in() {
        let t = Scratch::new("leftover-off");
        let dir = t.copy(42);
        let mut r = rig();
        let now = Instant::now();
        r.drag.files(42, &names(), Some(&dir));
        assert_eq!(r.drag.cmd(DOWN, now), None);
        let esc = Cmd::Key {
            code: KEY_ESC,
            down: true,
        };
        assert_eq!(r.drag.cmd(esc, now), Some(esc));
        assert_eq!(r.calls().last(), Some(&Call::Cancel));
        assert!(dir.exists(), "still coming");
        r.drag.finished(&received_in(42, &dir));
        assert!(goes(&dir), "nothing drops it");

        // Called off by the server once in: removed at once.
        let dir = t.copy(43);
        r.drag.files(43, &names(), Some(&dir));
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert!(r.drag.finished(&received_in(43, &dir)));
        assert!(stays(&dir), "the drag goes on");
        r.drag.server_cancel(43);
        assert!(goes(&dir));

        // In before its `DragFiles` came, then called off: at once.
        let dir = t.copy(44);
        assert!(!r.drag.finished(&received_in(44, &dir)));
        r.drag.files(44, &names(), Some(&dir));
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert_eq!(r.drag.cmd(esc, now), Some(esc));
        assert!(goes(&dir));
    }

    #[test]
    fn the_copy_of_a_streamed_drop_goes_once_its_target_let_go_of_it() {
        let t = Scratch::new("leftover-streamed");
        let dir = t.copy(42);
        let sink = streaming();
        let feed = sink.feed.clone();
        let mut r = rig_with(sink);
        let now = Instant::now();
        r.drag.files_at(42, &names(), Some(&dir), now);
        assert_eq!(r.drag.cmd(DOWN, now), None);
        r.drag.receiving(42, &entries(5), now);
        assert_eq!(r.drag.cmd(UP, now), None);
        assert_eq!(ids(&r), ["streamed", "dropped"]);
        assert!(r.drag.finished(&received_in(42, &dir)));
        // The target reads it through what keeps the feed (a mount).
        assert!(stays(&dir), "kept while read");
        lock(&feed).take();
        assert!(goes(&dir), "removed once read");
    }

    #[test]
    fn the_copy_of_a_drop_of_its_paths_stays_for_its_target() {
        let t = Scratch::new("leftover-plain");
        let dir = t.copy(42);
        let mut r = rig();
        let now = Instant::now();
        r.drag.files(42, &names(), Some(&dir));
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert!(r.drag.finished(&received_in(42, &dir)));
        assert_eq!(r.drag.cmd(UP, now), None);
        assert_eq!(r.calls().last(), Some(&Call::Dropped));
        assert!(stays(&dir), "its target reads the paths");
    }

    /// Records the copies removed instead of removing them.
    fn removals(r: &Rig) -> Arc<Mutex<Vec<u64>>> {
        let removed: Arc<Mutex<Vec<u64>>> = Arc::default();
        let to = removed.clone();
        lock(&r.drag.copies).remove = Arc::new(move |id, dir| {
            assert_eq!(dir, Path::new("/in").join(clip::files::dir_name(id)));
            lock(&to).push(id);
        });
        removed
    }

    /// Begins a drag of copy `id`, whose files are in, and lets go of it:
    /// the drop goes at once. Where to tell how it landed.
    fn plain_drop(r: &mut Rig, landing: &Mutex<Option<Landing>>, id: u64, now: Instant) -> Landing {
        let dir = Path::new("/in").join(clip::files::dir_name(id));
        r.drag.files(id, &names(), Some(&dir));
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert!(r.drag.finished(&received(id)));
        let l = lock(landing).take().expect("told where to tell");
        assert_eq!(r.drag.cmd(UP, now), None);
        assert_eq!(r.calls().last(), Some(&Call::Dropped));
        l
    }

    #[test]
    fn a_drag_handed_on_is_called_off_quietly_and_its_copy_left_alone() {
        let sink = FakeSink::default();
        let landing = sink.landing.clone();
        let mut r = rig_with(sink);
        let removed = removals(&r);
        let told = told(&r);
        let now = Instant::now();
        // Still coming.
        r.begin();
        r.drag.hand_on(42);
        assert!(!r.drag.active());
        assert_eq!(r.calls().last(), Some(&Call::Cancel));
        assert_eq!(r.replies(), [], "nobody is told");
        assert!(lock(&told).is_empty(), "not told as a drop not taken");
        // Nor its source: the side it went on to tells how it landed.
        lock(&landing).take().expect("begun").landed(false);
        assert!(r.landed().is_empty(), "its source is not told");
        assert!(!r.drag.finished(&received(42)), "not this core's");
        assert!(lock(&removed).is_empty());
        assert_eq!(r.drag.cmd(UP, now), Some(UP), "no drag holds the button");

        // In before it went on.
        let dir = Path::new("/in").join(clip::files::dir_name(43));
        r.drag.files(43, &names(), Some(&dir));
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert!(r.drag.finished(&received(43)));
        r.drag.hand_on(43);
        assert!(!r.drag.active());
        assert_eq!(r.replies(), []);
        assert!(r.landed().is_empty());
        assert!(lock(&told).is_empty());
        assert!(lock(&removed).is_empty(), "the copy is not removed here");

        // Called off the usual way: removed and told.
        let dir = Path::new("/in").join(clip::files::dir_name(44));
        r.drag.files(44, &names(), Some(&dir));
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert!(r.drag.finished(&received(44)));
        assert_eq!(r.drag.cmd(Cmd::Leave, now), Some(Cmd::Leave));
        assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 44 }]);
        assert_eq!(
            r.landed(),
            [Msg::DragLanded {
                transfer_id: 44,
                taken: false
            }]
        );
        assert_eq!(*lock(&removed), [44]);
    }

    #[test]
    fn a_drop_nothing_took_removes_its_copy_at_once() {
        let sink = FakeSink::default();
        let landing = sink.landing.clone();
        let mut r = rig_with(sink);
        let removed = removals(&r);
        let now = Instant::now();
        let l = plain_drop(&mut r, &landing, 42, now);
        assert!(lock(&removed).is_empty(), "its target may read it");
        l.landed(false);
        assert_eq!(*lock(&removed), [42]);

        // Told before the core let go of the button: once it did.
        r.drag.files(
            43,
            &names(),
            Some(&Path::new("/in").join(clip::files::dir_name(43))),
        );
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert!(r.drag.finished(&received(43)));
        lock(&landing).take().unwrap().landed(false);
        assert_eq!(*lock(&removed), [42]);
        assert_eq!(r.drag.cmd(UP, now), None);
        assert_eq!(*lock(&removed), [42, 43]);
    }

    #[test]
    fn a_drop_its_target_took_keeps_its_copy_for_a_while() {
        let sink = FakeSink::default();
        let landing = sink.landing.clone();
        let mut r = rig_with(sink);
        let removed = removals(&r);
        let now = Instant::now();
        let l = plain_drop(&mut r, &landing, 42, now);
        l.landed(true);
        assert!(lock(&removed).is_empty());
        let until = now + KEPT_AFTER_DROP;
        assert_eq!(r.drag.deadline(), Some(until));
        r.drag.tick(until - Duration::from_secs(1));
        assert!(lock(&removed).is_empty());
        r.drag.tick(until);
        assert_eq!(*lock(&removed), [42]);
        assert_eq!(r.drag.deadline(), None);

        // As long when the sink does not tell.
        let _ = plain_drop(&mut r, &landing, 43, now);
        assert_eq!(r.drag.deadline(), Some(until));
        r.drag.tick(until);
        assert_eq!(*lock(&removed), [42, 43]);
    }

    /// Records how the copies' drops were told ([`Notices`]): (id, taken,
    /// still coming).
    fn told(r: &Rig) -> Arc<Mutex<Vec<(u64, bool, bool)>>> {
        let told: Arc<Mutex<Vec<(u64, bool, bool)>>> = Arc::default();
        let to = told.clone();
        lock(&r.drag.copies).notices = Arc::new(move |id, taken, coming| {
            lock(&to).push((id, taken, coming));
        });
        told
    }

    #[test]
    fn a_streamed_copy_is_told_once_its_target_took_the_drop_and_never_else() {
        let sink = streaming();
        let landing = sink.landing.clone();
        let mut r = rig_with(sink);
        let told = told(&r);
        let now = Instant::now();
        let drag = |r: &mut Rig, id: u64| {
            r.drag.files_at(
                id,
                &names(),
                Some(&Path::new("/in").join(clip::files::dir_name(id))),
                now,
            );
            assert_eq!(r.drag.cmd(DOWN, now), None);
            r.drag.receiving(id, &entries(9), now);
            assert!(r.drag.active(), "its copy comes while the button is down");
        };

        drag(&mut r, 42);
        r.drag.receiving(42, &entries(9), now);
        assert!(lock(&told).is_empty(), "the button is still down");
        assert_eq!(r.drag.cmd(UP, now), None);
        assert!(lock(&told).is_empty(), "dropped, not taken yet");
        lock(&landing).take().unwrap().landed(true);
        assert_eq!(*lock(&told), [(42, true, true)]);

        // Let go where nothing takes files: the copy still coming is called
        // off, and nothing of it is told.
        drag(&mut r, 43);
        assert_eq!(r.drag.cmd(UP, now), None);
        lock(&landing).take().unwrap().landed(false);
        assert_eq!(lock(&told)[1..], [(43, false, true)]);

        // The same once it is in: nothing to call off.
        drag(&mut r, 44);
        assert!(r.drag.finished(&received(44)));
        assert_eq!(r.drag.cmd(UP, now), None);
        lock(&landing).take().unwrap().landed(false);
        assert_eq!(lock(&told)[2..], [(44, false, false)]);

        // Called off before the drop: Escape, coming back.
        drag(&mut r, 45);
        let esc = Cmd::Key {
            code: KEY_ESC,
            down: true,
        };
        assert_eq!(r.drag.cmd(esc, now), Some(esc));
        drag(&mut r, 46);
        assert_eq!(r.drag.cmd(Cmd::Leave, now), Some(Cmd::Leave));
        assert_eq!(lock(&told)[3..], [(45, false, true), (46, false, true)]);
        // The sink telling after: once.
        lock(&landing).take().unwrap().landed(true);
        assert_eq!(lock(&told).len(), 5);

        // A sink that lets go of where to tell without telling: taken.
        drag(&mut r, 47);
        assert_eq!(r.drag.cmd(UP, now), None);
        drop(lock(&landing).take());
        assert_eq!(lock(&told)[5..], [(47, true, true)]);
        assert!(r.replies().iter().all(|m| !matches!(m, Msg::DragCancel { transfer_id } if *transfer_id == 42 || *transfer_id == 47)));
    }

    #[test]
    fn the_source_hears_once_whether_the_drop_of_its_copy_was_taken() {
        let sink = streaming();
        let landing = sink.landing.clone();
        let mut r = rig_with(sink);
        let _told = told(&r);
        let now = Instant::now();
        for (id, took) in [(42, true), (43, false)] {
            r.drag.files_at(
                id,
                &names(),
                Some(&Path::new("/in").join(clip::files::dir_name(id))),
                now,
            );
            assert_eq!(r.drag.cmd(DOWN, now), None);
            r.drag.receiving(id, &entries(9), now);
            assert_eq!(r.drag.cmd(UP, now), None);
            assert!(r.landed().is_empty(), "not known before the sink tells");
            lock(&landing).take().unwrap().landed(took);
            assert_eq!(
                r.landed(),
                [Msg::DragLanded {
                    transfer_id: id,
                    taken: took
                }]
            );
        }

        // Called off before its drop: not taken, told at once.
        r.drag.files_at(
            44,
            &names(),
            Some(&Path::new("/in").join(clip::files::dir_name(44))),
            now,
        );
        assert_eq!(r.drag.cmd(DOWN, now), None);
        r.drag.receiving(44, &entries(9), now);
        assert_eq!(r.drag.cmd(Cmd::Leave, now), Some(Cmd::Leave));
        assert_eq!(
            r.landed(),
            [Msg::DragLanded {
                transfer_id: 44,
                taken: false
            }]
        );
        lock(&landing).take().unwrap().landed(true);
        assert!(r.landed().is_empty(), "once");
    }

    #[test]
    fn a_drop_that_waits_for_its_files_is_told_as_the_button_goes_up() {
        let sink = FakeSink::default();
        let landing = sink.landing.clone();
        let mut r = rig_with(sink);
        let told = told(&r);
        let now = Instant::now();
        r.drag.files(
            42,
            &names(),
            Some(&Path::new("/in").join(clip::files::dir_name(42))),
        );
        assert_eq!(r.drag.cmd(DOWN, now), None);
        r.drag.receiving(42, &entries(9), now);
        assert!(lock(&told).is_empty(), "the button is still down");
        assert_eq!(r.drag.cmd(UP, now), None, "held");
        assert_eq!(*lock(&told), [(42, true, true)]);
        assert!(r.drag.finished(&received(42)));
        lock(&landing).take().unwrap().landed(false);
        assert_eq!(lock(&told).len(), 1, "told already");

        // Called off while it waits: its end is told, as before.
        r.drag.files(
            43,
            &names(),
            Some(&Path::new("/in").join(clip::files::dir_name(43))),
        );
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert_eq!(r.drag.cmd(UP, now), None);
        r.drag.server_cancel(43);
        assert_eq!(lock(&told)[1..], [(43, true, true)]);

        // In before the button went up: told at the drop.
        r.drag.files(
            44,
            &names(),
            Some(&Path::new("/in").join(clip::files::dir_name(44))),
        );
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert!(r.drag.finished(&received(44)));
        assert_eq!(lock(&told).len(), 2);
        assert_eq!(r.drag.cmd(UP, now), None);
        assert_eq!(lock(&told)[2..], [(44, true, false)]);

        // Refused as it came: never.
        r.drag.files(
            45,
            &["../x".into()],
            Some(&Path::new("/in").join(clip::files::dir_name(45))),
        );
        assert_eq!(lock(&told)[3..], [(45, false, true)]);
    }

    #[test]
    fn a_drop_that_would_wait_where_nothing_takes_files_is_called_off() {
        let sink = FakeSink::default();
        let taking = sink.taking.clone();
        let mut r = rig_with(sink);
        let told = told(&r);
        let now = Instant::now();
        for (id, takes) in [(42, Some(true)), (43, None)] {
            *lock(&taking) = takes;
            r.drag.files(
                id,
                &names(),
                Some(&Path::new("/in").join(clip::files::dir_name(id))),
            );
            assert_eq!(r.drag.cmd(DOWN, now), None);
            assert_eq!(r.drag.cmd(UP, now), None, "waits for the files");
            assert!(r.drag.active());
            r.drag.server_cancel(id);
        }
        r.injected();

        *lock(&taking) = Some(false);
        r.drag.files(
            44,
            &names(),
            Some(&Path::new("/in").join(clip::files::dir_name(44))),
        );
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert_eq!(r.injected(), [DOWN]);
        assert_eq!(r.drag.cmd(UP, now), Some(UP), "goes on after the cancel");
        assert!(!r.drag.active());
        assert_eq!(r.calls().last(), Some(&Call::Cancel));
        assert_eq!(r.drag.deadline(), None, "nothing waits");
        assert!(r.replies().contains(&Msg::DragCancel { transfer_id: 44 }));
        assert_eq!(
            lock(&told)[2..],
            [(44, false, true)],
            "not told, called off"
        );
    }

    #[test]
    fn the_thread_of_a_drag_tells_its_landing_whichever_comes_first() {
        let sink = FakeSink::default();
        let landing = sink.landing.clone();
        let mut r = rig_with(sink);
        let removed = removals(&r);
        let now = Instant::now();
        let off = Arc::new(AtomicBool::new(false));
        // The thread knew first, and nothing took the drop.
        let l = plain_drop(&mut r, &landing, 42, now);
        let k = Kept::default();
        let o = off.clone();
        k.if_not_taken(Box::new(move || o.store(true, Ordering::Release)));
        k.landed(false);
        assert!(off.load(Ordering::Acquire), "its mount goes");
        k.landed(true);
        assert!(lock(&removed).is_empty());
        k.landing(l);
        assert_eq!(*lock(&removed), [42]);

        // Told where first; its target took it.
        let l = plain_drop(&mut r, &landing, 43, now);
        let k = Kept::default();
        k.landing(l);
        k.landed(true);
        let o = off.clone();
        off.store(false, Ordering::Release);
        k.if_not_taken(Box::new(move || o.store(true, Ordering::Release)));
        assert!(!off.load(Ordering::Acquire));
        assert_eq!(*lock(&removed), [42], "kept for its target");
        r.drag.tick(now + KEPT_AFTER_DROP);
        assert_eq!(*lock(&removed), [42, 43]);
    }

    /// A sink whose `begin` waits, after telling, until told how it went.
    struct SlowSink {
        fake: FakeSink,
        began: Sender<()>,
        go: Receiver<Result<(), String>>,
    }

    impl DragSink for SlowSink {
        fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
            let _ = self.began.send(());
            self.go.recv_timeout(THREAD_WAIT).unwrap()?;
            self.fake.begin(paths)
        }

        fn begin_streamed(&mut self, paths: Vec<PathBuf>, feed: Arc<Feed>) -> Result<(), String> {
            let _ = self.began.send(());
            self.go.recv_timeout(THREAD_WAIT).unwrap()?;
            self.fake.begin_streamed(paths, feed)
        }

        fn streams(&self) -> bool {
            self.fake.streams
        }

        fn press_after_begin(&self) -> bool {
            self.fake.press_after
        }

        fn left_only(&self) -> bool {
            self.fake.left_only
        }

        fn cancel(&mut self) {
            self.fake.cancel();
        }

        fn cancelling(&mut self) -> Option<Receiver<()>> {
            self.fake.cancelling()
        }

        fn watch(&mut self, off: Arc<AtomicBool>) {
            self.fake.watch(off);
        }

        fn dropped(&mut self) {
            self.fake.dropped();
        }

        fn pressed(&mut self, button: u8) {
            self.fake.pressed(button);
        }

        fn taking(&self) -> Option<bool> {
            self.fake.taking()
        }

        fn ending(&mut self) -> Option<Receiver<()>> {
            self.fake.ending()
        }

        fn starting(&mut self) -> Option<Receiver<()>> {
            self.fake.starting()
        }
    }

    /// Where the cursor is in [`LateHost`].
    type Cursor = Arc<Mutex<Option<Spot>>>;

    /// Tells the buttons put in, and whether late; those late ones, and
    /// their end (`None`), with where each was made too.
    #[derive(Clone)]
    struct LateHost {
        put: Sender<(Cmd, bool)>,
        placed: Sender<Option<(Cmd, Option<Spot>)>>,
        cursor: Cursor,
        /// The presses do not get through.
        blocks: Arc<AtomicBool>,
        /// Whether the core holds its lease on a drag.
        leased: Arc<AtomicBool>,
        /// Whether the leaving waits for a drop, and whether the cursor left
        /// after it.
        leaves: Arc<AtomicBool>,
        gone: Arc<AtomicBool>,
    }

    impl Host for LateHost {
        fn button(&self, button: u8, down: bool) {
            let _ = self.put.send((Cmd::Button { button, down }, false));
        }

        fn got_through(&self) -> bool {
            !self.blocks.load(Ordering::SeqCst)
        }

        fn place(&self) -> Option<Spot> {
            *lock(&self.cursor)
        }

        fn late_button(&self, button: u8, down: bool, at: Option<Spot>) {
            let c = Cmd::Button { button, down };
            let _ = self.put.send((c, true));
            let _ = self.placed.send(Some((c, at)));
        }

        fn late_over(&self) {
            let _ = self.placed.send(None);
        }

        fn leaves_after_drop(&self) -> bool {
            self.leaves.load(Ordering::SeqCst)
        }

        fn leave(&self) {
            self.gone.store(true, Ordering::SeqCst);
        }

        fn drag_lease(&self, _id: u64) -> Lease {
            self.leased.store(true, Ordering::Release);
            let leased = self.leased.clone();
            Lease::new(Box::new(move || leased.store(false, Ordering::Release)))
        }

        fn log(&self, args: fmt::Arguments<'_>) {
            eprintln!("{args}");
        }
    }

    struct Apart {
        ctl: DragCtl,
        beginner: Beginner,
        calls: Arc<Mutex<Vec<Call>>>,
        began: Receiver<()>,
        go: Sender<Result<(), String>>,
        injected: Receiver<(Cmd, bool)>,
        placed: Receiver<Option<(Cmd, Option<Spot>)>>,
        cursor: Cursor,
        blocks: Arc<AtomicBool>,
        leaves: Arc<AtomicBool>,
        gone: Arc<AtomicBool>,
        leased: Arc<AtomicBool>,
        replies: Receiver<Msg>,
        off: Arc<Mutex<Arc<AtomicBool>>>,
    }

    fn apart(streams: bool, press_after: bool) -> Apart {
        apart_with(FakeSink {
            streams,
            press_after,
            ..FakeSink::default()
        })
    }

    /// One whose first drag goes on after its drop until the sender goes.
    fn apart_ending() -> (Apart, Sender<()>) {
        let (over, ending) = mpsc::channel();
        let a = apart_with(FakeSink {
            press_after: true,
            ending: Arc::new(Mutex::new(Some(ending))),
            ..FakeSink::default()
        });
        (a, over)
    }

    fn apart_with(fake: FakeSink) -> Apart {
        let (calls, off) = (fake.calls.clone(), fake.off.clone());
        let (began_tx, began) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        let sink: SharedSink = Arc::new(Mutex::new(Box::new(SlowSink {
            fake,
            began: began_tx,
            go: go_rx,
        })));
        let beginner = Beginner::start(sink).unwrap();
        let (put, injected) = mpsc::channel();
        let (placed_tx, placed) = mpsc::channel();
        let cursor = Cursor::default();
        let leased = Arc::new(AtomicBool::new(false));
        let (leaves, gone) = <(Arc<AtomicBool>, Arc<AtomicBool>)>::default();
        let blocks = Arc::new(AtomicBool::new(false));
        let (reply_tx, replies) = mpsc::channel();
        let mut drag = Drag::new(
            beginner.sink().clone(),
            LateHost {
                put,
                placed: placed_tx,
                cursor: cursor.clone(),
                blocks: blocks.clone(),
                leased: leased.clone(),
                leaves: leaves.clone(),
                gone: gone.clone(),
            },
            replying(reply_tx, mpsc::channel().0),
        )
        .removing(Arc::new(|_, _| {}))
        .apart(&beginner);
        // Not those of the computer the tests run on, which may be busy.
        drag.cpu = idle_cpu;
        Apart {
            ctl: DragCtl::start(drag).unwrap(),
            beginner,
            calls,
            began,
            go,
            injected,
            placed,
            cursor,
            blocks,
            leased,
            leaves,
            gone,
            replies,
            off,
        }
    }

    impl Apart {
        /// A button made at `x`, held back.
        fn held(&self, c: Cmd, x: i32) {
            *lock(&self.cursor) = spot(x);
            assert_eq!(self.ctl.cmd(c), None, "{c:?} at {x}");
        }

        fn placed(&self) -> Vec<Option<(Cmd, Option<Spot>)>> {
            self.placed.try_iter().collect()
        }

        /// `DragFiles` and the press; returns with `begin` going on.
        fn begin(&self) {
            self.ctl.files(42, &names(), Some(&dir()));
            assert_eq!(self.ctl.cmd(DOWN), None);
            self.began.recv_timeout(THREAD_WAIT).unwrap();
        }

        /// Waits until the beginner is done with what it was given.
        fn settled(&self) {
            let deadline = Instant::now() + THREAD_WAIT;
            loop {
                let going = lock(&self.ctl.shared.drag).beginning.is_some();
                let free = self.beginner.sink.try_lock().is_ok();
                if free && !going {
                    return;
                }
                assert!(Instant::now() < deadline, "still beginning");
                thread::sleep(Duration::from_millis(1));
            }
        }

        /// Waits until no button is held back: [`HeldBack::now`] is true too
        /// while a thread of the drag has it locked.
        fn holds_nothing_back(&self) {
            let deadline = Instant::now() + THREAD_WAIT;
            while self.ctl.held_back().now() {
                assert!(Instant::now() < deadline, "still held back");
                thread::sleep(Duration::from_millis(1));
            }
        }

        /// Waits until the drag dropped last is over.
        fn ended_drop(&self) {
            let deadline = Instant::now() + THREAD_WAIT;
            while lock(&self.ctl.shared.drag).ending.is_some() {
                assert!(Instant::now() < deadline, "still ending");
                thread::sleep(Duration::from_millis(1));
            }
        }

        /// Waits until the sink is asked to end a drag.
        fn cancelled(&self) {
            let deadline = Instant::now() + THREAD_WAIT;
            while !lock(&self.calls).contains(&Call::Cancel) {
                assert!(Instant::now() < deadline, "not called off");
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn injected(&self) -> Vec<(Cmd, bool)> {
            self.injected.try_iter().collect()
        }

        fn ended(&self) -> Vec<&'static str> {
            let calls = lock(&self.calls);
            calls
                .iter()
                .map(|c| match c {
                    Call::Begin(_) => "begin",
                    Call::Streamed(..) => "streamed",
                    Call::Cancel => "cancel",
                    Call::Dropped => "dropped",
                })
                .collect()
        }
    }

    const KEY: Cmd = Cmd::Key {
        code: 30,
        down: true,
    };
    const ESC: Cmd = Cmd::Key {
        code: KEY_ESC,
        down: true,
    };
    const RIGHT_DOWN: Cmd = Cmd::Button {
        button: BUTTON_RIGHT,
        down: true,
    };

    #[test]
    fn input_goes_on_while_a_drag_begins_and_its_buttons_keep_their_order() {
        let a = apart(false, true);
        let started = Instant::now();
        a.begin();
        assert_eq!(a.ctl.cmd(KEY), Some(KEY));
        assert_eq!(a.ctl.cmd(Cmd::Other), Some(Cmd::Other));
        assert_eq!(a.ctl.cmd(UP), None);
        assert!((a.ctl.watcher())(&received(42)));
        assert!(started.elapsed() < THREAD_WAIT / 2);
        assert!(a.injected().is_empty(), "the press waits for the window");
        a.go.send(Ok(())).unwrap();
        a.settled();
        assert_eq!(a.injected(), [(DOWN, false), (UP, true)]);
        assert_eq!(a.ended(), ["begin", "dropped"]);
        assert!(a.ctl.idle());
        assert!(a.replies.try_recv().is_err());
    }

    #[test]
    fn a_click_right_after_a_drop_waits_for_the_drag_to_end() {
        let (a, over) = apart_ending();
        a.begin();
        a.held(UP, 3);
        a.held(DOWN, 9);
        assert!((a.ctl.watcher())(&received(42)));
        a.go.send(Ok(())).unwrap();
        a.settled();
        // The drop goes at once, the click made while the drag began does
        // not, nor does its button-up that comes now; the rest goes on.
        assert_eq!(a.injected(), [(DOWN, false), (UP, true)]);
        assert_eq!(a.ended(), ["begin", "dropped"]);
        a.held(UP, 11);
        assert_eq!(a.ctl.cmd(Cmd::Other), Some(Cmd::Other));
        assert_eq!(a.ctl.cmd(KEY), Some(KEY));
        assert!(a.injected().is_empty(), "the drag is not over");
        assert_eq!(a.placed(), [Some((UP, spot(3))), None]);
        drop(over);
        a.ended_drop();
        assert_eq!(a.injected(), [(DOWN, true), (UP, true)]);
        assert_eq!(
            a.placed(),
            [Some((DOWN, spot(9))), Some((UP, spot(11))), None]
        );
        assert!(a.ctl.idle());
        assert_eq!(a.ctl.cmd(DOWN), Some(DOWN));
    }

    #[test]
    fn a_drag_that_does_not_end_holds_the_buttons_back_only_for_so_long() {
        for how in ["late", "leave", "enter", "disconnected", "next drag"] {
            let (a, over) = apart_ending();
            a.begin();
            assert!((a.ctl.watcher())(&received(42)), "{how}");
            a.go.send(Ok(())).unwrap();
            a.settled();
            assert_eq!(a.ctl.cmd(UP), None, "{how}");
            assert_eq!(a.injected(), [(DOWN, false), (UP, false)], "{how}");
            a.held(DOWN, 9);
            match how {
                "late" => {
                    let until = lock(&a.ctl.shared.drag).deadline().unwrap();
                    assert!(until <= Instant::now() + END_WAIT);
                    a.ctl.shared.with(|d| d.tick(until));
                }
                "leave" => assert_eq!(a.ctl.cmd(Cmd::Leave), Some(Cmd::Leave)),
                "enter" => assert_eq!(a.ctl.cmd(ENTER), Some(ENTER)),
                "disconnected" => {
                    assert_eq!(a.ctl.cmd(Cmd::Disconnected), Some(Cmd::Disconnected));
                }
                _ => a.ctl.files(43, &names(), Some(&dir())),
            }
            assert_eq!(a.injected(), [(DOWN, true)], "{how}");
            assert!(lock(&a.ctl.shared.drag).ending.is_none(), "{how}");
            drop(over);
        }
    }

    /// One whose drag of copy 42 goes on, its press in, and refuses its drop
    /// once called off when the sender tells.
    fn apart_refusing(taking: Option<bool>) -> (Apart, Sender<()>) {
        let (refuse, refused) = mpsc::channel();
        let a = apart_with(FakeSink {
            press_after: true,
            taking: Arc::new(Mutex::new(taking)),
            refused: Arc::new(Mutex::new(Some(refused))),
            ..FakeSink::default()
        });
        a.begin();
        a.go.send(Ok(())).unwrap();
        a.settled();
        assert_eq!(a.injected(), [(DOWN, false)]);
        (a, refuse)
    }

    #[test]
    fn input_goes_on_while_a_drag_called_off_refuses_its_drop() {
        for how in ["files", "escape", "server", "nothing takes it"] {
            let (a, refuse) = apart_refusing((how == "nothing takes it").then_some(false));
            let started = Instant::now();
            match how {
                "files" => {
                    assert_eq!(a.ctl.cmd(UP), None);
                    assert!((a.ctl.watcher())(&failed(42)));
                }
                "escape" => {
                    assert_eq!(a.ctl.cmd(ESC), Some(ESC));
                    assert_eq!(a.ctl.cmd(UP), None, "{how}");
                }
                "server" => {
                    assert_eq!(a.ctl.cmd(UP), None);
                    a.ctl.server_cancel(42);
                }
                _ => assert_eq!(a.ctl.cmd(UP), None, "{how}"),
            }
            assert_eq!(a.ctl.cmd(KEY), Some(KEY), "{how}");
            assert_eq!(a.ctl.cmd(Cmd::Other), Some(Cmd::Other), "{how}");
            let took = started.elapsed();
            assert!(took < CANCEL_WAIT / 2, "{how}: {took:?}");
            a.held(DOWN, 9);
            a.held(UP, 11);
            assert!(a.injected().is_empty(), "{how}: it could drop still");
            assert!(a.leased.load(Ordering::Acquire), "{how}: a button is down");
            refuse.send(()).unwrap();
            a.ended_drop();
            let put = [(UP, true), (DOWN, true), (UP, true)];
            assert_eq!(a.injected(), put, "{how}");
            assert_eq!(a.ended(), ["begin", "cancel"], "{how}");
            assert!(a.ctl.idle(), "{how}");
            assert!(!a.leased.load(Ordering::Acquire), "{how}");
        }
    }

    #[test]
    fn what_lets_buttons_go_waits_until_a_drag_called_off_refuses_its_drop() {
        // Whether the drag is called off before, its button-up held back.
        for (how, before) in [
            ("leave", false),
            ("leave", true),
            ("enter", false),
            ("enter", true),
            ("disconnected", false),
            ("disconnected", true),
            ("next drag", false),
            ("next drag", true),
            ("close", true),
        ] {
            let (a, refuse) = apart_refusing(None);
            assert_eq!(a.ctl.cmd(UP), None);
            if before {
                assert!((a.ctl.watcher())(&failed(42)));
            }
            let Apart {
                ctl,
                injected,
                calls,
                ..
            } = &a;
            let shared = ctl.shared.clone();
            let (done_tx, done) = mpsc::channel();
            thread::scope(|s| {
                s.spawn(|| {
                    match how {
                        "leave" => assert_eq!(ctl.cmd(Cmd::Leave), Some(Cmd::Leave)),
                        "enter" => assert_eq!(ctl.cmd(ENTER), Some(ENTER)),
                        "disconnected" => {
                            assert_eq!(ctl.cmd(Cmd::Disconnected), Some(Cmd::Disconnected));
                        }
                        "next drag" => ctl.files(43, &names(), Some(&dir())),
                        _ => ctl.close(),
                    }
                    let _ = done_tx.send(());
                });
                let deadline = Instant::now() + THREAD_WAIT;
                while !lock(calls).contains(&Call::Cancel) {
                    assert!(Instant::now() < deadline, "{how}: not called off");
                    thread::sleep(Duration::from_millis(1));
                }
                thread::sleep(Duration::from_millis(50));
                assert!(done.try_recv().is_err(), "{how} {before}: did not wait");
                assert!(shared.drag.try_lock().is_ok(), "{how} {before}: locked");
                assert!(injected.try_recv().is_err(), "{how} {before}");
                refuse.send(()).unwrap();
                done.recv_timeout(THREAD_WAIT).unwrap();
            });
            assert_eq!(a.injected(), [(UP, true)], "{how} {before}");
        }
    }

    #[test]
    fn a_drag_called_off_as_it_began_keeps_its_button_up_out() {
        for cmd in [ESC, Cmd::Leave, ENTER, Cmd::Disconnected] {
            let (refuse, refused) = mpsc::channel();
            let a = apart_with(FakeSink {
                press_after: true,
                refused: Arc::new(Mutex::new(Some(refused))),
                ..FakeSink::default()
            });
            a.begin();
            assert_eq!(a.ctl.cmd(UP), None);
            {
                // Its `begin` returns, the core not told yet.
                let mut d = lock(&a.ctl.shared.drag);
                let stage = d.beginning.as_ref().unwrap().stage.clone();
                a.go.send(Ok(())).unwrap();
                let deadline = Instant::now() + THREAD_WAIT;
                while *lock(&stage) != Stage::Over {
                    assert!(Instant::now() < deadline, "{cmd:?}: still beginning");
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(d.cmd(cmd, Instant::now()), Some(cmd));
                assert!(d.ending.is_some(), "{cmd:?}");
            }
            refuse.send(()).unwrap();
            a.ended_drop();
            assert!(a.injected().is_empty(), "{cmd:?}: its press did not go in");
            assert_eq!(a.ended(), ["begin", "cancel"], "{cmd:?}");
        }
    }

    #[test]
    fn a_drag_called_off_as_it_began_is_forgotten_once_the_cursor_is_gone() {
        for cmd in [Cmd::Leave, ENTER, Cmd::Disconnected] {
            let (refuse, refused) = mpsc::channel();
            let a = apart_with(FakeSink {
                press_after: true,
                refused: Arc::new(Mutex::new(Some(refused))),
                ..FakeSink::default()
            });
            a.begin();
            {
                // Its `begin` returns, the core not told yet.
                let mut d = lock(&a.ctl.shared.drag);
                let stage = d.beginning.as_ref().unwrap().stage.clone();
                a.go.send(Ok(())).unwrap();
                let deadline = Instant::now() + THREAD_WAIT;
                while *lock(&stage) != Stage::Over {
                    assert!(Instant::now() < deadline, "{cmd:?}: still beginning");
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(d.cmd(cmd, Instant::now()), Some(cmd));
            }
            refuse.send(()).unwrap();
            a.ended_drop();
            let refused = lock(&a.ctl.shared.drag).refused;
            assert_eq!(refused, None, "{cmd:?}: no button-up comes for it");
        }
    }

    #[test]
    fn a_drag_that_never_refuses_its_drop_holds_the_buttons_back_only_for_so_long() {
        for how in ["tick", "leave"] {
            let (a, refuse) = apart_refusing(None);
            assert_eq!(a.ctl.cmd(ESC), Some(ESC));
            assert_eq!(a.ctl.cmd(UP), None, "{how}");
            let until = lock(&a.ctl.shared.drag).deadline().unwrap();
            assert!(until <= Instant::now() + CANCEL_WAIT, "{how}");
            if how == "tick" {
                a.ctl.shared.with(|d| d.tick(until));
            } else {
                assert_eq!(a.ctl.cmd(Cmd::Leave), Some(Cmd::Leave));
                assert!(Instant::now() >= until);
            }
            assert_eq!(a.injected(), [(UP, true)], "{how}");
            assert!(a.ctl.idle(), "{how}");
            drop(refuse);
        }
    }

    #[test]
    fn a_streamed_drag_let_go_of_while_it_begins_drops_once_begun() {
        let a = apart(true, true);
        let coming = Finished::Receiving {
            id: 42,
            entries: entries(7),
            got: 0,
            total: 7,
        };
        assert!(!(a.ctl.watcher())(&coming));
        a.begin();
        assert_eq!(a.ctl.cmd(UP), None);
        a.go.send(Ok(())).unwrap();
        a.settled();
        assert_eq!(a.injected(), [(DOWN, false), (UP, true)]);
        assert_eq!(a.ended(), ["streamed", "dropped"]);
        assert!((a.ctl.watcher())(&received(42)), "the drop reads it");

        // Not streamed after all: its drop waits for the files.
        assert!(!(a.ctl.watcher())(&Finished::Receiving {
            id: 43,
            entries: entries(7),
            got: 0,
            total: 7,
        }));
        a.ctl.files(43, &names(), Some(&dir()));
        assert_eq!(a.ctl.cmd(DOWN), None);
        assert_eq!(a.ctl.cmd(UP), None);
        a.go.send(Err("no mount".into())).unwrap();
        a.go.send(Ok(())).unwrap();
        a.settled();
        assert_eq!(a.injected(), [(DOWN, false)]);
        assert!((a.ctl.watcher())(&received(43)));
        assert_eq!(a.injected(), [(UP, false)]);
        assert_eq!(a.ended()[2..], ["begin", "dropped"]);
    }

    #[test]
    fn a_drag_called_off_while_it_begins_leaves_no_button_down() {
        // How it ends, whether the button is up by then, and whether the
        // server is told.
        let ends: [(&str, bool, bool); 7] = [
            ("escape", false, true),
            ("escape", true, true),
            ("leave", false, true),
            ("leave", true, true),
            ("disconnected", false, false),
            ("server", true, false),
            ("late", false, true),
        ];
        for (how, up, told) in ends {
            let a = apart(false, true);
            a.begin();
            if up {
                assert_eq!(a.ctl.cmd(UP), None, "{how}");
            }
            match how {
                "escape" => assert_eq!(a.ctl.cmd(ESC), Some(ESC)),
                "leave" => assert_eq!(a.ctl.cmd(Cmd::Leave), Some(Cmd::Leave)),
                "disconnected" => {
                    assert_eq!(a.ctl.cmd(Cmd::Disconnected), Some(Cmd::Disconnected));
                }
                "server" => a.ctl.server_cancel(42),
                _ => {
                    let until = lock(&a.ctl.shared.drag).deadline().unwrap();
                    a.ctl.shared.with(|d| d.tick(until));
                }
            }
            let off = Instant::now();
            assert_eq!(a.replies.try_recv().is_ok(), told, "{how}");
            if !up && matches!(how, "escape" | "late") {
                assert_eq!(a.ctl.cmd(UP), None, "{how}: its press did not go in");
            }
            // The next click goes in whole, though not while the old drag
            // still begins: the window that drag starts from may be under
            // the cursor already, and the click would drop its files.
            assert_eq!(a.ctl.cmd(DOWN), None, "{how}");
            assert_eq!(a.ctl.cmd(UP), None, "{how}");
            assert!(a.injected().is_empty(), "{how}");
            a.go.send(Ok(())).unwrap();
            a.ended_drop();
            assert!(off.elapsed() < CANCEL_WAIT, "{how}");
            assert_eq!(a.injected(), [(DOWN, true), (UP, true)], "{how}");
            assert_eq!(a.ended(), ["begin", "cancel"], "{how}");
            // And so does the next drag.
            a.begin();
            a.go.send(Ok(())).unwrap();
            a.settled();
            assert_eq!(a.injected(), [(DOWN, false)], "{how}");
            assert_eq!(a.ended()[2..], ["begin"], "{how}");
        }
    }

    /// One whose drag of copy 42, still beginning, was called off with
    /// Escape, its button up; it refuses its drop when the sender tells.
    fn apart_called_off_beginning() -> (Apart, Sender<()>) {
        let (refuse, refused) = mpsc::channel();
        let a = apart_with(FakeSink {
            press_after: true,
            refused: Arc::new(Mutex::new(Some(refused))),
            ..FakeSink::default()
        });
        a.begin();
        assert_eq!(a.ctl.cmd(ESC), Some(ESC));
        assert_eq!(a.ctl.cmd(UP), None, "its press did not go in");
        (a, refuse)
    }

    /// Nothing of it is left to drop where the user clicks next.
    #[test]
    fn a_drag_whose_press_does_not_get_through_is_called_off() {
        for up in [false, true] {
            let (_follows, starting) = mpsc::channel::<()>();
            let a = apart_with(FakeSink {
                press_after: true,
                starting: Arc::new(Mutex::new(Some(starting))),
                ..FakeSink::default()
            });
            a.blocks.store(true, Ordering::SeqCst);
            a.begin();
            if up {
                a.held(UP, 8);
            }
            a.go.send(Ok(())).unwrap();
            let press = a.injected.recv_timeout(THREAD_WAIT).unwrap();
            assert_eq!(press, (DOWN, false), "{up}");
            a.cancelled();
            a.ended_drop();
            assert_eq!(a.ended(), ["begin", "cancel"], "{up}");
            let told = a.replies.recv_timeout(THREAD_WAIT).unwrap();
            assert_eq!(told, Msg::DragCancel { transfer_id: 42 });
            if !up {
                assert_eq!(a.ctl.cmd(UP), None, "its press did not go in");
            }
            assert!(a.injected().is_empty(), "{up}");
            // The clicks after it are the user's own.
            assert_eq!(a.ctl.cmd(RIGHT_DOWN), Some(RIGHT_DOWN), "{up}");
        }
    }

    #[test]
    fn a_drop_waits_for_its_drag_to_follow_the_mouse() {
        for how in ["follows", "called off", "left"] {
            let (follows, starting) = mpsc::channel::<()>();
            let a = apart_with(FakeSink {
                press_after: true,
                starting: Arc::new(Mutex::new(Some(starting))),
                ..FakeSink::default()
            });
            a.begin();
            a.held(UP, 8);
            assert!((a.ctl.watcher())(&received(42)), "{how}");
            a.go.send(Ok(())).unwrap();
            let press = a.injected.recv_timeout(THREAD_WAIT).unwrap();
            assert_eq!(press, (DOWN, false), "{how}");
            // The mouse goes on, and clicks.
            a.held(DOWN, 30);
            a.held(UP, 31);
            assert_eq!(a.ctl.cmd(KEY), Some(KEY), "{how}");
            assert!(a.injected().is_empty(), "{how}");
            assert!(a.ctl.held_back().now(), "{how}");
            match how {
                "follows" => drop(follows),
                "called off" => a.ctl.server_cancel(42),
                _ => assert_eq!(a.ctl.cmd(Cmd::Leave), Some(Cmd::Leave)),
            }
            a.settled();
            a.ended_drop();
            let late = [(UP, true), (DOWN, true), (UP, true)];
            assert_eq!(a.injected(), late, "{how}");
            let at = [(UP, spot(8)), (DOWN, spot(30)), (UP, spot(31))];
            let at: Vec<_> = at.into_iter().map(Some).chain([None]).collect();
            assert_eq!(a.placed(), at, "{how}");
            let end = if how == "follows" {
                "dropped"
            } else {
                "cancel"
            };
            assert_eq!(a.ended(), ["begin", end], "{how}");
            a.holds_nothing_back();
        }
    }

    #[test]
    fn a_press_after_its_drag_began_has_the_drop_wait_too() {
        for called_off in [false, true] {
            let (follows, starting) = mpsc::channel::<()>();
            let a = apart_with(FakeSink {
                press_after: true,
                starting: Arc::new(Mutex::new(Some(starting))),
                ..FakeSink::default()
            });
            a.ctl.files(42, &names(), Some(&dir()));
            a.began.recv_timeout(THREAD_WAIT).unwrap();
            assert!((a.ctl.watcher())(&received(42)));
            a.go.send(Ok(())).unwrap();
            a.settled();
            a.holds_nothing_back();
            assert_eq!(a.ctl.cmd(DOWN), Some(DOWN), "its press goes in now");
            a.held(UP, 8);
            assert!(a.injected().is_empty(), "the drag does not follow yet");
            if called_off {
                a.ctl.server_cancel(42);
            } else {
                drop(follows);
            }
            a.settled();
            a.ended_drop();
            assert_eq!(a.injected(), [(UP, true)]);
            let end = if called_off { "cancel" } else { "dropped" };
            assert_eq!(a.ended(), ["begin", end]);
        }
    }

    #[test]
    fn a_drop_made_before_the_cursor_left_still_goes_in_where_that_can_be() {
        for when in ["begins", "starts", "called off"] {
            let (follows, starting) = mpsc::channel::<()>();
            let a = apart_with(FakeSink {
                press_after: true,
                starting: Arc::new(Mutex::new(Some(starting))),
                ..FakeSink::default()
            });
            a.leaves.store(true, Ordering::SeqCst);
            let leave = |now: &str| {
                if when == now {
                    assert_eq!(a.ctl.cmd(Cmd::Leave), None, "{when}");
                    // Not made on this screen any more.
                    assert_eq!(a.ctl.cmd(DOWN), None, "{when}");
                    assert_eq!(a.ctl.cmd(UP), None, "{when}");
                }
            };
            a.begin();
            a.held(UP, 8);
            leave("begins");
            assert!((a.ctl.watcher())(&received(42)), "{when}");
            a.go.send(Ok(())).unwrap();
            let press = a.injected.recv_timeout(THREAD_WAIT).unwrap();
            assert_eq!(press, (DOWN, false), "{when}");
            leave("starts");
            leave("called off");
            assert!(!a.gone.load(Ordering::SeqCst), "{when}");
            if when == "called off" {
                a.ctl.server_cancel(42);
                a.ended_drop();
                assert_eq!(a.ended(), ["begin", "cancel"], "{when}");
            } else {
                drop(follows);
                a.settled();
                assert_eq!(a.ended(), ["begin", "dropped"], "{when}");
            }
            assert_eq!(a.injected(), [(UP, true)], "{when}");
            assert_eq!(a.placed()[0], Some((UP, spot(8))), "{when}");
            let deadline = Instant::now() + THREAD_WAIT;
            while !a.gone.load(Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "{when}");
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// The processors were busy, or idle, since they were asked last.
    fn busy_cpu() -> Option<Cpu> {
        Some(Cpu {
            idle: 0,
            all: tick(),
        })
    }

    fn idle_cpu() -> Option<Cpu> {
        let all = tick();
        Some(Cpu { idle: all, all })
    }

    fn tick() -> u64 {
        static T: AtomicU64 = AtomicU64::new(0);
        T.fetch_add(100, Ordering::SeqCst)
    }

    #[test]
    fn a_click_does_not_end_a_drag_a_busy_computer_keeps_from_beginning() {
        let a = apart(false, true);
        a.ctl.shared.with(|d| d.cpu = busy_cpu);
        a.begin();
        a.held(UP, 3);
        a.held(DOWN, 9);
        let off = || lock(&a.off).load(Ordering::SeqCst);
        let until = lock(&a.ctl.shared.drag).beginning.as_ref().unwrap().until;
        let mut d = lock(&a.ctl.shared.drag);
        let mut t = d.deadline().unwrap();
        while t < until {
            d.tick(t);
            assert!(!off());
            let next = d.deadline().unwrap();
            assert_eq!(next, until.min(t + ASK_EVERY));
            t = next;
        }
        d.tick(until);
        assert!(off(), "no longer than any drag");
        drop(d);
        a.go.send(Err("called off".into())).unwrap();
        a.ended_drop();
        assert_eq!(a.injected(), [(DOWN, true)]);
    }

    #[test]
    fn a_click_ends_a_drag_that_takes_long_to_begin() {
        // Made while the drag still had time, and once it had not.
        for early in [true, false] {
            let a = apart(false, true);
            a.begin();
            a.held(UP, 3);
            let click = lock(&a.ctl.shared.drag).beginning.as_ref().unwrap().click;
            let off = || lock(&a.off).load(Ordering::SeqCst);
            // The drop alone does not end it, however long it waits.
            a.ctl.shared.with(|d| d.tick(click));
            assert!(!off(), "early {early}");
            assert!(lock(&a.ctl.shared.drag).deadline().unwrap() > click);
            if early {
                a.held(DOWN, 9);
                assert!(!off(), "it still has time");
                assert_eq!(lock(&a.ctl.shared.drag).deadline(), Some(click));
                a.ctl.shared.with(|d| d.tick(click));
            } else {
                a.ctl
                    .shared
                    .with(|d| d.beginning.as_mut().unwrap().click = Instant::now());
                a.held(DOWN, 9);
            }
            assert!(off(), "early {early}");
            a.held(UP, 11);
            assert!(a.injected().is_empty(), "the sink's window may be there");
            a.go.send(Err("called off".into())).unwrap();
            a.ended_drop();
            // Every button of the click, and none of the drag.
            assert_eq!(a.injected(), [(DOWN, true), (UP, true)]);
            assert_eq!(
                a.placed(),
                [Some((DOWN, spot(9))), Some((UP, spot(11))), None]
            );
            assert!(a.ended().is_empty(), "early {early}");
            assert!(matches!(
                a.replies.try_recv(),
                Ok(Msg::DragCancel { transfer_id: 42 })
            ));
            assert!(a.ctl.idle());
            assert_eq!(a.ctl.cmd(DOWN), Some(DOWN));
        }
    }

    #[test]
    fn a_click_waits_for_a_drag_called_off_as_it_began_to_refuse_its_drop() {
        // How much of the click is made while the drag still begins.
        for early in 0..3 {
            let (a, refuse) = apart_called_off_beginning();
            let started = Instant::now();
            for (i, (c, x)) in [(DOWN, 9), (UP, 11)].into_iter().enumerate() {
                if i == early {
                    a.go.send(Ok(())).unwrap();
                    a.cancelled();
                }
                a.held(c, x);
            }
            assert_eq!(a.ctl.cmd(KEY), Some(KEY));
            assert_eq!(a.ctl.cmd(Cmd::Other), Some(Cmd::Other));
            assert!(started.elapsed() < CANCEL_WAIT / 2);
            assert!(a.injected().is_empty(), "it could drop still");
            assert!(a.leased.load(Ordering::Acquire), "buttons wait for it");
            if early == 2 {
                a.go.send(Ok(())).unwrap();
                a.cancelled();
            }
            refuse.send(()).unwrap();
            a.ended_drop();
            assert!(started.elapsed() < CANCEL_WAIT);
            assert_eq!(a.injected(), [(DOWN, true), (UP, true)]);
            assert!(!a.leased.load(Ordering::Acquire));
            assert_eq!(a.ended(), ["begin", "cancel"]);
            assert!(a.ctl.idle());
        }
    }

    #[test]
    fn a_drag_called_off_as_it_began_holds_the_buttons_back_only_for_so_long() {
        let started = Instant::now();
        let (a, refuse) = apart_called_off_beginning();
        let off = Instant::now();
        a.held(DOWN, 9);
        thread::sleep(CANCEL_WAIT / 5);
        a.go.send(Ok(())).unwrap();
        a.cancelled();
        a.held(UP, 11);
        // Counted from the call-off, not from the end of `begin`.
        let until = lock(&a.ctl.shared.drag).deadline().unwrap();
        assert!(until >= started + CANCEL_WAIT && until <= off + CANCEL_WAIT);
        a.ended_drop();
        assert_eq!(a.injected(), [(DOWN, true), (UP, true)]);
        assert!(a.ctl.idle());
        drop(refuse);
    }

    #[test]
    fn a_press_let_in_while_a_drag_called_off_still_begins_does_not_drop_it() {
        let (a, refuse) = apart_called_off_beginning();
        assert!(lock(&a.off).load(Ordering::SeqCst), "the sink knows");
        a.held(DOWN, 9);
        a.ended_drop();
        assert_eq!(a.injected(), [(DOWN, true)], "after `CANCEL_WAIT`");
        assert!(a.ended().is_empty(), "it still begins");
        assert_eq!(a.ctl.cmd(KEY), Some(KEY));
        a.go.send(Ok(())).unwrap();
        a.cancelled();
        a.held(UP, 11);
        assert!(a.injected().is_empty(), "it could drop still");
        refuse.send(()).unwrap();
        a.ended_drop();
        assert_eq!(a.injected(), [(UP, true)]);
        assert!(a.ctl.idle());

        // The next drag hears nothing of that.
        a.begin();
        assert!(!lock(&a.off).load(Ordering::SeqCst));
        a.go.send(Ok(())).unwrap();
        a.settled();
        assert_eq!(a.injected(), [(DOWN, false)]);
        assert_eq!(a.ctl.cmd(DOWN), Some(DOWN), "no click waits else");
    }

    #[test]
    fn a_drag_called_off_that_fails_to_begin_lets_the_buttons_in_at_once() {
        let (a, _refuse) = apart_called_off_beginning();
        let off = Instant::now();
        a.held(DOWN, 9);
        a.held(UP, 11);
        a.go.send(Err("called off".into())).unwrap();
        a.ended_drop();
        assert!(off.elapsed() < CANCEL_WAIT);
        assert_eq!(a.injected(), [(DOWN, true), (UP, true)]);
        assert!(a.ended().is_empty());
        assert!(a.ctl.idle());
    }

    #[test]
    fn what_else_lets_buttons_go_does_not_wait_for_a_begin() {
        for how in ["leave", "enter", "disconnected", "next drag", "close"] {
            for clicked in [false, true] {
                let (a, _refuse) = apart_called_off_beginning();
                if clicked {
                    a.held(DOWN, 9);
                    a.held(UP, 11);
                }
                let at = Instant::now();
                match how {
                    "leave" => assert_eq!(a.ctl.cmd(Cmd::Leave), Some(Cmd::Leave)),
                    "enter" => assert_eq!(a.ctl.cmd(ENTER), Some(ENTER)),
                    "disconnected" => {
                        assert_eq!(a.ctl.cmd(Cmd::Disconnected), Some(Cmd::Disconnected));
                    }
                    "next drag" => a.ctl.files(43, &names(), Some(&dir())),
                    _ => a.ctl.close(),
                }
                assert!(at.elapsed() < CANCEL_WAIT / 2, "{how}");
                let click = [(DOWN, true), (UP, true)];
                let put = if clicked { &click[..] } else { &[] };
                assert_eq!(a.injected(), put, "{how}: in order, before it");
                a.go.send(Err("called off".into())).unwrap();
            }
        }
    }

    #[test]
    fn buttons_made_before_the_cursor_left_go_in_before_it() {
        for how in ["leave", "enter", "disconnected", "next drag", "close"] {
            let a = apart(false, true);
            a.begin();
            a.held(UP, 9);
            a.held(DOWN, 11);
            match how {
                "leave" => assert_eq!(a.ctl.cmd(Cmd::Leave), Some(Cmd::Leave)),
                "enter" => assert_eq!(a.ctl.cmd(ENTER), Some(ENTER)),
                "disconnected" => {
                    assert_eq!(a.ctl.cmd(Cmd::Disconnected), Some(Cmd::Disconnected));
                }
                "next drag" => a.ctl.files(43, &names(), Some(&dir())),
                _ => a.ctl.close(),
            }
            // It lets go of that press: after it, none would.
            assert_eq!(a.injected(), [(DOWN, true)], "{how}");
            a.go.send(Err("called off".into())).unwrap();
            if how != "next drag" {
                a.ended_drop();
            }
            assert!(a.injected().is_empty(), "{how}");
        }
    }

    #[test]
    fn a_press_right_after_an_enter_that_calls_a_begin_off_is_the_next_drag_s() {
        let a = apart(false, true);
        a.begin();
        // However long the computer keeps this thread from running.
        let entered = Instant::now() + THREAD_WAIT;
        assert_eq!(a.ctl.cmd_at(ENTER, || entered), Some(ENTER));
        // From a server that sends the press first.
        assert_eq!(a.ctl.cmd(DOWN), None);
        a.ctl.files(43, &names(), Some(&dir()));
        assert!(a.injected().is_empty(), "it is to start the drag");
        a.go.send(Ok(())).unwrap();
        a.cancelled();
        a.began.recv_timeout(THREAD_WAIT).unwrap();
        a.go.send(Ok(())).unwrap();
        a.settled();
        assert_eq!(a.injected(), [(DOWN, false)]);
        assert_eq!(a.ended(), ["begin", "cancel", "begin"]);
    }

    #[test]
    fn buttons_of_the_next_drag_keep_their_order_while_the_last_refuses_its_drop() {
        for escape in [false, true] {
            let (a, refuse) = apart_called_off_beginning();
            a.ctl.files(43, &names(), Some(&dir()));
            for (c, x) in [(DOWN, 1), (UP, 2), (DOWN, 3)] {
                a.held(c, x);
            }
            a.go.send(Ok(())).unwrap();
            a.cancelled();
            a.held(UP, 4);
            if escape {
                assert_eq!(a.ctl.cmd(ESC), Some(ESC));
            }
            assert!(a.injected().is_empty(), "the last one could drop still");
            refuse.send(()).unwrap();
            if escape {
                a.ended_drop();
            } else {
                assert!((a.ctl.watcher())(&received(43)));
                a.began.recv_timeout(THREAD_WAIT).unwrap();
                a.go.send(Ok(())).unwrap();
                a.settled();
            }
            let mut want = vec![Some((DOWN, spot(3))), Some((UP, spot(4))), None];
            if !escape {
                assert_eq!(a.injected()[..2], [(DOWN, false), (UP, true)]);
                want.insert(0, Some((UP, spot(2))));
            }
            // Handed on to wait for the begin.
            let placed: Vec<_> = a.placed().into_iter().flatten().collect();
            assert_eq!(placed, want.into_iter().flatten().collect::<Vec<_>>());
        }
    }

    #[test]
    fn a_click_held_for_the_entries_of_the_next_drag_waits_for_the_last_to_refuse_its_drop() {
        let (refuse, refused) = mpsc::channel();
        let a = apart_with(FakeSink {
            press_after: true,
            streams: true,
            refused: Arc::new(Mutex::new(Some(refused))),
            ..FakeSink::default()
        });
        assert!(!(a.ctl.watcher())(&Finished::Receiving {
            id: 42,
            entries: entries(7),
            got: 0,
            total: 7,
        }));
        a.begin();
        assert_eq!(a.ctl.cmd(ESC), Some(ESC));
        assert_eq!(a.ctl.cmd(UP), None, "its press did not go in");
        // What this one holds is not known yet.
        a.ctl.files(43, &names(), Some(&dir()));
        assert_eq!(a.placed(), [None], "that button-up was looked at");
        for (c, x) in [(DOWN, 1), (UP, 2), (DOWN, 3)] {
            a.held(c, x);
        }
        a.go.send(Ok(())).unwrap();
        a.cancelled();
        a.held(UP, 4);
        assert_eq!(a.ctl.cmd(ESC), Some(ESC));
        assert!(a.injected().is_empty(), "the last one could drop still");
        refuse.send(()).unwrap();
        a.ended_drop();
        // Not the press and the button-up of the drag called off.
        let want = [Some((DOWN, spot(3))), Some((UP, spot(4))), None];
        assert_eq!(a.placed(), want);
        assert!(a.ctl.idle());
    }

    #[test]
    fn the_next_drag_begins_at_once_though_the_last_drop_did_not_end() {
        let (a, over) = apart_ending();
        let removed = Arc::new(Mutex::new(Vec::new()));
        let r = removed.clone();
        let copies = lock(&a.ctl.shared.drag).copies.clone();
        lock(&copies).remove = Arc::new(move |id, _| lock(&r).push(id));
        a.begin();
        a.go.send(Ok(())).unwrap();
        a.settled();
        assert!((a.ctl.watcher())(&received(42)));
        assert_eq!(a.ctl.cmd(UP), None);
        assert!(lock(&a.ctl.shared.drag).ending.is_some());
        let started = Instant::now();
        a.ctl.files(43, &names(), Some(&dir()));
        assert_eq!(a.ctl.cmd(DOWN), None);
        a.began.recv_timeout(THREAD_WAIT).unwrap();
        let took = started.elapsed();
        assert!(took < END_WAIT / 2, "began {took:?} after its press");
        a.go.send(Ok(())).unwrap();
        a.settled();
        assert_eq!(
            a.injected(),
            [(DOWN, false), (UP, false), (DOWN, false)],
            "each once"
        );
        // The copy of the last drop still goes in time.
        assert!(lock(&removed).is_empty());
        let later = Instant::now() + KEPT_AFTER_DROP;
        a.ctl.shared.with(|d| d.tick(later));
        assert_eq!(*lock(&removed), [42]);
        drop(over);
    }

    #[test]
    fn a_connection_closes_at_once_while_a_drag_begins() {
        let a = apart(false, true);
        a.begin();
        let started = Instant::now();
        drop(a.ctl);
        assert!(started.elapsed() < THREAD_WAIT / 2);
        a.go.send(Ok(())).unwrap();
        let deadline = Instant::now() + THREAD_WAIT;
        while lock(&a.calls).len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(lock(&a.calls).last(), Some(&Call::Cancel));
        assert!(a.injected.try_iter().next().is_none());
    }

    #[test]
    fn a_drag_that_fails_to_begin_keeps_its_press_and_button_up_out() {
        let a = apart(false, true);
        a.begin();
        assert_eq!(a.ctl.cmd(RIGHT_DOWN), None);
        assert_eq!(a.ctl.cmd(UP), None);
        a.go.send(Err("no window".into())).unwrap();
        a.settled();
        assert_eq!(a.injected(), [(RIGHT_DOWN, true)]);
        assert_eq!(
            a.replies.try_recv().unwrap(),
            Msg::DragCancel { transfer_id: 42 }
        );
        assert!(a.ended().is_empty());
        assert!(a.ctl.idle());

        // The button-up comes after it failed.
        a.begin();
        a.go.send(Err("no window".into())).unwrap();
        a.settled();
        assert_eq!(a.ctl.cmd(UP), None);
        assert!(a.injected().is_empty());
        assert!(a.ctl.idle());
    }

    #[test]
    fn a_sink_that_takes_the_press_first_gets_it_first_and_the_button_up_after() {
        let a = apart(false, false);
        a.begin();
        assert_eq!(a.injected(), [(DOWN, false)]);
        assert_eq!(a.ctl.cmd(UP), None);
        assert_eq!(a.ctl.cmd(KEY), Some(KEY));
        assert!(a.injected().is_empty());
        a.go.send(Err("slow".into())).unwrap();
        a.settled();
        assert_eq!(a.injected(), [(UP, true)]);
        assert!(a.ctl.idle());
    }

    fn spot(x: i32) -> Option<Spot> {
        Some(Spot {
            x,
            y: 0,
            frac: (0, 0),
        })
    }

    #[test]
    fn each_button_held_back_goes_in_where_it_was_made() {
        const RIGHT_UP: Cmd = Cmd::Button {
            button: BUTTON_RIGHT,
            down: false,
        };
        let clicks = [
            (UP, 20),
            (RIGHT_DOWN, 300),
            (RIGHT_UP, 310),
            (DOWN, 500),
            (UP, 510),
        ];
        let all: Vec<_> = clicks.iter().map(|&(c, x)| Some((c, spot(x)))).collect();
        // Begun, failed, called off: the first button-up goes with its
        // press.
        for how in ["begun", "failed", "escape"] {
            let a = apart(false, true);
            assert!(!(a.ctl.watcher())(&received(42)));
            a.begin();
            for (c, x) in clicks {
                a.held(c, x);
            }
            *lock(&a.cursor) = spot(800);
            assert!(a.placed().is_empty(), "{how}");
            match how {
                "begun" => a.go.send(Ok(())).unwrap(),
                "failed" => a.go.send(Err("no window".into())).unwrap(),
                _ => {
                    assert_eq!(a.ctl.cmd(ESC), Some(ESC));
                    a.go.send(Ok(())).unwrap();
                }
            }
            a.settled();
            if how == "escape" {
                a.ended_drop();
            }
            let mut want = all[usize::from(how != "begun")..].to_vec();
            want.push(None);
            assert_eq!(a.placed(), want, "{how}");
        }
    }

    #[test]
    fn a_button_held_back_before_the_files_are_known_keeps_its_place() {
        // Then for the drag to begin too, or for its call-off.
        for begins in [true, false] {
            let a = apart(true, true);
            a.ctl.files(42, &names(), Some(&dir()));
            for (c, x) in [(DOWN, 10), (UP, 20), (DOWN, 500), (UP, 510)] {
                a.held(c, x);
            }
            *lock(&a.cursor) = spot(800);
            let mut want = Vec::new();
            if begins {
                assert!((a.ctl.watcher())(&Finished::Receiving {
                    id: 42,
                    entries: entries(7),
                    got: 0,
                    total: 7,
                }));
                a.began.recv_timeout(THREAD_WAIT).unwrap();
                a.go.send(Ok(())).unwrap();
                a.settled();
                // Handed on to wait for the begin.
                want.extend([None, Some((UP, spot(20)))]);
            } else {
                // Not the press and the button-up of the drag.
                assert_eq!(a.ctl.cmd(ESC), Some(ESC));
            }
            want.extend([Some((DOWN, spot(500))), Some((UP, spot(510))), None]);
            assert_eq!(a.placed(), want, "begins {begins}");
        }
    }
}
