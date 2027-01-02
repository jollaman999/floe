//! The local clipboard, shared with the clients through the hub.
//!
//! Changes another program makes go to the hub as `ClipOffer`. Offers from a
//! client are put on the clipboard by a thread of their own, so a slow
//! clipboard (an image to convert, another program holding it) does not hold
//! up the connection; when several arrive meanwhile only the newest is put.
//!
//! With [`ClipLink::use_files`], files copied in a file manager go to every
//! client as files over its file channel (see `clip::files` and
//! [`FileShare`]) instead of in `ClipOffer`, and files a client copied are put
//! on the clipboard when they have all come in; on Linux with FUSE, and on
//! macOS, as they start coming in instead, mounted ([`MountPaste`]), so a
//! paste copies them as they come, unless the clipboard drops the mounted
//! paths (macOS does, for files on a network volume). On Linux a paste
//! cancelled in the file manager calls the copy off
//! ([`dnd::stream_linux::stop_copies_with`]); macOS does not tell (see
//! `dnd::stream_nfs`). The file share lives apart from this link, so file
//! drags work without a clipboard too.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use clip::age::Moment;
use clip::files::{self, Paste};
use clip::{Clipboard, Formats, OnChange};
use proto::Msg;

use crate::filelink::{FileShare, Left};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use clip::files::Answer;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use dnd::stream::Feed;
#[cfg(target_os = "linux")]
use dnd::stream_linux::Mount;
#[cfg(target_os = "macos")]
use dnd::stream_nfs::Mount;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::Weak;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::atomic::AtomicBool;

fn note(msg: &str) {
    log!("{msg}");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn log(args: std::fmt::Arguments<'_>) {
    crate::log_line(args);
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the setter thread does, in the order asked.
enum Job {
    /// Puts these, of this fingerprint: what the peer offered, or a copy
    /// that came in.
    Set(Formats, Option<u64>),
    /// Mounts a copy coming in, in the folder given, and puts its paths
    /// ([`MountPaste`]).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Offer(Arc<Feed>, Answer, PathBuf),
    /// Lets go of the mount of copy `id`, if the clipboard holds its paths.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Withdraw(u64),
    /// Empties the clipboard if it still holds the client's offer of this
    /// fingerprint (`ClipClear`).
    Clear(u64),
}

/// What went to the clients last ([`ClipLink::joined`]), with its
/// fingerprint: found once, and only when a client connects, as that takes
/// as long as it is large.
#[derive(Debug)]
pub(crate) struct Shown {
    pub formats: Arc<Formats>,
    fp: OnceLock<Option<u64>>,
}

impl Shown {
    fn new(formats: Formats) -> Shown {
        Shown {
            formats: Arc::new(formats),
            fp: OnceLock::new(),
        }
    }

    /// Its fingerprint; found here, or waited for, if it is not known yet.
    fn fp(&self) -> Option<u64> {
        *self.fp.get_or_init(|| clip::fingerprint(&self.formats))
    }
}

/// What a client that connects is to get ([`ClipLink::joined`]).
#[derive(Debug)]
pub(crate) enum Joined {
    Nothing,
    Held(Arc<Formats>),
    /// This, if [`ClipLink::still_shared`] says so: finding that out takes
    /// as long as it is large.
    Maybe(Arc<Shown>),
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

/// Jobs waiting for the clipboard, and the order of its changes: whatever
/// comes, from a client or from a program here, takes its turn here as it
/// comes, so the last to come is what the clipboard ends up with.
#[derive(Default)]
struct Incoming {
    jobs: VecDeque<Job>,
    /// Counts the changes: an offer of a client's that takes long to get
    /// ready goes on the clipboard only when it is still the last.
    turn: u64,
    /// `turn` as the set pushed last came: of the one waiting, if any.
    set: u64,
    /// Counts those of programs here ([`Inner::put`]).
    here: u64,
    /// The offer that is the last change, until the clipboard holds it: it
    /// is not ready yet, waits to be put, or is being put.
    putting: Option<Arc<Formats>>,
    /// The changes here on their way to the hub, which has yet to hear of
    /// them ([`ClipLink::heard`]).
    unheard: u32,
    closed: bool,
}

impl Incoming {
    /// Adds `job` last. A set drops the sets waiting: it puts over them.
    fn push(&mut self, job: Job) {
        match job {
            Job::Set(..) => {
                self.jobs.retain(|j| !matches!(j, Job::Set(..)));
                self.changed();
                self.set = self.turn;
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Job::Offer(..) => self.changed(),
            _ => {}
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

    fn changed(&mut self) {
        self.turn += 1;
        self.putting = None;
    }

    /// A program here changed the clipboard: what waits to go there is
    /// older and does not go any more.
    fn changed_here(&mut self) {
        self.changed();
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
    /// The mount whose paths the clipboard holds, if any.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    held: Arc<Mutex<Holding<Mount>>>,
    /// The clipboard dropped the paths of a mount ([`MountPaste`]).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mounts_refused: AtomicBool,
}

impl Inner {
    /// Hands `formats` to the setter thread.
    fn queue(&self, formats: Formats) {
        let fp = clip::fingerprint(&formats);
        self.ask(Job::Set(formats, fp));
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
                note("clipboard emptied: the client emptied its own");
                (self.releaser())();
            }
            Ok(false) => note("clipboard not emptied: it changed since the client's offer"),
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

type FilesSlot = Mutex<Option<Arc<FileShare>>>;

pub(crate) struct ClipLink {
    inner: Arc<Inner>,
    /// `seq` of the next clipboard change here; kept across connections,
    /// and shared with what else numbers the changes the clients hear of
    /// ([`ClipLink::numbered`]).
    seq: Arc<AtomicU32>,
    /// `seq` and fingerprint of the client's offer put last, for its
    /// `ClipClear`.
    last: Mutex<Option<(u32, u64)>>,
    files: Arc<FilesSlot>,
    /// What the clients that went left of the share given last: what is
    /// copied here while none is there is newer.
    left: Arc<Mutex<Option<Left>>>,
    /// Where local changes go while connected ([`ClipLink::connect`]).
    /// Apart from the clipboard, so that connecting does not wait for a
    /// slow set.
    peer: Arc<Mutex<Option<OnChange>>>,
    /// The clipboard reports its changes to `peer` from the first
    /// [`ClipLink::connect`] or [`ClipLink::disconnect`] on: until then
    /// nothing watches it.
    watching: Once,
    /// What went to the clients last, the server's own or a client's put
    /// here, for a client that connects later ([`ClipLink::joined`]).
    now: Arc<Mutex<Option<Arc<Shown>>>>,
    /// What the clipboard takes the clients to hold.
    sharing: Option<clip::Sharing>,
    /// The clipboard as one that takes a copy before it is in
    /// ([`Clipboard::paste`]), as it said when the link started: the
    /// hub does not wait for a slow set to ask it again.
    paste: Option<Arc<dyn Paste>>,
}

/// "text/plain;charset=utf-8 5 B, image/png 300 B", for the log.
pub(crate) fn describe(formats: &[(String, Vec<u8>)]) -> String {
    clip::sizes_said(formats.iter().map(|(m, d)| (m.as_str(), d.len())))
}

impl ClipLink {
    pub fn start(clipboard: Box<dyn Clipboard + Send>) -> io::Result<ClipLink> {
        let sharing = clipboard.sharing();
        let paste = clipboard.paste();
        let inner = Arc::new(Inner {
            clipboard: Mutex::new(clipboard),
            incoming: Arc::default(),
            wake: Condvar::new(),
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
            left: Arc::default(),
            peer: Arc::default(),
            watching: Once::new(),
            now: Arc::default(),
            sharing,
            paste,
        })
    }

    /// Numbers the clipboard changes here with `seq`, the `seq` of the next
    /// one, in place of a count of its own: the hub numbers the offers it
    /// passes on, and the file share its copies, from the same count (see
    /// `Msg::ClipOffer`).
    pub fn numbered(mut self, seq: Arc<AtomicU32>) -> ClipLink {
        self.seq = seq;
        self
    }

    /// Whether the cursor, and with it the keys, is on a client from now on:
    /// nobody copies anything here meanwhile.
    pub fn away(&self, away: bool) {
        if let Some(s) = &self.sharing {
            s.away(away);
        }
    }

    /// Shares copied files through `share` too, and puts the copies it
    /// receives on the clipboard, until this link is dropped.
    pub fn use_files(&self, share: Arc<FileShare>) {
        let paste = self.paste.clone();
        self.share_files(share, |link| paste.or_else(|| link.mount_paste()));
    }

    /// [`ClipLink::use_files`], copies going on what `paste` gives as they
    /// start coming in.
    pub(crate) fn share_files(
        &self,
        share: Arc<FileShare>,
        paste: impl FnOnce(&Self) -> Option<Arc<dyn Paste>>,
    ) {
        let inner = Arc::downgrade(&self.inner);
        share.deliver_to(Some(Arc::new(move |formats| {
            if let Some(inner) = inner.upgrade() {
                inner.queue(formats);
            }
        })));
        share.paste_to(paste(self));
        #[cfg(target_os = "linux")]
        dnd::stream_linux::stop_copies_with(log, clip::files::cancel_copy);
        *lock(&self.left) = Some(share.left());
        *lock(&self.files) = Some(share);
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

    /// Stops sharing files through the share given to `use_files`.
    pub fn stop_files(&self) {
        if let Some(share) = lock(&self.files).take() {
            share.deliver_to(None);
            share.paste_to(None);
        }
    }

    /// Sends later local changes through `send`, replacing an earlier peer.
    /// `send` runs on a thread of the clipboard backend and must not block for
    /// long; a change too large for one message is logged and dropped.
    pub fn connect(&self, mut send: impl FnMut(Msg) -> bool + Send + 'static) {
        let seq = self.seq.clone();
        let files = self.files.clone();
        let left = self.left.clone();
        let now = self.now.clone();
        let incoming = self.inner.incoming.clone();
        // The offer the clipboard holds, sent through this `send`.
        let mut sent: Option<u32> = None;
        let before = lock(&self.peer).replace(Box::new(move |formats| {
            if formats.is_empty() {
                *lock(&now) = None;
                // What was reported last went off the clipboard.
                let Some(seq) = sent.take() else {
                    return false;
                };
                note(&format!(
                    "clipboard {seq} emptied here: emptying it on the clients"
                ));
                return send(Msg::ClipClear { seq });
            }
            sent = None;
            let shared = lock(&files).clone();
            if shared.is_none()
                && let Some(l) = lock(&left).as_ref()
            {
                l.clear();
            }
            let paths = shared.as_ref().and_then(|_| files::files_of(&formats));
            // Files do not go through the hub.
            let formats = files::without_files(formats);
            let len = clip::offer_len(&formats);
            let goes = paths.is_none() && !formats.is_empty() && len <= proto::MAX_FRAME_LEN;
            {
                let mut q = lock(&incoming);
                q.changed_here();
                q.unheard += u32::from(goes);
                *lock(&now) = None;
            }
            // A copy coming in may ask to go on the clipboard until it is
            // called off: `changed_here` again after that.
            let mut change = None;
            if let Some(f) = &shared {
                match paths {
                    Some(paths) => {
                        f.send_to_all(paths);
                        lock(&incoming).changed_here();
                        return true;
                    }
                    // Newer than copies on their way.
                    None => {
                        let n = seq.fetch_add(1, Ordering::Relaxed);
                        f.cancel_all(n);
                        lock(&incoming).changed_here();
                        change = Some(n);
                    }
                }
            }
            if !goes {
                if !formats.is_empty() {
                    note(&format!(
                        "clipboard change of {len} bytes exceeds {}; not sent",
                        proto::MAX_FRAME_LEN
                    ));
                }
                return false;
            }
            let seq = change.unwrap_or_else(|| seq.fetch_add(1, Ordering::Relaxed));
            note(&format!(
                "clipboard {seq} to the peer: {}",
                describe(&formats)
            ));
            let kept = Shown::new(formats.clone());
            if !send(Msg::ClipOffer { seq, formats }) {
                note("clipboard change not sent: the connection is gone");
                lock(&incoming).unheard -= 1;
                return false;
            }
            // Unless a client's offer, newer, is there already.
            lock(&now).get_or_insert_with(|| Arc::new(kept));
            sent = Some(seq);
            true
        }));
        drop(before);
        self.watch();
    }

    /// Has the clipboard report its changes to `peer`, the first time.
    fn watch(&self) {
        self.watching.call_once(|| {
            let peer = self.peer.clone();
            let mut release = self.inner.releaser();
            lock(&self.inner.clipboard).watch(Box::new(move |formats| {
                release();
                match lock(&peer).as_mut() {
                    Some(send) => send(formats),
                    None => false,
                }
            }));
        });
    }

    /// Stops sending local changes; drops the `send` given to `connect`.
    pub fn disconnect(&self) {
        let gone = lock(&self.peer).take();
        drop(gone);
        self.watch();
    }

    /// Whether a client is `there` from now on ([`clip::Sharing::peer`]).
    pub fn client_there(&self, there: bool) {
        if let Some(s) = &self.sharing {
            s.peer(there);
        }
    }

    /// Stops everything of this link, which is to go: nothing goes on the
    /// clipboard any more, and neither its changes nor files go through it.
    /// The hub calls it before it opens another one, as an offer getting
    /// ready may hold this one for a while longer.
    pub fn close(&self) {
        lock(&self.inner.incoming).closed = true;
        self.inner.wake.notify_one();
        self.disconnect();
        self.stop_files();
    }

    /// The hub heard of the `ClipOffer` of a change here.
    pub fn heard(&self) {
        let mut q = lock(&self.inner.incoming);
        q.unheard = q.unheard.saturating_sub(1);
    }

    /// A client's offer of `formats` came: its turn, for [`ClipLink::offer`]
    /// once it can be made ready. `None` when a change here came before it
    /// that the hub has yet to hear of, and sends to every client after it:
    /// that one is to stay. The hub calls off the copies it is newer than
    /// first ([`FileShare::clip_from`]).
    pub fn expect(&self, formats: &Arc<Formats>) -> Option<u64> {
        let mut q = lock(&self.inner.incoming);
        if q.unheard > 0 {
            return None;
        }
        // One of nothing but a file list puts nothing there.
        let puts = |m: &str| !m.eq_ignore_ascii_case(files::MIME_FILES);
        if formats.iter().any(|(m, _)| puts(m)) {
            q.changed();
            q.putting = Some(formats.clone());
        }
        Some(q.turn)
    }

    /// Puts the client's offer `seq` of turn `turn` ([`ClipLink::expect`])
    /// on the clipboard, soon, unless something came since. Takes as long as
    /// it is large; not for the hub's thread.
    pub fn offer(&self, turn: u64, seq: u32, formats: Arc<Formats>) {
        // Not said under the lock: the hub waits for it, and a console may
        // be slow.
        let late = || {
            note(&format!(
                "clipboard {seq} from the peer: something newer came; not put here"
            ))
        };
        if lock(&self.inner.incoming).turn != turn {
            return late();
        }
        note(&format!(
            "clipboard {seq} from the peer: {}",
            describe(&formats)
        ));
        let formats = files::without_files(Arc::unwrap_or_clone(formats));
        let fp = clip::fingerprint(&formats);
        let shown = (!formats.is_empty()).then(|| {
            Arc::new(Shown {
                formats: Arc::new(formats.clone()),
                fp: fp.into(),
            })
        });
        let mut q = lock(&self.inner.incoming);
        if q.turn != turn {
            drop(q);
            return late();
        }
        *lock(&self.last) = fp.map(|fp| (seq, fp));
        *lock(&self.now) = shown;
        if !formats.is_empty() {
            let putting = q.putting.take();
            q.push(Job::Set(formats, fp));
            q.putting = putting;
            self.inner.wake.notify_one();
        }
    }

    /// When what the clipboard holds was copied here, if it was: files too.
    pub fn copied_at(&self) -> Option<Moment> {
        let s = self.sharing.as_ref()?;
        let here = s.here().filter(|h| !h.emptied)?;
        s.mine().is_some().then_some(here.made)
    }

    /// A client connected: what to send it of what the clipboard holds,
    /// when that is what went to the clients last and nothing changed it
    /// since. Not a copy of files, which would start copying them all, nor
    /// one marked secret, which never went. Without it nothing is taken for
    /// what the clients hold any more, so copying anything sends it. Does
    /// not wait for the fingerprint of a large one ([`Joined::Maybe`]).
    pub fn joined(&self) -> Joined {
        let q = lock(&self.inner.incoming);
        let Some(sharing) = &self.sharing else {
            return match &q.putting {
                Some(p) => Joined::Held(p.clone()),
                None => Joined::Nothing,
            };
        };
        // It goes to this client too, once the hub hears of it.
        if q.unheard > 0 {
            return Joined::Nothing;
        }
        // The clients hold it all, and are taken to once it is put. Until
        // then what was put before is taken for theirs: the notice of that
        // may be yet to come, and is no newer copy.
        if let Some(p) = &q.putting {
            return Joined::Held(p.clone());
        }
        let Some(now) = lock(&self.now).clone() else {
            sharing.rejoined(None);
            return Joined::Nothing;
        };
        if now.fp.get().is_none() && clip::offer_len(&now.formats) > proto::CLIP_PART_MAX {
            sharing.rejoined(None);
            return Joined::Maybe(now);
        }
        if sharing.rejoined(now.fp()) {
            Joined::Held(now.formats.clone())
        } else {
            Joined::Nothing
        }
    }

    /// Whether the clipboard still holds `shown` ([`Joined::Maybe`]), which
    /// is then taken for what the clients hold. Takes as long as it is
    /// large; not for the hub's thread.
    pub fn still_shared(&self, shown: &Arc<Shown>) -> bool {
        let fp = shown.fp();
        // Held across: nothing newer is taken for shared before this.
        let _q = lock(&self.inner.incoming);
        let last = lock(&self.now)
            .as_ref()
            .is_some_and(|n| Arc::ptr_eq(n, shown));
        last && self.sharing.as_ref().is_some_and(|s| s.rejoined(fp))
    }

    /// Empties the clipboard, soon, if it still holds the offer `seq` put
    /// last: the client that made it emptied its own (`ClipClear`). The
    /// hub tells which client's offer was put last.
    pub fn clear(&self, seq: u32) {
        let last = *lock(&self.last);
        match last {
            Some((s, fp)) if s == seq => {
                *lock(&self.last) = None;
                {
                    let mut q = lock(&self.inner.incoming);
                    if q.turn == q.set {
                        q.putting = None;
                    }
                }
                self.inner.ask(Job::Clear(fp));
            }
            _ => note(&format!(
                "clipboard {seq} emptied on the client: not the offer put here last"
            )),
        }
    }
}

/// The setter ends once done with what it does now, and the clipboard goes
/// with it: not waited for, as the hub drops the link and a set can be slow.
impl Drop for ClipLink {
    fn drop(&mut self) {
        self.close();
    }
}

fn set_loop(inner: &Inner) {
    loop {
        let (job, here, turn) = {
            let mut q = lock(&inner.incoming);
            loop {
                if q.closed {
                    return;
                }
                if let Some(j) = q.jobs.pop_front() {
                    break (j, q.here, q.set);
                }
                q = inner.wake.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        match job {
            Job::Set(formats, fp) => {
                inner.set(formats, fp, here);
                let mut q = lock(&inner.incoming);
                if q.turn == turn {
                    q.putting = None;
                }
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Job::Offer(feed, answer, root) => inner.offer(feed, answer, &root, here),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Job::Withdraw(id) => inner.withdraw(id),
            Job::Clear(fp) => inner.clear(fp),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use clip::{ClipError, MIME_PNG, MIME_TEXT, OnChange};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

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

    /// The hub takes offer `seq` of `formats`, and it is made ready.
    fn offer(link: &ClipLink, seq: u32, formats: Formats) {
        let formats = Arc::new(formats);
        let turn = link
            .expect(&formats)
            .expect("the hub heard of every change");
        link.offer(turn, seq, formats);
    }

    /// What a client connecting is given.
    fn held(link: &ClipLink) -> Option<Formats> {
        match link.joined() {
            Joined::Held(f) => Some(Arc::unwrap_or_clone(f)),
            _ => None,
        }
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
        let dir = std::env::temp_dir().join(format!("floe-server-placed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["one.txt", "two.txt"] {
            std::fs::write(dir.join(name), name).unwrap();
        }
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        let share = Arc::new(FileShare::new(dir.join("in")));
        link.share_files(share.clone(), |_| None);
        // The next ones come from another client.
        let peers = [1, 2].map(|session| {
            let peer = files::Files::new(dir.join("peer"), Box::new(|_| {}));
            let [here, there] = file_channel();
            share.attach(session, here.0, here.1);
            peer.attach(there.0, there.1).unwrap();
            peer
        });
        let comes = |i: usize, name: &str| {
            peers[i - 1].send(vec![dir.join(name)]).unwrap();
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
        share.close_all();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_could_not_be_put_or_emptied_is_tried_again_until_something_newer() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        // Another program holds the clipboard for a while.
        *lock(&fake.fails) = 2;
        offer(&link, 1, text("A"));
        assert_eq!(fake.wait_sets(1), vec![text("A")]);
        assert_eq!(*lock(&fake.fails), 0);
        *lock(&fake.fails) = 1;
        link.clear(1);
        assert_eq!(fake.wait_sets(2)[1], Formats::new());

        // What came meanwhile goes in place of it, and soon.
        *lock(&fake.fails) = 1;
        offer(&link, 2, text("B"));
        wait_failed(&fake);
        let since = Instant::now();
        offer(&link, 3, text("C"));
        assert_eq!(fake.wait_sets(3)[2], text("C"));
        assert!(since.elapsed() < AGAIN[0], "{:?}", since.elapsed());

        // What was copied here meanwhile stays.
        link.connect(|_| true);
        *lock(&fake.fails) = 1;
        offer(&link, 4, text("D"));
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
        offer(&link, 1, text("A"));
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
        link.heard();
        *lock(&fake.hold) = None;
        offer(&link, 2, text("B"));
        assert_eq!(fake.wait_sets(1), vec![text("B")]);
    }

    #[test]
    fn using_files_does_not_wait_for_a_slow_set() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        let (started_tx, started) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        *lock(&fake.hold) = Some((started_tx, go_rx));
        offer(&link, 1, text("A"));
        started.recv_timeout(Duration::from_secs(5)).unwrap();

        // The hub hands the link a file share as the first client joins.
        let share = Arc::new(FileShare::new(std::env::temp_dir().join(format!(
            "floe-cliplink-test-use-files-{}-{:x}",
            std::process::id(),
            files::copy_id()
        ))));
        let (done_tx, done) = mpsc::channel();
        let (link_ref, share_ref) = (&link, &share);
        let waited = thread::scope(|s| {
            s.spawn(move || {
                link_ref.use_files(share_ref.clone());
                done_tx.send(()).unwrap();
            });
            let r = done.recv_timeout(Duration::from_secs(2));
            go.send(()).unwrap();
            r
        });
        assert!(waited.is_ok(), "use_files waited for the set");
        assert_eq!(fake.wait_sets(1), vec![text("A")]);
        link.stop_files();
    }

    #[test]
    fn what_comes_last_stays_however_long_it_takes_to_get_ready() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        let (_got, send) = collector();
        link.connect(send);
        let formats = |t: &str| Arc::new(text(t));
        let (a, b) = (formats("A"), formats("B"));
        // A client's older offer, ready after its newer one.
        let first = link.expect(&a).unwrap();
        let second = link.expect(&b).unwrap();
        link.offer(second, 2, b);
        link.offer(first, 1, a.clone());
        assert_eq!(fake.wait_sets(1), vec![text("B")]);
        assert_eq!(lock(&link.last).map(|(seq, _)| seq), Some(2));
        // Files of another client.
        let turn = link.expect(&a).unwrap();
        link.inner.queue(text("files"));
        link.offer(turn, 3, a.clone());
        assert_eq!(fake.wait_sets(2), vec![text("B"), text("files")]);
        // A program here, whatever it copies.
        let turn = link.expect(&a).unwrap();
        fake.change(vec![(
            files::MIME_FILES.to_owned(),
            b"file:///tmp/a.txt\r\n".to_vec(),
        )]);
        link.offer(turn, 4, a.clone());
        let turn = link.expect(&a).unwrap();
        fake.change(text("here"));
        link.offer(turn, 5, a.clone());
        // An offer the hub takes before it hears of that is older too.
        assert_eq!(link.expect(&a), None);
        link.heard();
        // One on its way there and one that waits for it as something is
        // copied here.
        let (started_tx, started) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        *lock(&fake.hold) = Some((started_tx, go_rx));
        offer(&link, 6, text("slow"));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        offer(&link, 7, text("waits"));
        fake.change(text("newer"));
        link.heard();
        go.send(()).unwrap();
        offer(&link, 8, text("last"));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        go.send(()).unwrap();
        assert_eq!(
            fake.wait_sets(3),
            vec![text("B"), text("files"), text("last")]
        );
    }

    #[test]
    fn a_client_connecting_right_after_a_large_copy_does_not_wait_for_its_fingerprint() {
        let gated = Gated::default();
        let link = ClipLink::start(Box::new(gated.clone())).unwrap();
        let (_got, send) = collector();
        link.connect(send);
        let large = |c: char| text(&c.to_string().repeat(proto::CLIP_PART_MAX + 1));
        assert_eq!(gated.change(large('a')), clip::Delivery::Sent);
        assert!(matches!(link.joined(), Joined::Nothing), "on its way");
        link.heard();
        let Joined::Maybe(shown) = link.joined() else {
            panic!("its fingerprint is not known yet");
        };
        assert!(link.still_shared(&shown));
        assert_eq!(gated.change(large('a')), clip::Delivery::Echo);
        // Known from now on.
        assert_eq!(held(&link), Some(large('a')));

        assert_eq!(gated.change(large('b')), clip::Delivery::Sent);
        link.heard();
        let Joined::Maybe(shown) = link.joined() else {
            panic!("its fingerprint is not known yet");
        };
        // Copied before that is found: goes to the client that came.
        assert_eq!(gated.change(large('b')), clip::Delivery::Sent);
        assert!(!link.still_shared(&shown));
        assert_eq!(gated.change(large('b')), clip::Delivery::Echo);
    }

    /// A clipboard whose changes go through a [`clip::Gate`], as those of
    /// a backend do.
    #[derive(Clone, Default)]
    pub(crate) struct Gated(pub Arc<clip::Gate>);

    impl Gated {
        /// Another program changed the clipboard.
        pub fn change(&self, formats: Formats) -> clip::Delivery {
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
    fn an_offer_waits_for_a_change_here_being_read_and_goes_unless_it_is_newer() {
        let fp = |t: &str| clip::fingerprint(&text(t)).unwrap();
        for (copied, goes) in [("held", true), ("newer", false)] {
            let gated = Gated::default();
            let link = ClipLink::start(Box::new(gated.clone())).unwrap();
            let (_got, send) = collector();
            link.connect(send);
            assert_eq!(gated.change(text("held")), clip::Delivery::Sent);
            link.heard();
            let g = gated.0.begin_read();
            offer(&link, 7, text("offer"));
            thread::sleep(Duration::from_millis(100));
            gated.0.deliver(g, text(copied));
            let until = Instant::now() + Duration::from_millis(if goes { 5000 } else { 100 });
            let mut went = false;
            while !went && Instant::now() < until {
                thread::sleep(Duration::from_millis(10));
                went = gated.0.peer_clear(fp("offer"));
            }
            assert_eq!(went, goes, "{copied}");
        }
    }

    #[test]
    fn a_client_connecting_is_given_what_went_to_the_clients_last() {
        let gated = Gated::default();
        let link = ClipLink::start(Box::new(gated.clone())).unwrap();
        let (got, send) = collector();
        link.connect(send);
        assert_eq!(held(&link), None, "nothing copied yet");
        assert_eq!(gated.change(text("here")), clip::Delivery::Sent);
        link.heard();
        assert_eq!(held(&link), Some(text("here")));
        // Still taken for what the clients hold.
        assert_eq!(gated.change(text("here")), clip::Delivery::Echo);

        // What a client offered, once it is put.
        offer(&link, 7, text("there"));
        for _ in 0..500 {
            if lock(&link.inner.incoming).putting.is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(held(&link), Some(text("there")));
        assert_eq!(gated.change(text("there")), clip::Delivery::Echo);

        // Not a copy marked secret, which never went: and what went before
        // is not taken for what a client that came since holds.
        let g = gated.0.begin_read();
        gated.0.secret(g, clip::mark::KDE_HINT, b"pw".to_vec());
        assert_eq!(held(&link), None);
        assert_eq!(gated.change(text("there")), clip::Delivery::Sent);
        link.heard();

        // Nor files.
        let files = vec![(
            files::MIME_FILES.to_owned(),
            b"file:///tmp/a.txt\r\n".to_vec(),
        )];
        gated.change(files);
        assert_eq!(held(&link), None);
        assert_eq!(gated.change(text("here")), clip::Delivery::Sent);
        assert_eq!(
            *lock(&got),
            vec![
                Msg::ClipOffer {
                    seq: 0,
                    formats: text("here")
                },
                Msg::ClipOffer {
                    seq: 1,
                    formats: text("there")
                },
                Msg::ClipOffer {
                    seq: 2,
                    formats: text("here")
                },
            ]
        );
    }

    #[test]
    fn a_change_that_did_not_go_goes_when_copied_again() {
        let gated = Gated::default();
        let link = ClipLink::start(Box::new(gated.clone())).unwrap();
        link.connect(|_| true);
        link.disconnect();
        // Copied while not connected.
        assert_eq!(gated.change(text("x")), clip::Delivery::Unsent);
        let (first, send) = collector();
        link.connect(send);
        gated.change(text("x"));
        // Copied while the hub was going: the send failed.
        link.connect(|_| false);
        assert_eq!(gated.change(text("y")), clip::Delivery::Unsent);
        let (second, send) = collector();
        link.connect(send);
        assert_eq!(gated.change(text("y")), clip::Delivery::Sent);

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
    fn offers_waiting_for_a_slow_clipboard_collapse_to_the_newest() {
        let fake = FakeClipboard::default();
        let (started_tx, started) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        *lock(&fake.hold) = Some((started_tx, go_rx));
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();

        offer(&link, 1, text("A"));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        offer(&link, 2, text("B"));
        offer(&link, 3, text("C"));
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
        offer(&link, 1, text("A"));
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
        offer(&link, 1, text("A"));
        started.recv_timeout(Duration::from_secs(5)).unwrap();

        // The hub drops the link as it ends.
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

    /// A [`Gated`] that takes long to put, before and after its gate hears
    /// of it: each time it says so and waits for a go.
    struct Slow(Gated, mpsc::Sender<()>, mpsc::Receiver<()>);

    impl Slow {
        fn stop(&self) {
            self.1.send(()).unwrap();
            self.2.recv().unwrap();
        }
    }

    impl Clipboard for Slow {
        fn watch(&mut self, on_change: OnChange) {
            self.0.watch(on_change);
        }

        fn put(
            &mut self,
            formats: Formats,
            fp: Option<u64>,
            wanted: &dyn Fn() -> bool,
        ) -> Result<bool, ClipError> {
            self.stop();
            let r = self.0.put(formats, fp, wanted);
            self.stop();
            r
        }

        fn clear(&mut self, fp: u64) -> Result<bool, ClipError> {
            self.0.clear(fp)
        }

        fn sharing(&self) -> Option<clip::Sharing> {
            self.0.sharing()
        }
    }

    #[test]
    fn a_client_connecting_is_given_an_offer_all_the_while_it_is_put() {
        let gated = Gated::default();
        let (at_tx, at) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        let link = ClipLink::start(Box::new(Slow(gated.clone(), at_tx, go_rx))).unwrap();
        let (_got, send) = collector();
        link.connect(send);
        assert_eq!(gated.change(text("here")), clip::Delivery::Sent);
        link.heard();
        offer(&link, 1, text("offer"));
        for when in ["before its gate hears of it", "after"] {
            at.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(held(&link), Some(text("offer")), "{when}");
            go.send(()).unwrap();
        }
        for _ in 0..50 {
            assert_eq!(held(&link), Some(text("offer")), "once put");
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(gated.change(text("offer")), clip::Delivery::Echo);
    }

    #[test]
    fn a_client_connecting_is_given_the_last_offer_while_older_ones_are_put() {
        let gated = Gated::default();
        let (at_tx, at) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        let link = ClipLink::start(Box::new(Slow(gated.clone(), at_tx, go_rx))).unwrap();
        let stops = || {
            at.recv_timeout(Duration::from_secs(5)).unwrap();
            go.send(()).unwrap();
        };
        offer(&link, 1, text("first"));
        stops();
        offer(&link, 2, text("second"));
        let last = Arc::new(text("last"));
        let turn = link.expect(&last).unwrap();
        // The end of the first, all of the second.
        for _ in 0..3 {
            stops();
        }
        thread::sleep(Duration::from_millis(100));
        assert_eq!(held(&link), Some(text("last")));
        link.offer(turn, 3, last);
        assert_eq!(held(&link), Some(text("last")));
        // Emptied by its client before it is there.
        link.clear(3);
        assert_eq!(held(&link), None);
        stops();
        stops();
    }

    /// Waits for the offers of `link` to be on the clipboard.
    fn all_put(link: &ClipLink) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock(&link.inner.incoming).putting.is_some() {
            assert!(Instant::now() < deadline, "not put");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn the_notice_of_what_was_put_is_no_newer_copy_though_a_client_connected() {
        for joins in [false, true] {
            let gated = Gated::default();
            let link = ClipLink::start(Box::new(gated.clone())).unwrap();
            let (got, send) = collector();
            link.connect(send);
            offer(&link, 1, text("P"));
            all_put(&link);
            let q = Arc::new(text("Q"));
            let turn = link.expect(&q).unwrap();
            if joins {
                assert_eq!(held(&link), Some(text("Q")));
            }
            assert_eq!(gated.change(text("P")), clip::Delivery::Echo, "{joins}");
            link.offer(turn, 2, q);
            all_put(&link);
            assert!(lock(&got).is_empty(), "{joins}");
            assert!(gated.0.peer_clear(clip::fingerprint(&text("Q")).unwrap()));
        }
    }

    #[test]
    fn a_copy_here_that_goes_to_nobody_leaves_the_clients_offers() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        link.connect(|_| true);
        let done = Arc::new(Mutex::new(false));
        let copying = {
            let done = done.clone();
            thread::spawn(move || {
                let list = (
                    files::MIME_FILES.to_owned(),
                    b"smb://nas/a.txt\r\n".to_vec(),
                );
                while !*lock(&done) {
                    fake.change(vec![list.clone()]);
                }
            })
        };
        let offered = Arc::new(text("offer"));
        let left = (0..100_000)
            .filter(|_| link.expect(&offered).is_none())
            .count();
        *lock(&done) = true;
        copying.join().unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn a_link_that_goes_puts_nothing_though_a_change_here_is_being_read() {
        let gated = Gated::default();
        let link = ClipLink::start(Box::new(gated.clone())).unwrap();
        link.connect(|_| true);
        let _read = gated.0.begin_read();
        offer(&link, 7, text("offer"));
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
        q.push(Job::Set(text("a"), None));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        q.push(Job::Withdraw(1));
        q.push(Job::Set(text("b"), None));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        q.push(Job::Withdraw(2));
        q.push(Job::Set(text("c"), None));
        let got: Vec<String> = q
            .jobs
            .iter()
            .map(|j| match j {
                Job::Set(f, _) => format!("set {}", String::from_utf8_lossy(&f[0].1)),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                Job::Withdraw(id) => format!("withdraw {id}"),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                Job::Offer(..) => "offer".into(),
                Job::Clear(fp) => format!("clear {fp}"),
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

        use std::net::{Shutdown, TcpListener, TcpStream};

        use clip::files::{Files, Finished, MIME_FILES};
        use dnd::stream::Feed;
        use proto::{Channel, Conn};

        /// A folder removed again when dropped.
        struct TempDir(PathBuf);

        impl TempDir {
            fn new(tag: &str) -> TempDir {
                static N: AtomicU64 = AtomicU64::new(0);
                let p = std::env::temp_dir().join(format!(
                    "floe-server-paste-{tag}-{}-{}",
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
                    super::offer(&link, 7, text("offer"));
                    thread::sleep(Duration::from_millis(50));
                }
                let asked = Instant::now();
                let answer = paste.offer(copy(&t, id, 10)).wait(Duration::from_secs(20));
                let took = asked.elapsed();
                gated.0.deliver(read, text("here"));
                link.heard();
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

            offer(&link, 1, text("A"));
            started.recv_timeout(Duration::from_secs(5)).unwrap();
            let answer = paste.offer(feed);
            assert!(answer.wait(Duration::from_millis(20)).is_err());
            go.send(()).unwrap();
            offer(&link, 2, text("B"));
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

        /// Carries what comes from `from` to `to`, waiting `pause` after
        /// each piece, until either end closes; then closes both.
        fn carry(mut from: TcpStream, mut to: TcpStream, pause: Duration) {
            let mut b = vec![0u8; 64 << 10];
            while let Ok(n) = from.read(&mut b)
                && n > 0
                && to.write_all(&b[..n]).is_ok()
            {
                thread::sleep(pause);
            }
            let _ = from.shutdown(Shutdown::Both);
            let _ = to.shutdown(Shutdown::Both);
        }

        #[test]
        fn a_paste_cancelled_midway_calls_off_the_copy_coming_in() {
            if !can_mount() {
                return;
            }
            let t = TempDir::new("cancel");
            let big = t.0.join("big.bin");
            fs::write(&big, data(48 << 20, 6)).unwrap();
            let share = Arc::new(FileShare::new(t.0.join("in")));
            let (tx, ended) = mpsc::channel();
            let tx = Mutex::new(tx);
            share.watch(Some(Arc::new(move |_, f: &Finished| {
                if matches!(
                    f,
                    Finished::Received { .. } | Finished::ReceiveFailed { .. }
                ) {
                    let _ = lock(&tx).send(f.clone());
                }
                false
            })));
            let fake = FakeClipboard::default();
            let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
            let root = t.0.join("stream");
            link.share_files(share.clone(), |l| Some(l.mount_paste_in(root.clone())));

            // A client sends the file, through a link slow enough for the
            // paste to be cancelled while it comes.
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let slow = TcpListener::bind("127.0.0.1:0").unwrap();
            let slow_addr = slow.local_addr().unwrap();
            thread::spawn(move || {
                let (near, _) = slow.accept().unwrap();
                let far = TcpStream::connect(addr).unwrap();
                let (n, f) = (near.try_clone().unwrap(), far.try_clone().unwrap());
                thread::spawn(move || carry(n, f, Duration::from_millis(10)));
                carry(far, near, Duration::ZERO);
            });
            let accept = thread::spawn(move || {
                let (s, _) = listener.accept().unwrap();
                Channel::peek(&s, Duration::from_secs(5)).unwrap();
                let socket = s.try_clone().unwrap();
                (
                    Conn::server_for(
                        s,
                        "pw",
                        &proto::Identity::generate().unwrap(),
                        Channel::Files,
                    )
                    .unwrap(),
                    socket,
                )
            });
            let s = TcpStream::connect(slow_addr).unwrap();
            let socket = s.try_clone().unwrap();
            let conn = Conn::client_for(s, "pw", None, Channel::Files).unwrap();
            let (server_conn, server_socket) = accept.join().unwrap();
            share.attach(1, server_conn, server_socket);
            let client = Files::new(t.0.join("client-in"), Box::new(|_| {}));
            client.attach(conn, socket).unwrap();
            let id = client.send(vec![big.clone()]).unwrap();

            let dir = root.join(format!("{id:016x}"));
            let path = dir.join("big.bin");
            assert_eq!(fake.wait_sets(1), vec![paths(&path)]);
            let coming = share.of(1).unwrap().dir_of(id);
            assert!(coming.exists());
            let out = t.0.join("out.bin");
            let mut cp = Command::new("cp").arg(&path).arg(&out).spawn().unwrap();
            // Far enough not to pass for a look at its start.
            let far = dnd::stream_linux::LOOK;
            assert!(until(|| fs::metadata(&out).is_ok_and(|m| m.len() >= far)));
            cp.kill().unwrap();
            cp.wait().unwrap();
            let killed = Instant::now();

            let end = ended.recv_timeout(Duration::from_secs(20)).unwrap();
            assert_eq!(
                end,
                Finished::ReceiveFailed {
                    id,
                    why: files::Reason::CalledOff.to_string()
                }
            );
            assert!(killed.elapsed() >= dnd::stream_linux::GIVEN_UP);
            assert!(until(|| !mounted(&dir)), "the mount goes");
            assert!(until(|| !coming.exists()), "the copy's folder goes");
            share.close_all();
        }
    }
}
