//! The local clipboard, shared with the peer over one connection at a time.
//!
//! Changes another program makes go to the connected peer as `ClipOffer`.
//! Offers from the peer are put on the clipboard by a thread of their own, so a
//! slow clipboard (an image to convert, another program holding it) does not
//! hold up the connection; when several arrive meanwhile only the newest is
//! put.
//!
//! With [`ClipLink::enable_files`], files copied in a file manager go to the
//! peer as files over a file channel (see `clip::files`) instead of in
//! `ClipOffer`, and files the peer copied are put on the clipboard when they
//! have all come in. On Linux with FUSE, and on macOS, they go there as they
//! start coming in instead, mounted ([`MountPaste`]), so a paste copies them
//! as they come, unless the clipboard drops the mounted paths (macOS does,
//! for files on a network volume). On Linux a paste or a drop cancelled in
//! the file manager calls the copy off
//! ([`dnd::stream_linux::stop_copies_with`]); macOS does not tell (see
//! `dnd::stream_nfs`).

use std::collections::VecDeque;
use std::io;
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once};
use std::thread;
use std::time::{Duration, Instant};

use clip::age::Moment;
use clip::files::{self, Files, Paste};
use clip::{Clipboard, Formats, Here, OnChange};
use proto::{ClipWhole, Conn, Fingerprint, Msg};

use crate::mine::{self, Mine, Offer, Sent};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use clip::files::Answer;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use dnd::stream::Feed;
#[cfg(target_os = "linux")]
use dnd::stream_linux::Mount;
#[cfg(target_os = "macos")]
use dnd::stream_nfs::Mount;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::Weak;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::atomic::AtomicBool;

fn note(msg: &str) {
    proto::logln!("{} client: {msg}", crate::APP);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn log(args: std::fmt::Arguments<'_>) {
    note(&args.to_string());
}

/// `formats` without the ones that carry no bytes.
fn without_empty(formats: Formats) -> Formats {
    formats.into_iter().filter(|(_, d)| !d.is_empty()).collect()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the setter thread does, in the order asked.
enum Job {
    Set(Set),
    /// Mounts a copy coming in, in the folder given, and puts its paths
    /// ([`MountPaste`]).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Offer(Arc<Feed>, Answer, PathBuf),
    /// Lets go of the mount of copy `id`, if the clipboard holds its paths.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Withdraw(u64),
    /// Empties the clipboard if it still holds the peer's offer of this
    /// `seq` (`ClipClear`).
    Clear(u32),
}

/// What a [`Job::Set`] puts.
enum Set {
    /// A copy that came in, of this fingerprint.
    Files(Formats, Option<u64>),
    /// What the peer offered, and its `seq`.
    Offer(u32, Offered),
}

/// The formats of an offer of the peer.
pub(crate) enum Offered {
    Formats(Formats),
    Whole(ClipWhole),
}

impl From<Formats> for Offered {
    fn from(f: Formats) -> Offered {
        Offered::Formats(f)
    }
}

impl From<ClipWhole> for Offered {
    fn from(w: ClipWhole) -> Offered {
        Offered::Whole(w)
    }
}

impl Offered {
    /// Its formats, and the size of each.
    fn sizes(&self) -> Vec<(&str, usize)> {
        match self {
            Offered::Formats(f) => f.iter().map(|(m, d)| (m.as_str(), d.len())).collect(),
            Offered::Whole(w) => w.sizes().collect(),
        }
    }

    pub(crate) fn describe(&self) -> String {
        clip::sizes_said(self.sizes())
    }

    /// Takes as long as it is large.
    fn into_formats(self) -> Formats {
        #[cfg(test)]
        tests::wait_to_take_in(&self);
        match self {
            Offered::Formats(f) => f,
            Offered::Whole(w) => w.into_formats(),
        }
    }
}

/// Why a copy coming in is not put on the clipboard.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const COPIED_SINCE: &str = "something else was copied here since";
/// Why it is not yet.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const HELD_BY_READ: &str = "a clipboard change here is still being read";

/// How long a change here being read (another program is slow to hand it
/// over) may hold up what is newer than what waits to be put, and the file
/// channel, which waits for a copy coming in to be put.
const HELD_UP: Duration = Duration::from_millis(500);

/// How long after each time the clipboard could not be set or emptied it is
/// tried again: another program may hold it for a while.
const AGAIN: [Duration; 4] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
];

/// Whether what failed with `e` may work a little later.
fn may_work_later(e: &clip::ClipError) -> bool {
    matches!(e, clip::ClipError::Os(_) | clip::ClipError::Portal(_))
}

/// Jobs waiting for the clipboard.
#[derive(Default)]
struct Incoming {
    jobs: VecDeque<Job>,
    /// Counts the changes programs here made ([`Inner::put`]).
    here: u64,
    closed: bool,
}

impl Incoming {
    /// Adds `job` last. A set drops the sets waiting: it puts over them.
    fn push(&mut self, job: Job) {
        if matches!(job, Job::Set(..)) {
            self.jobs.retain(|j| !matches!(j, Job::Set(..)));
        }
        self.jobs.push_back(job);
    }

    /// Whether something waits to be put.
    fn puts_wait(&self) -> bool {
        self.jobs.iter().any(|j| match j {
            Job::Set(..) => true,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Job::Offer(..) => true,
            _ => false,
        })
    }

    /// A program here changed the clipboard: what waits to go there is
    /// older and does not go any more.
    fn changed_here(&mut self) {
        self.here += 1;
        self.jobs.retain(|j| match j {
            Job::Set(..) => false,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Job::Offer(_, answer, _) => {
                answer.give(Err(COPIED_SINCE.into()));
                false
            }
            _ => true,
        });
    }
}

struct Inner {
    clipboard: Mutex<Box<dyn Clipboard + Send>>,
    /// Apart from the clipboard, for its own thread to hold: that one must
    /// not be the last to hold the clipboard.
    incoming: Arc<Mutex<Incoming>>,
    wake: Condvar,
    /// Locked last, after `peer` of the link.
    mine: Arc<Mutex<Mine>>,
    /// [`ClipLink::sharing`], [`ClipLink::peer`] and [`ClipLink::sent`].
    sharing: Option<clip::Sharing>,
    peer: Arc<Mutex<Option<OnChange>>>,
    sent: Arc<Mutex<Option<u32>>>,
    /// The mount whose paths the clipboard holds, if any.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    held: Arc<Mutex<Holding<Mount>>>,
    /// The clipboard dropped the paths of a mount ([`MountPaste`]).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mounts_refused: AtomicBool,
}

impl Inner {
    /// Whether the peer's offer `seq`, of fingerprint `fp` and `age` if it
    /// says so, is not to be put, as what was changed here while the
    /// connection was lost is newer. What was emptied here then is emptied
    /// there too.
    fn is_older(&self, seq: u32, fp: Option<u64>, age: Option<Duration>) -> bool {
        // Held across: what is copied now comes after it.
        let mut peer = lock(&self.peer);
        let offer = {
            let mut mine = lock(&self.mine);
            let here = match &self.sharing {
                Some(s) => s.here(),
                None => mine.here(),
            };
            mine.offered(fp, age, here, Instant::now())
        };
        if offer == Offer::Put {
            return false;
        }
        note(&format!(
            "clipboard {seq} from the peer not put: what was copied here is newer"
        ));
        if let (Offer::Emptied(old), Some(send)) = (offer, peer.as_mut()) {
            *lock(&self.sent) = Some(old);
            send(Formats::new());
        }
        true
    }

    /// Hands `formats` to the setter thread.
    fn queue(&self, formats: Formats) {
        let fp = clip::fingerprint(&formats);
        self.ask(Job::Set(Set::Files(formats, fp)));
    }

    fn ask(&self, job: Job) {
        lock(&self.incoming).push(job);
        self.wake.notify_one();
    }

    /// Puts `formats`, of fingerprint `fp`, on the clipboard unless a
    /// program here changed it since `here` of its changes, or this link
    /// went; returns whether it did. One that is `coming` in is given up
    /// after [`HELD_UP`] too, and any other then for a newer one waiting.
    fn put(
        &self,
        formats: Formats,
        fp: Option<u64>,
        here: u64,
        coming: bool,
    ) -> Result<bool, clip::ClipError> {
        let asked = Instant::now();
        let wanted = || {
            let q = lock(&self.incoming);
            let held_up = asked.elapsed() >= HELD_UP && (coming || q.puts_wait());
            q.here == here && !q.closed && !held_up
        };
        lock(&self.clipboard).put(formats, fp, &wanted)
    }

    /// [`Inner::put`], in place of a copy the clipboard held; tried again
    /// for a while when the clipboard cannot be set ([`AGAIN`]).
    fn set(&self, mut formats: Formats, fp: Option<u64>, here: u64) {
        let newer = || note("not put on the clipboard: something newer came");
        let files = files::files_of(&formats);
        for wait in AGAIN.map(Some).into_iter().chain([None]) {
            let again = wait.map(|w| (w, formats.clone()));
            match (self.put(formats, fp, here, false), again) {
                (Ok(true), _) => {
                    (self.releaser())();
                    // The copies the clipboard held before may go.
                    return files::placed(&files.unwrap_or_default());
                }
                (Ok(false), _) => return newer(),
                (Err(e), Some((wait, kept))) if may_work_later(&e) => {
                    note(&format!("setting the clipboard: {e}; trying again"));
                    formats = kept;
                    if !self.wait(wait, |q| q.here == here && !q.puts_wait()) {
                        return newer();
                    }
                }
                (Err(e), _) => return note(&format!("setting the clipboard: {e}")),
            }
        }
    }

    /// Waits for `time`, as long as this link is there and `wanted` says so
    /// of what waits; false when not.
    fn wait(&self, time: Duration, wanted: impl Fn(&Incoming) -> bool) -> bool {
        let q = lock(&self.incoming);
        let (q, r) = self
            .wake
            .wait_timeout_while(q, time, |q| !q.closed && wanted(q))
            .unwrap_or_else(|e| e.into_inner());
        r.timed_out() && !q.closed
    }

    /// Empties the clipboard if it still holds the offer of fingerprint
    /// `fp`.
    fn clear(&self, fp: u64) {
        let mut r = lock(&self.clipboard).clear(fp);
        for wait in AGAIN {
            // What waits to be put goes in place of it.
            if !r.as_ref().is_err_and(may_work_later) || !self.wait(wait, |q| !q.puts_wait()) {
                break;
            }
            r = lock(&self.clipboard).clear(fp);
        }
        match r {
            Ok(true) => {
                note("clipboard emptied: the peer emptied its own");
                (self.releaser())();
            }
            Ok(false) => note("clipboard not emptied: it changed since the peer's offer"),
            Err(e) => note(&format!("emptying the clipboard: {e}")),
        }
    }

    /// What lets go of the mount the clipboard held, for when something
    /// else goes there.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn releaser(&self) -> impl FnMut() + Send + 'static {
        let held = self.held.clone();
        move || {
            let before = lock(&held).changed();
            let_go(before);
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn releaser(&self) -> impl FnMut() + Send + 'static {
        || {}
    }
}

/// The clipboard as one that takes a copy before it is in, on Linux and
/// macOS: the copy is mounted as it comes (`dnd::stream_linux` with FUSE,
/// `dnd::stream_nfs` through a local NFS server) and its paths go on
/// the clipboard, so a paste copies its files as they come, the file manager
/// showing its own progress. Asks go to the setter thread, in order with
/// the sets.
///
/// The mount stays while the clipboard holds its paths, the copy in or not
/// ([`Holding`]); another set, or a change another program makes, lets it
/// go ([`Mount::keep`]: it goes once its files are read). Taking a copy
/// off (it failed, was called off, or is a drag's) lets go of its mount and
/// empties the clipboard if it still holds the copy's paths, nothing having
/// changed it since ([`Clipboard::clear`]): pasted once the mount is gone,
/// they would be files that are not there. What another program put on the
/// clipboard since stays.
///
/// A clipboard that drops the paths of a mount ([`clip::ClipError::Refused`]:
/// macOS takes no file on a network volume for other programs to paste) is
/// not given another: from then on copies go there once they are in.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct MountPaste {
    inner: Weak<Inner>,
    /// Where copies are mounted.
    root: PathBuf,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Paste for MountPaste {
    fn offer(&self, feed: Arc<Feed>) -> Answer {
        let Some(inner) = self.inner.upgrade() else {
            return Answer::given(Err("the clipboard is gone".into()));
        };
        let answer = Answer::new();
        inner.ask(Job::Offer(feed, answer.clone(), self.root.clone()));
        answer
    }

    fn withdraw(&self, id: u64) {
        if let Some(inner) = self.inner.upgrade() {
            inner.ask(Job::Withdraw(id));
        }
    }
}

/// The mount of the copy whose paths the clipboard holds, if any.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Holding<M> {
    now: Option<(u64, M)>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl<M> Default for Holding<M> {
    fn default() -> Self {
        Holding { now: None }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl<M> Holding<M> {
    /// The paths of copy `id`, mounted by `m`, went on the clipboard.
    /// Returns the mount before, to let go of.
    fn put(&mut self, id: u64, m: M) -> Option<M> {
        self.now.replace((id, m)).map(|(_, m)| m)
    }

    /// Something else went on the clipboard: returns the mount to let go
    /// of.
    fn changed(&mut self) -> Option<M> {
        self.now.take().map(|(_, m)| m)
    }

    /// Copy `id` is to go off the clipboard: returns its mount when the
    /// clipboard holds it.
    fn withdraw(&mut self, id: u64) -> Option<M> {
        match self.now {
            Some((held, _)) if held == id => self.changed(),
            _ => None,
        }
    }
}

/// Leaves `mount`, if any, to go once its files are read.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn let_go(mount: Option<Mount>) {
    if let Some(m) = mount {
        m.keep(log);
    }
}

/// Unmounts `mount`, which the clipboard did not take, on a thread of its
/// own: the system may hold an unmount up for seconds, and what is copied
/// next waits for this thread. In place if no thread can be started.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn take_down(mount: Mount) {
    let _ = thread::Builder::new()
        .name("clip-unmount".into())
        .spawn(move || drop(mount));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Inner {
    /// Mounts `feed` under `root` and puts its paths on the clipboard.
    fn offer(&self, feed: Arc<Feed>, answer: Answer, root: &Path, here: u64) {
        if !answer.wanted() {
            return;
        }
        if self.mounts_refused.load(Ordering::Acquire) {
            answer.give(Err(
                "the clipboard refused the files of a copy coming in before".into(),
            ));
            return;
        }
        let id = feed.id();
        let tops: Vec<PathBuf> = feed
            .entries()
            .iter()
            .filter(|e| !e.name.contains('/'))
            .map(|e| feed.path(e))
            .collect();
        let mount = match Mount::at(root, &tops, feed) {
            Ok(m) => m,
            Err(e) => {
                answer.give(Err(format!("cannot mount it: {e}")));
                return;
            }
        };
        let paths = listed(&mount);
        let fp = clip::fingerprint(&paths);
        match self.put(paths, fp, here, true) {
            Ok(true) => {}
            Ok(false) => {
                let changed = lock(&self.incoming).here != here;
                let why = if changed { COPIED_SINCE } else { HELD_BY_READ };
                take_down(mount);
                answer.give(Err(why.into()));
                return;
            }
            Err(e) => {
                if matches!(e, clip::ClipError::Refused(_)) {
                    self.mounts_refused.store(true, Ordering::Release);
                    (self.releaser())();
                }
                take_down(mount);
                answer.give(Err(e.to_string()));
                return;
            }
        }
        let before = lock(&self.held).put(id, mount);
        let_go(before);
        if !answer.give(Ok(())) {
            // Given up on: it goes on the clipboard once in, as any copy.
            self.withdraw(id);
        }
    }

    /// Lets go of the mount of copy `id`, if the clipboard holds its
    /// paths, and empties the clipboard if nothing changed it since
    /// ([`MountPaste`]).
    fn withdraw(&self, id: u64) {
        let Some(mount) = lock(&self.held).withdraw(id) else {
            return;
        };
        if let Some(fp) = clip::fingerprint(&listed(&mount)) {
            let r = lock(&self.clipboard).clear(fp);
            match r {
                Ok(true) => note(&format!("copy {id:016x} taken off the clipboard")),
                Ok(false) => note(&format!(
                    "copy {id:016x} left on the clipboard: it changed since"
                )),
                Err(e) => note(&format!("taking copy {id:016x} off the clipboard: {e}")),
            }
        }
        let_go(Some(mount));
    }
}

/// The paths of `mount`, as they go on the clipboard: kept out of
/// clipboard history ([`clip::mark::kde_secret_hint`]), as they go away
/// with the mount.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn listed(mount: &Mount) -> Formats {
    vec![
        (files::MIME_FILES.to_owned(), files::uri_list(mount.paths())),
        clip::mark::kde_secret_hint(),
    ]
}

/// Leaves the mount the clipboard held to go once its files are read: a
/// paste may be copying them.
#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for Inner {
    fn drop(&mut self) {
        let mount = lock(&self.held).changed();
        let_go(mount);
    }
}

type FilesSlot = Mutex<Option<Arc<Files>>>;

pub(crate) struct ClipLink {
    inner: Arc<Inner>,
    /// `seq` of the next clipboard change here, a copy of files among them
    /// ([`Files::with_changes`]); kept across connections.
    seq: Arc<AtomicU32>,
    /// `seq` of the peer's offer that came last to be put, for its
    /// `ClipClear`.
    last: Mutex<Option<u32>>,
    files: Arc<FilesSlot>,
    /// Where local changes go while connected ([`ClipLink::connect`]).
    /// Apart from the clipboard, so that connecting does not wait for a
    /// slow set.
    peer: Arc<Mutex<Option<OnChange>>>,
    /// The `seq` of the offer the clipboard holds, sent on this connection.
    /// Locked behind `peer`.
    sent: Arc<Mutex<Option<u32>>>,
    /// The clipboard reports its changes to `peer` from the first
    /// [`ClipLink::connect`] or [`ClipLink::disconnect`] on: until then
    /// nothing watches it.
    watching: Once,
    /// What the clipboard takes the peer to hold, set again for each
    /// connection: the peer may not hold what the one before did.
    sharing: Option<clip::Sharing>,
}

/// "text/plain;charset=utf-8 5 B, image/png 300 B", for the log.
pub(crate) fn describe(formats: &[(String, Vec<u8>)]) -> String {
    clip::sizes_said(formats.iter().map(|(m, d)| (m.as_str(), d.len())))
}

impl ClipLink {
    pub fn start(clipboard: Box<dyn Clipboard + Send>) -> io::Result<ClipLink> {
        let sharing = clipboard.sharing();
        let peer: Arc<Mutex<Option<OnChange>>> = Arc::default();
        let sent: Arc<Mutex<Option<u32>>> = Arc::default();
        let inner = Arc::new(Inner {
            clipboard: Mutex::new(clipboard),
            incoming: Arc::default(),
            wake: Condvar::new(),
            mine: Arc::default(),
            sharing: sharing.clone(),
            peer: peer.clone(),
            sent: sent.clone(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            held: Arc::default(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            mounts_refused: AtomicBool::new(false),
        });
        {
            let inner = inner.clone();
            thread::Builder::new()
                .name("clip-set".into())
                .spawn(move || set_loop(&inner))?;
        }
        Ok(ClipLink {
            inner,
            seq: Arc::new(AtomicU32::new(0)),
            last: Mutex::new(None),
            files: Arc::new(Mutex::new(None)),
            peer,
            sent,
            watching: Once::new(),
            sharing,
        })
    }

    /// Shares copied files too, receiving them into folders under `root`.
    /// Does nothing when on already.
    pub fn enable_files(&self, root: PathBuf) {
        let mut slot = lock(&self.files);
        if slot.is_some() {
            return;
        }
        let inner = self.inner.clone();
        let paste = lock(&self.inner.clipboard).paste();
        let paste = paste.or_else(|| self.mount_paste());
        let f = Files::with_changes(
            root,
            Box::new(move |formats| inner.queue(formats)),
            self.seq.clone(),
        );
        f.paste_to(paste);
        #[cfg(target_os = "linux")]
        dnd::stream_linux::stop_copies_with(log, clip::files::cancel_copy);
        *slot = Some(Arc::new(f));
    }

    /// Copies mounted as they come, for the clipboard to hold
    /// ([`MountPaste`]), when FUSE is there.
    #[cfg(target_os = "linux")]
    fn mount_paste(&self) -> Option<Arc<dyn Paste>> {
        if !dnd::stream_linux::ready(log) {
            note("no FUSE here: received files go on the clipboard once they are in");
            return None;
        }
        let root = dnd::stream_linux::root()?.join(dnd::stream_linux::PASTE);
        Some(self.mount_paste_in(root))
    }

    /// Copies mounted as they come, for the clipboard to hold
    /// ([`MountPaste`]), when `mount_nfs` is there.
    #[cfg(target_os = "macos")]
    fn mount_paste(&self) -> Option<Arc<dyn Paste>> {
        if !dnd::stream_nfs::ready(log) {
            note("no mount_nfs here: received files go on the clipboard once they are in");
            return None;
        }
        let root = dnd::stream_nfs::root()?.join(dnd::stream_nfs::PASTE);
        Some(self.mount_paste_in(root))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn mount_paste_in(&self, root: PathBuf) -> Arc<dyn Paste> {
        Arc::new(MountPaste {
            inner: Arc::downgrade(&self.inner),
            root,
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn mount_paste(&self) -> Option<Arc<dyn Paste>> {
        None
    }

    pub fn files_enabled(&self) -> bool {
        lock(&self.files).is_some()
    }

    /// Copies files over `conn`, a file channel whose stream `socket` is a
    /// clone of, from now on; closes the one before. Dropped when files are
    /// off.
    pub fn attach_files(&self, conn: Conn, socket: TcpStream) {
        let Some(f) = lock(&self.files).clone() else {
            note("file channel dropped: file copy is off");
            return;
        };
        match f.attach(conn, socket) {
            Ok(()) => f.send_again_soon(),
            Err(e) => note(&format!("file channel: {e}")),
        }
    }

    /// The file copy, when on.
    pub fn files(&self) -> Option<Arc<Files>> {
        lock(&self.files).clone()
    }

    /// Closes the file channel, if any.
    pub fn detach_files(&self) {
        let f = lock(&self.files).clone();
        if let Some(f) = f {
            f.detach();
        }
    }

    /// Sends later local changes through `send`, replacing an earlier peer.
    /// `send` runs on a thread of the clipboard backend and must not block for
    /// long; a change too large for one message is logged and dropped.
    /// Nothing is taken for what the new peer holds: copying what went to
    /// the one before sends it again. What the clipboard holds now is not
    /// sent: the server sends its own.
    /// What was copied here while the connection before was lost goes to the
    /// peer a moment later (see [`Mine`]).
    pub fn connect(&self, mut send: impl FnMut(Msg) -> bool + Send + 'static) {
        if let Some(s) = &self.sharing {
            s.rejoined(None);
            s.peer(true);
        }
        let seq = self.seq.clone();
        let files = self.files.clone();
        let sent = self.sent.clone();
        let mut peer = lock(&self.peer);
        *lock(&sent) = None;
        let before = peer.replace(Box::new(move |formats| {
            if formats.is_empty() {
                // What was reported last went off the clipboard.
                let Some(seq) = lock(&sent).take() else {
                    return false;
                };
                note(&format!(
                    "clipboard {seq} emptied here: emptying it on the peer"
                ));
                return send(Msg::ClipClear { seq });
            }
            *lock(&sent) = None;
            let shared = lock(&files).clone();
            let (change, formats) = match shared {
                Some(f) => match f.route(formats) {
                    Some((change, rest)) => (Some(change), rest),
                    // Files, gone to the file channel.
                    None => return true,
                },
                None => (None, files::without_files(formats)),
            };
            // A format with no bytes says nothing; a desktop that failed to
            // take the peer's clipboard can report one (Plasma 6.5), and
            // sending it would wipe the peer's clipboard.
            let formats = without_empty(formats);
            if formats.is_empty() {
                return false;
            }
            let len = clip::offer_len(&formats);
            if len > proto::MAX_FRAME_LEN {
                note(&format!(
                    "clipboard change of {len} bytes exceeds {}; not sent",
                    proto::MAX_FRAME_LEN
                ));
                return false;
            }
            let seq = change.unwrap_or_else(|| seq.fetch_add(1, Ordering::Relaxed));
            note(&format!(
                "clipboard {seq} to the peer: {}",
                describe(&formats)
            ));
            if !send(Msg::ClipOffer { seq, formats }) {
                note("clipboard change not sent: the connection is gone");
                return false;
            }
            *lock(&sent) = Some(seq);
            true
        }));
        drop(peer);
        drop(before);
        self.watch();
        let now = Instant::now();
        if lock(&self.inner.mine).back(now, Moment::now()) {
            self.send_mine_soon(now);
        }
    }

    /// The server connected to is `who`: before [`ClipLink::connect`].
    pub fn peer_is(&self, who: Fingerprint) {
        lock(&self.inner.mine).server_is(who);
        if let Some(files) = self.files() {
            files.peer_is(who);
        }
    }

    /// Sends what was copied here while there was no connection, once
    /// [`mine::SETTLES`] passed since the one of `now` came, unless
    /// something newer is there by then.
    fn send_mine_soon(&self, now: Instant) {
        let (inner, peer) = (Arc::downgrade(&self.inner), self.peer.clone());
        let sharing = self.sharing.clone();
        let spawned = thread::Builder::new()
            .name("clip-resend".into())
            .spawn(move || {
                thread::sleep(mine::SETTLES);
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                // Held across: what is copied now goes after it.
                let mut peer = lock(&peer);
                let Some(send) = peer.as_mut() else {
                    return;
                };
                let Some((fp, formats, age)) = lock(&inner.mine).due(now) else {
                    return;
                };
                if sharing.is_none_or(|s| s.sending(fp, &formats)) {
                    note("what was copied here while the connection was lost goes to the peer now");
                    let mut formats = formats.to_vec();
                    if files::files_of(&formats).is_none() {
                        clip::age::add(&mut formats, clip::age::OF_CLIENT, age);
                    }
                    send(formats);
                    if let Some(seq) = *lock(&inner.sent) {
                        lock(&inner.mine).went(fp, seq);
                    }
                }
            });
        if let Err(e) = spawned {
            note(&format!("what was copied here meanwhile does not go: {e}"));
        }
    }

    /// Has the clipboard report its changes to `peer`, the first time.
    fn watch(&self) {
        self.watching.call_once(|| {
            let peer = self.peer.clone();
            let incoming = self.inner.incoming.clone();
            let files = self.files.clone();
            let mut release = self.inner.releaser();
            let mine = self.inner.mine.clone();
            let sharing = self.sharing.clone();
            let sent_as = self.sent.clone();
            lock(&self.inner.clipboard).watch(Box::new(move |formats| {
                release();
                // One of no bytes is no copy (see `connect`).
                let copied = formats.iter().any(|(_, d)| !d.is_empty());
                if copied {
                    lock(&incoming).changed_here();
                }
                let fp = sharing.as_ref().and_then(|s| s.mine());
                let kept = copied.then(|| formats.clone());
                let mut peer = lock(&peer);
                let sent = match peer.as_mut() {
                    Some(send) => send(formats),
                    None if formats.is_empty() => false,
                    None => {
                        note(&format!(
                            "clipboard change here not sent: not connected ({})",
                            describe(&formats)
                        ));
                        let files = lock(&files).clone();
                        if let Some(f) = files {
                            f.changed_here();
                        }
                        false
                    }
                };
                let went = match *lock(&sent_as) {
                    _ if !sent => Sent::Not,
                    Some(seq) => Sent::As(seq),
                    None => Sent::Files,
                };
                match kept {
                    Some(k) => lock(&mine).copied(fp, k, went, Here::new(false)),
                    None => lock(&mine).emptied(Here::new(true)),
                }
                drop(peer);
                // A copy coming in may have asked to go there until it was
                // called off.
                if copied {
                    lock(&incoming).changed_here();
                }
                sent
            }));
        });
    }

    /// Stops sending local changes; drops the `send` given to `connect`.
    pub fn disconnect(&self) {
        let gone = lock(&self.peer).take();
        drop(gone);
        lock(&self.inner.mine).lost(Instant::now());
        if let Some(s) = &self.sharing {
            s.peer(false);
        }
        self.watch();
    }

    /// Puts what the peer offered on the clipboard, soon, unless something is
    /// copied here first; returns at once, as keys wait behind it: what takes
    /// as long as the offer is large, or its picture is, is left to the
    /// setter thread. Dropped when files the peer copied after it came first
    /// on the file channel ([`Files::peer_change`]).
    pub fn offer(&self, seq: u32, offered: impl Into<Offered>) {
        let offered = offered.into();
        note(&format!(
            "clipboard {seq} from the peer: {}",
            offered.describe()
        ));
        let shared = lock(&self.files).clone();
        if let Some(f) = shared
            && !f.peer_change(seq)
        {
            note(&format!(
                "clipboard {seq} from the peer: a newer change of the peer came first; dropped"
            ));
            return;
        }
        // One of nothing but a file list puts nothing there.
        let puts = |m: &str| !m.eq_ignore_ascii_case(files::MIME_FILES);
        let puts = offered.sizes().iter().any(|(m, _)| puts(m));
        *lock(&self.last) = puts.then_some(seq);
        if puts {
            self.inner.ask(Job::Set(Set::Offer(seq, offered)));
        }
    }

    /// Empties the clipboard, soon, if it still holds the peer's offer
    /// `seq`: the peer emptied its own (`ClipClear`).
    pub fn clear(&self, seq: u32) {
        let last = *lock(&self.last);
        match last {
            Some(s) if s == seq => {
                *lock(&self.last) = None;
                self.inner.ask(Job::Clear(seq));
            }
            _ => note(&format!(
                "clipboard {seq} emptied on the peer: not the offer put here last"
            )),
        }
    }
}

/// The setter ends once done with what it does now, and the clipboard goes
/// with it: not waited for, as Floe ends with the link and a set can be slow.
impl Drop for ClipLink {
    fn drop(&mut self) {
        lock(&self.inner.incoming).closed = true;
        self.inner.wake.notify_one();
        self.disconnect();
        self.detach_files();
    }
}

fn set_loop(inner: &Inner) {
    // `seq` and fingerprint of the peer's offer put last.
    let mut last: Option<(u32, u64)> = None;
    loop {
        let (job, here) = {
            let mut q = lock(&inner.incoming);
            loop {
                if q.closed {
                    return;
                }
                if let Some(j) = q.jobs.pop_front() {
                    break (j, q.here);
                }
                q = inner.wake.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        match job {
            Job::Set(Set::Files(formats, fp)) => {
                lock(&inner.mine).theirs(None);
                inner.set(formats, fp, here);
            }
            Job::Set(Set::Offer(seq, offered)) => {
                let mut formats = files::without_files(offered.into_formats());
                let age = clip::age::take(&mut formats, clip::age::OF_SERVER);
                let fp = clip::fingerprint(&formats);
                if inner.is_older(seq, fp, age) {
                    continue;
                }
                last = fp.map(|fp| (seq, fp));
                inner.set(formats, fp, here);
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Job::Offer(feed, answer, root) => inner.offer(feed, answer, &root, here),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Job::Withdraw(id) => inner.withdraw(id),
            Job::Clear(seq) => match last {
                Some((s, fp)) if s == seq => inner.clear(fp),
                _ => note(&format!(
                    "clipboard {seq} emptied on the peer: not put here"
                )),
            },
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use clip::{ClipError, MIME_PNG, MIME_TEXT, OnChange};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// The size of an offer of one format that a test holds up as it is to
    /// be taken in, and what ends with the hold.
    static HELD: Mutex<Option<(usize, mpsc::Receiver<()>)>> = Mutex::new(None);

    /// Holds up whoever is to take in the offer of one format of `size`
    /// bytes, a size of no other test's, until what this returns is dropped.
    pub(crate) fn hold_taking_in(size: usize) -> mpsc::Sender<()> {
        let (hold, held) = mpsc::channel();
        *lock(&HELD) = Some((size, held));
        hold
    }

    pub(super) fn wait_to_take_in(offered: &Offered) {
        let its = |held: &mut (usize, _)| matches!(offered.sizes()[..], [(_, n)] if n == held.0);
        let held = lock(&HELD).take_if(its);
        if let Some((_, held)) = held {
            let _ = held.recv();
        }
    }

    /// A clipboard whose changes the test makes and whose sets it reads.
    #[derive(Clone, Default)]
    pub(crate) struct FakeClipboard {
        pub watcher: Arc<Mutex<Option<OnChange>>>,
        pub sets: Arc<Mutex<Vec<Formats>>>,
        /// When set, each `set` reports its start here and waits for a go.
        pub hold: Arc<Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>>,
        pub dropped: Arc<Mutex<bool>>,
        /// What the clipboard holds.
        pub now: Arc<Mutex<Formats>>,
        /// When set, each `set` empties it and fails as macOS's drops file
        /// URLs.
        pub refuse: Arc<Mutex<bool>>,
        /// How many times more a set or emptying fails, as with another
        /// program holding the clipboard.
        pub fails: Arc<Mutex<usize>>,
    }

    impl FakeClipboard {
        /// Another program changed the clipboard.
        pub fn change(&self, formats: Formats) {
            *lock(&self.now) = formats.clone();
            if let Some(cb) = lock(&self.watcher).as_mut() {
                cb(formats);
            }
        }

        /// Another program changed the clipboard, and the change was not
        /// reported, as the gate drops those too large or of no format it
        /// knows.
        #[cfg(target_os = "linux")]
        pub fn change_unseen(&self, formats: Formats) {
            *lock(&self.now) = formats;
        }

        pub fn wait_sets(&self, n: usize) -> Vec<Formats> {
            for _ in 0..500 {
                if lock(&self.sets).len() >= n {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            lock(&self.sets).clone()
        }
    }

    impl FakeClipboard {
        fn fail(&self) -> Result<(), ClipError> {
            let mut fails = lock(&self.fails);
            if *fails == 0 {
                return Ok(());
            }
            *fails -= 1;
            Err(ClipError::Os("OpenClipboard: access is denied".into()))
        }
    }

    pub(crate) struct Boxed(pub FakeClipboard);

    impl Clipboard for Boxed {
        fn watch(&mut self, on_change: OnChange) {
            *lock(&self.0.watcher) = Some(on_change);
        }

        fn put(
            &mut self,
            formats: Formats,
            _: Option<u64>,
            wanted: &dyn Fn() -> bool,
        ) -> Result<bool, ClipError> {
            if let Some((started, go)) = lock(&self.0.hold).as_ref() {
                started.send(()).unwrap();
                go.recv().unwrap();
            }
            if !wanted() {
                return Ok(false);
            }
            self.0.fail()?;
            if *lock(&self.0.refuse) {
                lock(&self.0.now).clear();
                return Err(ClipError::Refused("dropped".into()));
            }
            *lock(&self.0.now) = formats.clone();
            lock(&self.0.sets).push(formats);
            Ok(true)
        }

        /// Empties it when it holds `fp`, recording an empty set.
        fn clear(&mut self, fp: u64) -> Result<bool, ClipError> {
            self.0.fail()?;
            let mut now = lock(&self.0.now);
            if clip::fingerprint(&now) != Some(fp) {
                return Ok(false);
            }
            now.clear();
            lock(&self.0.sets).push(Formats::new());
            Ok(true)
        }
    }

    impl Drop for Boxed {
        fn drop(&mut self) {
            *lock(&self.0.dropped) = true;
        }
    }

    pub(crate) fn text(t: &str) -> Formats {
        vec![(MIME_TEXT.to_owned(), t.as_bytes().to_vec())]
    }

    fn collector() -> (
        Arc<Mutex<Vec<Msg>>>,
        impl FnMut(Msg) -> bool + Send + 'static,
    ) {
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        (got, move |m| {
            lock(&g).push(m);
            true
        })
    }

    /// Waits for `done`, for 10 s at most: what another thread does may come
    /// late on a busy computer.
    fn until(done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !done() && Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn what_was_copied_while_the_connection_was_lost_goes_once_it_is_back() {
        let server = || proto::Identity::generate().unwrap().fingerprint();
        let who = server();
        let old = |seq| Msg::ClipOffer {
            seq,
            formats: text("old"),
        };
        for (case, goes) in [
            ("sent", true),
            ("not sent", true),
            ("newer there", false),
            ("newer there, it says", false),
            ("older there, it says", true),
            ("emptied", false),
            ("another server", false),
        ] {
            let fake = FakeClipboard::default();
            let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
            link.peer_is(who);
            let (_, send) = collector();
            link.connect(send);
            link.offer(0, text("old"));
            fake.wait_sets(1);
            if case == "sent" {
                fake.change(text("new"));
            }
            link.disconnect();
            if case != "sent" {
                fake.change(text("new"));
            }
            if case == "emptied" {
                fake.change(Vec::new());
            }
            thread::sleep(Duration::from_millis(20));

            link.peer_is(if case == "another server" {
                server()
            } else {
                who
            });
            let (got, send) = collector();
            link.connect(send);
            let Msg::ClipOffer { seq, formats } = old(1) else {
                unreachable!()
            };
            let there = if case.contains(" there") {
                text("theirs")
            } else {
                formats
            };
            let mut offered = there.clone();
            if case.contains("it says") {
                // Copied here a moment before it was back.
                let age = if case.starts_with("newer") { 0 } else { 3600 };
                clip::age::add(&mut offered, clip::age::OF_SERVER, Duration::from_secs(age));
            }
            link.offer(seq, offered);
            let (went, holds) = if goes {
                (vec![text("new")], text("new"))
            } else if case == "emptied" {
                (Vec::new(), Formats::new())
            } else {
                (Vec::new(), there)
            };
            thread::sleep(mine::SETTLES + Duration::from_millis(500));
            until(|| lock(&got).len() >= went.len() && *lock(&fake.now) == holds);
            let got: Vec<Formats> = lock(&got)
                .iter()
                .map(|m| match m {
                    Msg::ClipOffer { formats, .. } => {
                        let mut f = formats.clone();
                        let age = clip::age::take(&mut f, clip::age::OF_CLIENT);
                        assert!(age.is_some(), "{case}");
                        f
                    }
                    m => panic!("{m:?}"),
                })
                .collect();
            assert_eq!(got, went, "{case}");
            assert_eq!(*lock(&fake.now), holds, "{case}");
        }
    }

    #[test]
    fn what_was_emptied_while_the_connection_was_lost_is_emptied_there() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        link.peer_is(proto::Identity::generate().unwrap().fingerprint());
        let (got, send) = collector();
        link.connect(send);
        fake.change(text("a password"));
        let seq = match lock(&got)[..] {
            [Msg::ClipOffer { seq, .. }] => seq,
            ref other => panic!("{other:?}"),
        };
        link.disconnect();
        fake.change(Vec::new());
        let (got, send) = collector();
        link.connect(send);
        link.offer(7, text("a password"));
        thread::sleep(mine::SETTLES + Duration::from_millis(500));
        until(|| !lock(&got).is_empty());
        assert_eq!(*lock(&got), [Msg::ClipClear { seq }]);
        assert!(lock(&fake.now).is_empty(), "it came back");
    }

    #[test]
    fn local_changes_go_to_the_connected_peer_only() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        fake.change(text("before"));

        let (first, send) = collector();
        link.connect(send);
        fake.change(text("a"));
        let room = proto::MAX_FRAME_LEN - clip::offer_len(&text(""));
        fake.change(vec![(MIME_TEXT.to_owned(), vec![b'x'; room + 1])]);
        fake.change(vec![(MIME_PNG.to_owned(), vec![1, 2, 3])]);
        link.disconnect();
        fake.change(text("between"));

        let (second, send) = collector();
        link.connect(send);
        fake.change(text("c"));

        assert_eq!(
            *lock(&first),
            vec![
                Msg::ClipOffer {
                    seq: 0,
                    formats: text("a")
                },
                Msg::ClipOffer {
                    seq: 1,
                    formats: vec![(MIME_PNG.to_owned(), vec![1, 2, 3])]
                },
            ]
        );
        assert_eq!(
            *lock(&second),
            vec![Msg::ClipOffer {
                seq: 2,
                formats: text("c")
            }]
        );
    }

    /// A clipboard whose changes go through a [`clip::Gate`], as those of
    /// a backend do.
    #[derive(Clone, Default)]
    struct Gated(Arc<clip::Gate>, Arc<AtomicU32>);

    impl Gated {
        /// Another program changed the clipboard.
        fn change(&self, formats: Formats) -> clip::Delivery {
            let g = self.0.begin_read();
            self.0.deliver(g, formats)
        }
    }

    impl Clipboard for Gated {
        fn watch(&mut self, on_change: OnChange) {
            self.0.watch(on_change);
        }

        fn put(
            &mut self,
            _: Formats,
            fp: Option<u64>,
            wanted: &dyn Fn() -> bool,
        ) -> Result<bool, ClipError> {
            self.1.fetch_add(1, Ordering::AcqRel);
            Ok(self.0.peer_put(fp, wanted))
        }

        fn clear(&mut self, fp: u64) -> Result<bool, ClipError> {
            Ok(self.0.peer_clear(fp))
        }

        fn sharing(&self) -> Option<clip::Sharing> {
            Some(self.0.sharing())
        }
    }

    #[test]
    fn what_went_to_the_peer_goes_again_after_connecting_again() {
        let gated = Gated::default();
        let link = ClipLink::start(Box::new(gated.clone())).unwrap();
        let (first, send) = collector();
        link.connect(send);
        assert_eq!(gated.change(text("a")), clip::Delivery::Sent);
        assert_eq!(gated.change(text("a")), clip::Delivery::Echo);
        link.disconnect();
        // The server may have started again, or another copy taken its
        // clipboard meanwhile.
        let (second, send) = collector();
        link.connect(send);
        assert_eq!(gated.change(text("a")), clip::Delivery::Sent);
        assert_eq!(
            *lock(&first),
            vec![Msg::ClipOffer {
                seq: 0,
                formats: text("a")
            }]
        );
        assert_eq!(
            *lock(&second),
            vec![Msg::ClipOffer {
                seq: 1,
                formats: text("a")
            }]
        );
    }

    #[test]
    fn a_change_that_did_not_go_goes_when_copied_again() {
        let gated = Gated::default();
        let link = ClipLink::start(Box::new(gated.clone())).unwrap();
        let (got, send) = collector();
        link.connect(send);
        link.disconnect();
        // Copied while not connected.
        assert_eq!(gated.change(text("x")), clip::Delivery::Unsent);
        let (first, send) = collector();
        link.connect(send);
        gated.change(text("x"));
        // Copied while the connection was going: the send failed.
        link.connect(|_| false);
        assert_eq!(gated.change(text("y")), clip::Delivery::Unsent);
        let (second, send) = collector();
        link.connect(send);
        assert_eq!(gated.change(text("y")), clip::Delivery::Sent);

        assert!(lock(&got).is_empty());
        assert_eq!(
            *lock(&first),
            vec![Msg::ClipOffer {
                seq: 0,
                formats: text("x")
            }]
        );
        assert_eq!(
            *lock(&second),
            vec![Msg::ClipOffer {
                seq: 2,
                formats: text("y")
            }]
        );
    }

    #[test]
    fn a_change_with_no_bytes_is_not_sent_and_empty_formats_are_left_out() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        let (got, send) = collector();
        link.connect(send);
        fake.change(text(""));
        let mut both = text("");
        both.push((MIME_PNG.to_owned(), vec![1, 2, 3]));
        fake.change(both);

        assert_eq!(
            *lock(&got),
            vec![Msg::ClipOffer {
                seq: 0,
                formats: vec![(MIME_PNG.to_owned(), vec![1, 2, 3])]
            }]
        );
    }

    /// A new file channel over loopback: this side's end, and the peer's.
    fn file_channel() -> [(proto::Conn, std::net::TcpStream); 2] {
        use proto::{Channel, Conn};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            Channel::peek(&s, Duration::from_secs(5)).unwrap();
            s.set_read_timeout(None).unwrap();
            let socket = s.try_clone().unwrap();
            let id = proto::Identity::generate().unwrap();
            let conn = Conn::server_for(s, "pw", &id, Channel::Files).unwrap();
            (conn, socket)
        });
        let s = std::net::TcpStream::connect(addr).unwrap();
        let socket = s.try_clone().unwrap();
        let conn = Conn::client_for(s, "pw", None, Channel::Files).unwrap();
        [accept.join().unwrap(), (conn, socket)]
    }

    #[test]
    fn received_files_stay_until_the_clipboard_took_the_next_ones() {
        let dir = std::env::temp_dir().join(format!("floe-client-placed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["one.txt", "two.txt"] {
            std::fs::write(dir.join(name), name).unwrap();
        }
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        let inner = link.inner.clone();
        let mine = Files::new(dir.join("in"), Box::new(move |f| inner.queue(f)));
        let peer = Files::new(dir.join("peer"), Box::new(|_| {}));
        let [here, there] = file_channel();
        mine.attach(here.0, here.1).unwrap();
        peer.attach(there.0, there.1).unwrap();
        let comes = |i: usize, name: &str| {
            peer.send(vec![dir.join(name)]).unwrap();
            // Another program holds the clipboard for a while.
            if i == 2 {
                wait_failed(&fake);
                assert_eq!(lock(&fake.sets).len(), 1);
            }
        };
        let path = |i: usize| files::files_of(&fake.wait_sets(i)[i - 1]).unwrap()[0].clone();
        comes(1, "one.txt");
        let one = path(1);
        *lock(&fake.fails) = 1;
        comes(2, "two.txt");
        assert!(one.exists(), "gone before the next ones were there");
        let two = path(2);
        for _ in 0..500 {
            if !one.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!one.exists());
        assert_eq!(std::fs::read(two).unwrap(), b"two.txt");
        drop((mine, peer));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_could_not_be_put_or_emptied_is_tried_again_until_something_newer() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        // Another program holds the clipboard for a while.
        *lock(&fake.fails) = 2;
        link.offer(1, text("A"));
        assert_eq!(fake.wait_sets(1), vec![text("A")]);
        assert_eq!(*lock(&fake.fails), 0);
        *lock(&fake.fails) = 1;
        link.clear(1);
        assert_eq!(fake.wait_sets(2)[1], Formats::new());

        // What came meanwhile goes in place of it, and soon.
        *lock(&fake.fails) = 1;
        link.offer(2, text("B"));
        wait_failed(&fake);
        let since = Instant::now();
        link.offer(3, text("C"));
        assert_eq!(fake.wait_sets(3)[2], text("C"));
        assert!(since.elapsed() < AGAIN[0], "{:?}", since.elapsed());

        // What was copied here meanwhile stays.
        link.connect(|_| true);
        *lock(&fake.fails) = 1;
        link.offer(4, text("D"));
        wait_failed(&fake);
        fake.change(text("here"));
        thread::sleep(AGAIN[0] * 2);
        assert_eq!(*lock(&fake.now), text("here"));
        assert_eq!(lock(&fake.sets).len(), 3);
    }

    fn wait_failed(fake: &FakeClipboard) {
        for _ in 0..500 {
            if *lock(&fake.fails) == 0 {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("not put at all");
    }

    #[test]
    fn connecting_and_disconnecting_do_not_wait_for_a_slow_set() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        // An earlier peer: the hub connects as soon as it starts the link.
        link.connect(|_| true);
        link.disconnect();
        let (started_tx, started) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        *lock(&fake.hold) = Some((started_tx, go_rx));
        link.offer(1, text("A"));
        started.recv_timeout(Duration::from_secs(5)).unwrap();

        let (got, send) = collector();
        let (done_tx, done) = mpsc::channel();
        let (link_ref, fake_ref) = (&link, &fake);
        let waited = thread::scope(|s| {
            s.spawn(move || {
                link_ref.connect(send);
                fake_ref.change(text("a"));
                link_ref.disconnect();
                fake_ref.change(text("b"));
                done_tx.send(()).unwrap();
            });
            let r = done.recv_timeout(Duration::from_secs(2));
            go.send(()).unwrap();
            r
        });
        assert!(waited.is_ok(), "connect or disconnect waited for the set");
        assert_eq!(
            *lock(&got),
            vec![Msg::ClipOffer {
                seq: 0,
                formats: text("a")
            }]
        );
        // What was copied here meanwhile is newer than what was being put.
        *lock(&fake.hold) = None;
        link.offer(2, text("B"));
        assert_eq!(fake.wait_sets(1), vec![text("B")]);
    }

    #[test]
    fn an_emptied_clipboard_empties_the_offer_on_the_peer_once() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        let (got, send) = collector();
        fake.change(text("before"));
        fake.change(Formats::new());
        link.connect(send);
        fake.change(text("pw"));
        fake.change(Formats::new());
        fake.change(Formats::new());
        fake.change(text("b"));
        // Gone too large to send: what the peer holds is not this side's.
        let room = proto::MAX_FRAME_LEN - clip::offer_len(&text(""));
        fake.change(vec![(MIME_TEXT.to_owned(), vec![b'x'; room + 1])]);
        fake.change(Formats::new());
        assert_eq!(
            *lock(&got),
            vec![
                Msg::ClipOffer {
                    seq: 0,
                    formats: text("pw")
                },
                Msg::ClipClear { seq: 0 },
                Msg::ClipOffer {
                    seq: 1,
                    formats: text("b")
                },
            ]
        );
    }

    #[test]
    fn the_peers_clear_empties_its_offer_only_while_it_is_there() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        link.offer(5, text("pw"));
        assert_eq!(fake.wait_sets(1), vec![text("pw")]);
        link.clear(4);
        link.clear(5);
        link.clear(5);
        assert_eq!(fake.wait_sets(2), vec![text("pw"), Formats::new()]);

        link.offer(6, text("q"));
        assert_eq!(fake.wait_sets(3).len(), 3);
        fake.change(text("copied since"));
        link.clear(6);
        link.offer(7, text("r"));
        assert_eq!(
            fake.wait_sets(4),
            vec![text("pw"), Formats::new(), text("q"), text("r")]
        );
    }

    #[test]
    fn an_offer_older_than_a_change_of_the_peer_heard_first_is_dropped() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        // Files on, with no channel: nothing is written under the folder.
        let root = std::env::temp_dir().join(format!(
            "floe-cliplink-test-order-{}-{:x}",
            std::process::id(),
            files::copy_id()
        ));
        let f = Arc::new(Files::with_changes(
            root,
            Box::new(|_| {}),
            link.seq.clone(),
        ));
        *lock(&link.files) = Some(f.clone());
        let last = |link: &ClipLink| *lock(&link.last);

        link.offer(6, text("newer"));
        assert_eq!(fake.wait_sets(1), vec![text("newer")]);
        // Copied before it on the peer, come after it.
        link.offer(4, text("older"));
        assert_eq!(last(&link), Some(6), "dropped");
        // Files the peer copied after this text came first on the file
        // channel.
        assert!(f.peer_change(8));
        link.offer(7, text("older than the files"));
        assert_eq!(last(&link), Some(6), "dropped");
        // Another run of the peer numbers its changes anew.
        link.detach_files();
        link.offer(0, text("restarted"));
        assert_eq!(last(&link), Some(0));
        assert_eq!(fake.wait_sets(2), vec![text("newer"), text("restarted")]);

        // Changes here take their numbers from the same count as the
        // copies of files.
        let (got, send) = collector();
        link.connect(send);
        fake.change(text("a"));
        assert_eq!(
            *lock(&got),
            vec![Msg::ClipOffer {
                seq: 0,
                formats: text("a")
            }]
        );
        assert_eq!(f.route(text("b")).map(|(seq, _)| seq), Some(1));
    }

    #[test]
    fn offers_waiting_for_a_slow_clipboard_collapse_to_the_newest() {
        let fake = FakeClipboard::default();
        let (started_tx, started) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        *lock(&fake.hold) = Some((started_tx, go_rx));
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();

        link.offer(1, text("A"));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        link.offer(2, text("B"));
        link.offer(3, text("C"));
        go.send(()).unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        go.send(()).unwrap();
        assert_eq!(fake.wait_sets(2), vec![text("A"), text("C")]);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(lock(&fake.sets).len(), 2);
    }

    #[test]
    fn dropping_ends_the_setter_and_releases_the_clipboard_and_peer() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        let (got, send) = collector();
        link.connect(send);
        link.offer(1, text("A"));
        assert_eq!(fake.wait_sets(1), vec![text("A")]);
        // The peer's sender is the only other owner of `got`.
        assert_eq!(Arc::strong_count(&got), 2);
        drop(link);
        assert_eq!(Arc::strong_count(&got), 1);
        for _ in 0..500 {
            if *lock(&fake.dropped) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(*lock(&fake.dropped));
    }

    #[test]
    fn dropping_does_not_wait_for_a_slow_set() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        link.connect(|_| true);
        let (started_tx, started) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        *lock(&fake.hold) = Some((started_tx, go_rx));
        link.offer(1, text("A"));
        started.recv_timeout(Duration::from_secs(5)).unwrap();

        // Floe ends and the input backend drops the link.
        let (done_tx, done) = mpsc::channel();
        let dropping = thread::spawn(move || {
            drop(link);
            done_tx.send(()).unwrap();
        });
        let waited = done.recv_timeout(Duration::from_secs(2));
        go.send(()).unwrap();
        dropping.join().unwrap();
        assert!(waited.is_ok(), "the drop waited for the set");
        // Nothing is put any more, and the clipboard goes.
        for _ in 0..500 {
            if *lock(&fake.dropped) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(*lock(&fake.dropped));
        assert!(lock(&fake.sets).is_empty());
    }

    #[test]
    fn describe_lists_types_and_sizes() {
        let mut f = text("hello");
        f.push((MIME_PNG.to_owned(), vec![0; 300]));
        assert_eq!(
            describe(&f),
            "text/plain;charset=utf-8 5 B, image/png 300 B"
        );
        assert_eq!(describe(&[]), "");
    }

    #[test]
    fn an_offer_waits_for_a_change_here_being_read_and_goes_unless_it_is_newer() {
        let fp = |t: &str| clip::fingerprint(&text(t)).unwrap();
        for (copied, goes) in [("held", true), ("newer", false)] {
            let gated = Gated::default();
            let link = ClipLink::start(Box::new(gated.clone())).unwrap();
            let (_got, send) = collector();
            link.connect(send);
            assert_eq!(gated.change(text("held")), clip::Delivery::Sent);
            let g = gated.0.begin_read();
            link.offer(7, text("offer"));
            until(|| gated.1.load(Ordering::Acquire) > 0);
            thread::sleep(Duration::from_millis(100));
            gated.0.deliver(g, text(copied));
            // There once the peer can clear it.
            let wait = Duration::from_millis(if goes { 10_000 } else { 200 });
            let (start, mut went) = (Instant::now(), false);
            while !went && start.elapsed() < wait {
                went = gated.0.peer_clear(fp("offer"));
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(went, goes, "{copied}");
        }
    }

    #[test]
    fn an_offer_emptied_while_it_is_taken_in_is_emptied_and_the_next_one_stays() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        let large = vec![(MIME_TEXT.to_owned(), vec![b'x'; 4 << 20])];
        link.offer(1, large.clone());
        link.clear(1);
        assert_eq!(fake.wait_sets(2), vec![large, Formats::new()]);
        let large = vec![(MIME_TEXT.to_owned(), vec![b'y'; 4 << 20])];
        link.offer(2, large);
        link.offer(3, text("last"));
        link.clear(2);
        for _ in 0..500 {
            if *lock(&fake.now) == text("last") {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(50));
        assert_eq!(*lock(&fake.now), text("last"));
    }

    #[test]
    fn what_is_copied_here_stays_whatever_of_the_peers_was_on_its_way_there() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        link.connect(|_| true);
        let (started_tx, started) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        *lock(&fake.hold) = Some((started_tx, go_rx));
        link.offer(1, text("on its way"));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        link.offer(2, text("waits"));
        fake.change(text("here"));
        *lock(&fake.now) = text("here");
        go.send(()).unwrap();
        // What the peer copies after it goes there.
        link.offer(3, text("last"));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(*lock(&fake.now), text("here"));
        go.send(()).unwrap();
        assert_eq!(fake.wait_sets(1), vec![text("last")]);
    }

    #[test]
    fn what_is_copied_here_stays_though_a_large_offer_was_being_taken_in() {
        // Twice as large each time, until the copy here comes in time.
        for size in (18..=26).map(|n| 1 << n) {
            let fake = FakeClipboard::default();
            let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
            link.connect(|_| true);
            link.offer(1, vec![(MIME_TEXT.to_owned(), vec![b'x'; size])]);
            while !lock(&link.inner.incoming).jobs.is_empty() {
                thread::yield_now();
            }
            fake.change(text("here"));
            if !lock(&fake.sets).is_empty() {
                continue;
            }
            link.offer(2, text("last"));
            let sets = fake.wait_sets(1);
            if sets[0] != text("last") {
                // It was being put by then.
                continue;
            }
            assert_eq!(sets, vec![text("last")]);
            return;
        }
        panic!("taken in at once");
    }

    #[test]
    fn a_link_that_goes_puts_nothing_though_a_change_here_is_being_read() {
        let gated = Gated::default();
        let link = ClipLink::start(Box::new(gated.clone())).unwrap();
        link.connect(|_| true);
        let _read = gated.0.begin_read();
        link.offer(7, text("offer"));
        thread::sleep(Duration::from_millis(50));
        drop(link);
        // The setter ends, and its clipboard with it.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&gated.0) > 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(Arc::strong_count(&gated.0), 1, "still waiting");
        assert!(
            !gated
                .0
                .peer_clear(clip::fingerprint(&text("offer")).unwrap())
        );
    }

    #[test]
    fn jobs_keep_their_order_and_a_set_drops_the_sets_waiting() {
        let mut q = Incoming::default();
        q.push(Job::Set(Set::Files(text("a"), None)));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        q.push(Job::Withdraw(1));
        q.push(Job::Set(Set::Files(text("b"), None)));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        q.push(Job::Withdraw(2));
        q.push(Job::Set(Set::Files(text("c"), None)));
        let got: Vec<String> = q
            .jobs
            .iter()
            .map(|j| match j {
                Job::Set(Set::Files(f, _)) => format!("set {}", String::from_utf8_lossy(&f[0].1)),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                Job::Withdraw(id) => format!("withdraw {id}"),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                Job::Offer(..) => "offer".into(),
                Job::Set(Set::Offer(seq, _)) => format!("offer {seq}"),
                Job::Clear(seq) => format!("clear {seq}"),
            })
            .collect();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert_eq!(got, ["withdraw 1", "withdraw 2", "set c"]);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        assert_eq!(got, ["set c"]);
    }

    #[cfg(target_os = "linux")]
    mod mount_paste {
        use super::*;
        use std::fs;
        use std::io::{Read, Write};
        use std::path::Path;
        use std::process::{Command, Stdio};
        use std::sync::atomic::AtomicU64;
        use std::time::Instant;

        use clip::files::MIME_FILES;
        use dnd::stream::Feed;

        /// A folder removed again when dropped.
        struct TempDir(PathBuf);

        impl TempDir {
            fn new(tag: &str) -> TempDir {
                static N: AtomicU64 = AtomicU64::new(0);
                let p = std::env::temp_dir().join(format!(
                    "floe-client-paste-{tag}-{}-{}",
                    std::process::id(),
                    N.fetch_add(1, Ordering::Relaxed)
                ));
                fs::create_dir_all(&p).unwrap();
                TempDir(p)
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        fn data(n: usize, seed: u8) -> Vec<u8> {
            (0..n)
                .map(|i| ((i % 251) as u8).wrapping_add(seed))
                .collect()
        }

        /// A copy `id` of one file `a.bin` of `size` bytes coming into `t`.
        fn copy(t: &TempDir, id: u64, size: u64) -> Arc<Feed> {
            let dir = t.0.join(format!("{id:016x}"));
            fs::create_dir_all(&dir).unwrap();
            let entry = files::Entry {
                name: "a.bin".into(),
                size,
                dir: false,
                src: None,
                meta: Default::default(),
            };
            Feed::new(id, dir, Arc::from(vec![entry]))
        }

        fn mounted(dir: &Path) -> bool {
            let mounts = fs::read_to_string("/proc/self/mounts").unwrap();
            let dir = dir.to_str().unwrap();
            mounts.lines().any(|l| l.split(' ').nth(1) == Some(dir))
        }

        fn can_mount() -> bool {
            let helper = std::env::var_os("PATH").is_some_and(|p| {
                std::env::split_paths(&p).any(|d| d.join("fusermount3").is_file())
            });
            if Path::new("/dev/fuse").exists() && helper {
                return true;
            }
            eprintln!("no /dev/fuse or fusermount3 here: FUSE mount test skipped");
            false
        }

        /// Waits up to 20 s for `f`.
        fn until(f: impl Fn() -> bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(20);
            while Instant::now() < deadline {
                if f() {
                    return true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            f()
        }

        fn paths(p: &Path) -> Formats {
            vec![
                (MIME_FILES.to_owned(), files::uri_list(&[p.to_path_buf()])),
                clip::mark::kde_secret_hint(),
            ]
        }

        #[test]
        fn the_clipboard_holds_one_mount_and_lets_go_of_it_once() {
            let mut h = Holding::default();
            assert_eq!(h.put(1, 'a'), None);
            assert_eq!(h.put(2, 'b'), Some('a'), "the one before");
            assert_eq!(h.withdraw(1), None, "not held");
            assert_eq!(h.withdraw(2), Some('b'));
            assert_eq!(h.withdraw(2), None, "once");
            h.put(3, 'c');
            assert_eq!(h.changed(), Some('c'));
            assert_eq!(h.changed(), None);
        }

        #[test]
        fn once_the_clipboard_refused_a_mount_copies_are_not_mounted() {
            if !can_mount() {
                return;
            }
            let t = TempDir::new("refused");
            let root = t.0.join("stream");
            let fake = FakeClipboard::default();
            *lock(&fake.refuse) = true;
            let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
            let paste = link.mount_paste_in(root.clone());

            let first = paste.offer(copy(&t, 43, 10)).wait(Duration::from_secs(5));
            assert!(
                matches!(&first, Err(e) if e.starts_with("refused")),
                "{first:?}"
            );
            assert!(until(|| !mounted(&root.join("000000000000002b"))));
            *lock(&fake.refuse) = false;
            let second = paste.offer(copy(&t, 44, 10)).wait(Duration::from_secs(5));
            assert!(second.is_err(), "{second:?}");
            assert!(!root.join("000000000000002c").exists(), "not mounted");
            assert!(lock(&fake.sets).is_empty());
        }

        #[test]
        fn a_copy_coming_in_is_not_held_up_by_a_change_here_being_read() {
            if !can_mount() {
                return;
            }
            let t = TempDir::new("held-up");
            let gated = Gated::default();
            let link = ClipLink::start(Box::new(gated.clone())).unwrap();
            link.connect(|_| true);
            let paste = link.mount_paste_in(t.0.join("stream"));
            // Alone, and behind an offer that waits.
            for (id, before) in [(51, false), (52, true)] {
                let read = gated.0.begin_read();
                if before {
                    link.offer(7, text("offer"));
                    thread::sleep(Duration::from_millis(50));
                }
                let asked = Instant::now();
                let answer = paste.offer(copy(&t, id, 10)).wait(Duration::from_secs(20));
                let took = asked.elapsed();
                gated.0.deliver(read, text("here"));
                assert!(answer.is_err(), "it goes there once in");
                assert!(took < Duration::from_secs(3), "{before}: {took:?}");
            }
            // `t` goes only once the thread that mounts in it ended, and
            // nothing is mounted there.
            let inner = Arc::downgrade(&link.inner);
            drop((paste, link, gated));
            assert!(until(|| inner.strong_count() == 0));
            for id in [51, 52] {
                let dir = t.0.join(format!("stream/{id:016x}"));
                assert!(until(|| !dir.exists()), "{id}");
            }
        }

        #[test]
        fn an_offer_given_up_on_is_not_mounted() {
            let t = TempDir::new("given-up");
            let root = t.0.join("stream");
            let feed = copy(&t, 41, 10);
            let fake = FakeClipboard::default();
            let (started_tx, started) = mpsc::channel();
            let (go, go_rx) = mpsc::channel();
            *lock(&fake.hold) = Some((started_tx, go_rx));
            let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
            let paste = link.mount_paste_in(root.clone());

            link.offer(1, text("A"));
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            let answer = paste.offer(feed);
            assert!(answer.wait(Duration::from_millis(20)).is_err());
            go.send(()).unwrap();
            link.offer(2, text("B"));
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            go.send(()).unwrap();
            assert_eq!(fake.wait_sets(2), vec![text("A"), text("B")]);
            assert!(!root.exists(), "nothing mounted");
        }

        /// Writes `body` into `path` in pieces, telling `feed` of each.
        fn write_slowly(feed: &Feed, path: &Path, body: &[u8]) {
            let mut f = fs::File::create_new(path).unwrap();
            for piece in body.chunks(256 << 10) {
                f.write_all(piece).unwrap();
                feed.progress();
                thread::sleep(Duration::from_millis(20));
            }
        }

        #[test]
        fn a_paste_copies_a_copy_as_it_comes_and_its_mount_stays_until_the_clipboard_changes() {
            if !can_mount() {
                return;
            }
            let t = TempDir::new("cp");
            let root = t.0.join("stream");
            let body = data(3 * 1024 * 1024 + 17, 1);
            let feed = copy(&t, 42, body.len() as u64);
            let fake = FakeClipboard::default();
            let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
            let (sent, send) = collector();
            link.connect(send);
            let paste = link.mount_paste_in(root.clone());

            assert_eq!(
                paste.offer(feed.clone()).wait(Duration::from_secs(5)),
                Ok(())
            );
            let dir = root.join("000000000000002a");
            let path = dir.join("a.bin");
            assert_eq!(fake.wait_sets(1), vec![paths(&path)]);
            assert!(mounted(&dir));
            assert_eq!(fs::metadata(&path).unwrap().len(), body.len() as u64);
            assert!(!feed.reading(), "nobody pastes yet");

            let out = t.0.join("out.bin");
            let mut cp = Command::new("cp").arg(&path).arg(&out).spawn().unwrap();
            let writer = {
                let (feed, body) = (feed.clone(), body.clone());
                thread::spawn(move || {
                    write_slowly(&feed, &feed.dir().join("a.bin"), &body);
                    thread::sleep(Duration::from_millis(300));
                    feed.done();
                })
            };
            assert!(until(|| feed.reading()), "a paste reads it");
            assert_eq!(cp.try_wait().unwrap(), None, "cp waits for the file");
            assert!(cp.wait().unwrap().success());
            writer.join().unwrap();
            assert!(fs::read(&out).unwrap() == body, "same bytes");

            thread::sleep(dnd::stream_linux::QUIET + Duration::from_secs(1));
            assert!(mounted(&dir), "kept while the clipboard holds its paths");
            fake.change(text("newer"));
            assert!(
                until(|| !mounted(&dir)),
                "let go once the clipboard changed"
            );
            assert!(until(|| !dir.exists()));
            assert_eq!(lock(&sent).len(), 1, "the change went to the peer");
        }

        #[test]
        fn a_copy_that_fails_before_its_file_is_in_fails_the_paste_and_goes_off() {
            if !can_mount() {
                return;
            }
            let t = TempDir::new("bad");
            let root = t.0.join("stream");
            let body = data(1024 * 1024, 5);
            let feed = copy(&t, 43, body.len() as u64);
            // Half of the file is in when the copy fails.
            fs::write(feed.dir().join("a.bin"), &body[..body.len() / 2]).unwrap();
            let fake = FakeClipboard::default();
            let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
            let paste = link.mount_paste_in(root.clone());

            assert_eq!(
                paste.offer(feed.clone()).wait(Duration::from_secs(5)),
                Ok(())
            );
            let dir = root.join("000000000000002b");
            let path = dir.join("a.bin");
            assert_eq!(fake.wait_sets(1), vec![paths(&path)]);
            let failing = {
                let feed = feed.clone();
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(300));
                    feed.fail("SHA-256 does not match");
                })
            };
            let cp = Command::new("cp")
                .arg(&path)
                .arg(t.0.join("out.bin"))
                .stderr(Stdio::piped())
                .output()
                .unwrap();
            failing.join().unwrap();
            assert!(!cp.status.success());
            let err = String::from_utf8_lossy(&cp.stderr);
            assert!(err.contains("Input/output error"), "{err}");

            paste.withdraw(7);
            thread::sleep(Duration::from_millis(100));
            assert_eq!(lock(&fake.sets).len(), 1, "another copy: nothing");
            assert!(mounted(&dir), "still held");
            paste.withdraw(43);
            assert!(until(|| !mounted(&dir)), "let go, failed");
            assert_eq!(
                fake.wait_sets(2),
                vec![paths(&path), Formats::new()],
                "its paths taken off"
            );
            paste.withdraw(43);
            thread::sleep(Duration::from_millis(100));
            assert_eq!(lock(&fake.sets).len(), 2, "once");

            // A copy in whole, read, then a change while no peer is on.
            let body = data(70_000, 9);
            let feed = copy(&t, 44, body.len() as u64);
            fs::write(feed.dir().join("a.bin"), &body).unwrap();
            feed.done();
            assert_eq!(paste.offer(feed).wait(Duration::from_secs(5)), Ok(()));
            let dir = root.join("000000000000002c");
            assert_eq!(fake.wait_sets(3)[2], paths(&dir.join("a.bin")));
            assert!(fs::read(dir.join("a.bin")).unwrap() == body);
            link.disconnect();
            fake.change(text("newer"));
            assert!(
                until(|| !mounted(&dir)),
                "let go once the clipboard changed"
            );
            assert!(until(|| !dir.exists()));
        }

        #[test]
        fn a_copy_taken_off_leaves_what_the_clipboard_holds() {
            if !can_mount() {
                return;
            }
            let t = TempDir::new("off");
            let root = t.0.join("stream");
            let feed = copy(&t, 45, 10);
            let fake = FakeClipboard::default();
            let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
            let (sent, send) = collector();
            link.connect(send);
            let paste = link.mount_paste_in(root.clone());

            assert_eq!(
                paste.offer(feed.clone()).wait(Duration::from_secs(5)),
                Ok(())
            );
            let dir = root.join("000000000000002d");
            assert_eq!(fake.wait_sets(1), vec![paths(&dir.join("a.bin"))]);
            let big = text("copied by hand, more than a message takes");
            fake.change_unseen(big.clone());
            feed.fail("called off");
            paste.withdraw(45);
            assert!(until(|| !mounted(&dir)), "let go");
            thread::sleep(Duration::from_millis(100));
            assert_eq!(*lock(&fake.now), big, "left as it is");
            assert_eq!(lock(&fake.sets).len(), 1);
            assert!(lock(&sent).is_empty());
        }

        #[test]
        fn a_mount_held_when_the_link_goes_stays_until_its_files_are_read() {
            if !can_mount() {
                return;
            }
            let t = TempDir::new("gone");
            let root = t.0.join("stream");
            let body = data(2 * 1024 * 1024 + 5, 3);
            let dir = t.0.join("000000000000002e");
            fs::create_dir_all(&dir).unwrap();
            let entries: Vec<files::Entry> = ["a.bin", "b.bin"]
                .into_iter()
                .map(|name| files::Entry {
                    name: name.into(),
                    size: body.len() as u64,
                    dir: false,
                    src: None,
                    meta: Default::default(),
                })
                .collect();
            let feed = Feed::new(46, dir, Arc::from(entries));
            let fake = FakeClipboard::default();
            let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
            let paste = link.mount_paste_in(root.clone());

            assert_eq!(
                paste.offer(feed.clone()).wait(Duration::from_secs(5)),
                Ok(())
            );
            let dir = root.join("000000000000002e");
            // A paste copying the files one by one is at the first.
            let mut first = fs::File::open(dir.join("a.bin")).unwrap();
            drop(link);
            assert!(until(|| *lock(&fake.dropped)), "the link is gone");
            drop(fake);
            let writer = {
                let (feed, body) = (feed.clone(), body.clone());
                thread::spawn(move || {
                    for name in ["a.bin", "b.bin"] {
                        write_slowly(&feed, &feed.dir().join(name), &body);
                    }
                    feed.done();
                })
            };
            let mut got = Vec::new();
            first.read_to_end(&mut got).unwrap();
            assert!(got == body, "same bytes");
            drop(first);
            let next = fs::read(dir.join("b.bin"));
            writer.join().unwrap();
            assert!(next.is_ok_and(|b| b == body), "the next file is there");
            assert!(until(|| !mounted(&dir)), "let go once read");
        }
    }

    /// A paste through the NFS mount: macOS only.
    #[cfg(target_os = "macos")]
    mod mount_paste_mac {
        use super::*;
        use std::fs;
        use std::io::Write;
        use std::path::Path;
        use std::process::Command;
        use std::time::Instant;

        use clip::files::MIME_FILES;
        use dnd::stream::Feed;

        fn mounted(dir: &Path) -> bool {
            let Ok(parent) = fs::canonicalize(dir.parent().unwrap()) else {
                return false;
            };
            let dir = parent.join(dir.file_name().unwrap());
            let out = Command::new("/sbin/mount").output().unwrap();
            let want = format!(" on {} (", dir.display());
            String::from_utf8_lossy(&out.stdout).contains(&want)
        }

        fn until(f: impl Fn() -> bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                if f() {
                    return true;
                }
                thread::sleep(Duration::from_millis(50));
            }
            f()
        }

        #[test]
        fn a_paste_copies_a_copy_as_it_comes_and_its_mount_goes_once_the_clipboard_changes() {
            let t =
                std::env::temp_dir().join(format!("floe-client-paste-nfs-{}", std::process::id()));
            let _ = fs::remove_dir_all(&t);
            let copy = t.join("000000000000002a");
            fs::create_dir_all(&copy).unwrap();
            let root = t.join("stream");
            let body: Vec<u8> = (0..3 * 1024 * 1024 + 17).map(|i| (i % 251) as u8).collect();
            let entry = files::Entry {
                name: "a.bin".into(),
                size: body.len() as u64,
                dir: false,
                src: None,
                meta: Default::default(),
            };
            let feed = Feed::new(42, copy, Arc::from(vec![entry]));
            let fake = FakeClipboard::default();
            let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
            let paste = link.mount_paste_in(root.clone());

            assert_eq!(
                paste.offer(feed.clone()).wait(Duration::from_secs(5)),
                Ok(())
            );
            let dir = root.join("000000000000002a");
            let path = dir.join("a.bin");
            assert_eq!(
                fake.wait_sets(1),
                vec![vec![
                    (MIME_FILES.to_owned(), files::uri_list(&[path.clone()])),
                    clip::mark::kde_secret_hint(),
                ]]
            );
            assert!(mounted(&dir));
            assert_eq!(fs::metadata(&path).unwrap().len(), body.len() as u64);

            let out = t.join("out.bin");
            let mut cp = Command::new("cp").arg(&path).arg(&out).spawn().unwrap();
            let writer = {
                let (feed, body) = (feed.clone(), body.clone());
                thread::spawn(move || {
                    let mut f = fs::File::create_new(feed.dir().join("a.bin")).unwrap();
                    for piece in body.chunks(256 << 10) {
                        f.write_all(piece).unwrap();
                        feed.progress();
                        thread::sleep(Duration::from_millis(50));
                    }
                    thread::sleep(Duration::from_millis(300));
                    feed.done();
                })
            };
            assert!(until(|| feed.reading()), "a paste reads it");
            assert_eq!(cp.try_wait().unwrap(), None, "cp waits for the file");
            assert!(cp.wait().unwrap().success());
            writer.join().unwrap();
            assert!(fs::read(&out).unwrap() == body, "same bytes");

            thread::sleep(dnd::stream_nfs::QUIET + Duration::from_secs(1));
            assert!(mounted(&dir), "kept while the clipboard holds its paths");
            link.disconnect();
            fake.change(text("newer"));
            assert!(
                until(|| !mounted(&dir)),
                "let go once the clipboard changed"
            );
            assert!(until(|| !dir.exists()));
            drop(link);
            let _ = fs::remove_dir_all(&t);
        }
    }
}
