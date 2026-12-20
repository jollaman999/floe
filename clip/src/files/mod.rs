//! Copying files through the clipboard: copy files or folders in the file
//! manager of one computer, paste them in the other's.
//!
//! A copy of files shows up from a backend as a [`MIME_FILES`] format, a
//! `text/uri-list` of local paths. [`Files::route`] takes it out of what goes
//! to the peer as `ClipOffer` and sends the files themselves, at once, over a
//! file channel: a TCP connection of its own (`proto::Channel::Files`), so a
//! large file does not hold up keys and pings on the control channel.
//!
//! The receiver writes them into `<incoming>/<transfer id>/` (see
//! [`incoming_root`]), checks the size and SHA-256, and puts the received
//! items on its clipboard as a file list; pasting makes the file manager
//! copy them from there. The folder of the copy before is removed when a new
//! one starts, and folders older than [`STALE_AFTER`], or never completed and
//! left alone for [`UNFINISHED_AFTER`], when the program starts
//! ([`clean_stale`]).
//!
//! There is no fixed limit on the size of a copy: the receiver takes one
//! only when it leaves a margin free where it lands, and not over the
//! `max_copy_size` set (see [`space`]); it refuses one otherwise, and stops
//! one whose sender sends more than its offer declared or that the volume
//! filling up leaves no room for. A refused or stopped copy is answered with
//! an empty `FileOffer` of its id, which stops the sender.
//!
//! On a side whose clipboard can offer files before they are in (see
//! [`paste`]), a received copy goes on the clipboard as soon as it starts
//! coming in instead, and a paste reads it while it comes.
//!
//! A newer clipboard change on either side calls off a copy still on its way,
//! so it cannot land on top of what was copied after it; not a copy coming in
//! for a drag, nor one a paste reads already. What happens to a copy is told
//! to the user through [`notice`].

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use proto::{Conn, ConnReader, ConnWriter, Msg};

use crate::Formats;

#[cfg_attr(not(windows), allow(dead_code))]
pub mod cloud_win;
pub mod hdrop;
pub mod list;
pub mod notice;
pub mod paste;
pub mod space;
pub mod stream;
mod transfer;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod virtual_win;

pub use list::{
    Entry, check_name, gnome_copied_files, parse_gnome_copied_files, parse_uri_list, uri_list,
};
pub use notice::{Notice, Reason, Reporter, report, report_to};
pub use paste::{Answer, Paste};
pub use transfer::{Incoming, Keep, SendEnd, SendError, dir_name, keep, remove_dir, send};

use notice::{WHY_CALLED_OFF, WHY_CHANNEL_FAILED, WHY_CLOSED, WHY_PEER_CALLED_OFF, WHY_REFUSED};
use paste::{Landed, Pasting};
use proto::sock::PrivateClone;
use space::FreeSpace;
use stream::Feed;

/// A list of local files on the clipboard, as `text/uri-list`.
pub const MIME_FILES: &str = "text/uri-list";
/// Most entries (files and folders) in one copy.
pub const MAX_ENTRIES: usize = 100_000;
/// Received folders older than this are removed at start.
pub const STALE_AFTER: Duration = Duration::from_secs(24 * 3600);
/// Folders of copies never completed in which nothing changed for this long
/// are removed at start. One that changed since may still be coming in, into
/// another program sharing the folder.
pub const UNFINISHED_AFTER: Duration = Duration::from_secs(3600);
/// Longest a copy read while it comes ([`stream`]) hears nothing of it
/// before its readers give up; a drop waiting for its files waits as long.
pub const STALL: Duration = Duration::from_secs(60);
/// How often a copy coming in is told to the tray ([`Notice::Receiving`]).
const PROGRESS_EVERY: Duration = Duration::from_secs(1);
/// Longest a copy starting to come in waits for the clipboard to take it.
const OFFER_WAIT: Duration = Duration::from_secs(5);
/// Most refusals waiting to go out at once; more are dropped (each is
/// for a copy the peer sends, one at a time).
const REFUSE_MAX: usize = 16;
/// Copies that went out last, kept to know a late refusal of one of them.
const SENT_KEPT: usize = 4;

fn note(msg: &str) {
    eprintln!("clip: files: {msg}");
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where received files go: `$XDG_CACHE_HOME/floe/incoming` (else
/// `~/.cache/floe/incoming`) on Linux, `%LOCALAPPDATA%\floe\incoming` on
/// Windows.
pub fn incoming_root() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")));
    base.map(|b| b.join("floe").join("incoming"))
}

/// Whether `name` is that of a copy folder ([`dir_name`]).
fn copy_name(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Removes the copy folders in `root` (named by [`dir_name`]) last changed
/// more than `age` ago, and those never completed (a `.part` mark beside
/// them: the program stopped while one came in) in which nothing changed for
/// [`UNFINISHED_AFTER`], with their marks; anything else in `root` stays. For
/// the start of the program; another one may be receiving into `root`.
pub fn clean_stale(root: &Path, age: Duration) {
    let Ok(dir) = fs::read_dir(root) else {
        return;
    };
    let now = SystemTime::now();
    for e in dir.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if let Some(stem) = name.strip_suffix(".part")
            && copy_name(stem)
        {
            let folder = root.join(stem);
            let left = now.checked_sub(UNFINISHED_AFTER);
            if left.is_none_or(|t| changed_since(&e.path(), &folder, t)) {
                continue;
            }
            note(&format!("removing unfinished copy {}", folder.display()));
            transfer::remove_dir(&folder);
            transfer::remove_mark(&folder);
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|d| d > age);
        let unfinished = || transfer::part_mark(&e.path()).exists();
        if copy_name(name) && old && e.file_type().is_ok_and(|t| t.is_dir()) && !unfinished() {
            note(&format!("removing old copy {}", e.path().display()));
            transfer::remove_dir(&e.path());
        }
    }
}

/// Whether the mark `mark`, the folder `folder` or anything in it changed
/// after `since`. Links are not followed.
fn changed_since(mark: &Path, folder: &Path, since: SystemTime) -> bool {
    let after = |m: fs::Metadata| m.modified().is_ok_and(|t| t > since);
    if [mark, folder]
        .iter()
        .any(|p| fs::symlink_metadata(p).is_ok_and(after))
    {
        return true;
    }
    let mut dirs = vec![folder.to_path_buf()];
    while let Some(d) = dirs.pop() {
        let Ok(list) = fs::read_dir(&d) else {
            continue;
        };
        for e in list.flatten() {
            let Ok(m) = e.metadata() else {
                continue;
            };
            let dir = m.is_dir();
            if after(m) {
                return true;
            }
            if dir {
                dirs.push(e.path());
            }
        }
    }
    false
}

/// The local paths of the [`MIME_FILES`] format in `formats`, if any.
pub fn files_of(formats: &[(String, Vec<u8>)]) -> Option<Vec<PathBuf>> {
    formats
        .iter()
        .find(|(m, _)| m.eq_ignore_ascii_case(MIME_FILES))
        .and_then(|(_, d)| parse_uri_list(d))
}

/// `formats` without a file list.
pub fn without_files(formats: Formats) -> Formats {
    formats
        .into_iter()
        .filter(|(m, _)| !m.eq_ignore_ascii_case(MIME_FILES))
        .collect()
}

/// A new copy id, for [`Files::send_as`].
pub fn copy_id() -> u64 {
    new_id()
}

fn new_id() -> u64 {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut b = [0u8; 8];
    if SystemRandom::new().fill(&mut b).is_ok() {
        return u64::from_be_bytes(b);
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
}

fn mib(n: u64) -> String {
    notice::size_text(n)
}

/// The tenths of a copy the log was told of: a progress line goes there
/// each time the copy passes another tenth.
#[derive(Default)]
struct Tenths(u64);

impl Tenths {
    /// Whether `done` of `total` bytes passed a tenth not told yet.
    fn passed(&mut self, done: u64, total: u64) -> bool {
        let now = if total == 0 {
            10
        } else {
            (u128::from(done) * 10 / u128::from(total)).min(10) as u64
        };
        if now <= self.0 {
            return false;
        }
        self.0 = now;
        true
    }
}

/// Called with what to put on the clipboard when a copy has come in.
pub type Deliver = Box<dyn Fn(Formats) + Send + Sync>;

/// How a copy ended, for [`Files::watch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finished {
    /// Every byte of copy `id` went out.
    Sent { id: u64 },
    /// Copy `id` was not sent, or not all of it: called off, nothing to send
    /// in it, or the channel failed.
    SendFailed { id: u64, why: String },
    /// Copy `id` came in whole and its SHA-256 matches; `paths` are its
    /// top-level items.
    Received { id: u64, paths: Vec<PathBuf> },
    /// Copy `id` was not received: refused, called off on either side,
    /// replaced by a newer one, or broken.
    ReceiveFailed { id: u64, why: String },
    /// Not an end: copy `id` of `entries` is coming in, `got` of `total`
    /// bytes are in. Told when it starts (`got` 0) and then about once a
    /// second while bytes come.
    Receiving {
        id: u64,
        entries: Arc<[Entry]>,
        got: u64,
        total: u64,
    },
}

/// Called with every copy that ends. For [`Finished::Received`] it returns
/// true to take the copy, which then does not go on the clipboard. For
/// [`Finished::Receiving`] it returns true when the copy is a drag's: it
/// then does not go on the clipboard while it comes (and is taken off when
/// it went before the watcher knew), and a newer clipboard change does not
/// call it off. What it returns for the others does not matter. Runs on the
/// channel's threads, so it must not wait for long.
pub type Watcher = Box<dyn Fn(&Finished) -> bool + Send + Sync>;

enum Job {
    /// `drag` when it is a drag's, which a newer clipboard change leaves.
    Send {
        id: u64,
        paths: Vec<PathBuf>,
        drag: bool,
    },
    Cancel {
        id: u64,
    },
}

#[derive(Default)]
struct Out {
    /// Bumped by every new job; a send stops when it moves on.
    generation: u64,
    job: Option<Job>,
    /// The copy being sent.
    active: Option<u64>,
    /// The copy being sent is a drag's.
    dragging: bool,
    /// Copies of the peer's this side refused or stopped, to tell it with an
    /// empty `FileOffer` of each.
    refuse: Vec<u64>,
    /// The copy being sent, when the peer refused it: it then stops as
    /// refused, not called off.
    refused: Option<u64>,
    /// The copies that went out last, whole or in part, newest last: an
    /// empty `FileOffer` of one is the peer's word on it, coming late.
    sent: VecDeque<u64>,
    /// The copy for the clipboard queued last and the fingerprint of its
    /// files: when it does not get through, copying them again sends them
    /// (see [`crate::files_not_shared`]).
    clip: Option<(u64, u64)>,
}

/// Copy `id` went out, whole or in part.
fn went_out(out: &mut Out, id: u64) {
    if out.sent.contains(&id) {
        return;
    }
    if out.sent.len() == SENT_KEPT {
        out.sent.pop_front();
    }
    out.sent.push_back(id);
}

/// Folders are made, written and removed outside this lock: `cancel_incoming`
/// takes it on the hub and clipboard threads, which must not wait for a large
/// folder.
#[derive(Default)]
struct In {
    /// The copy being received, while the read thread is not working on it.
    current: Option<Incoming>,
    /// The id of the copy being received, also while the read thread has
    /// `current` out to work on it.
    receiving: Option<u64>,
    /// The copy received last, whose folder goes when the next one starts.
    last: Option<u64>,
    /// The copy being received is a drag's (the watcher said so).
    drag: bool,
    /// Bumped by every `cancel_incoming`. The read thread drops a copy it
    /// took out to work on when this moved on meanwhile, so nothing is
    /// written into a folder after it was called off.
    cancels: u64,
}

struct Chan {
    socket: TcpStream,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Chan {
    fn close(self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.socket.shutdown(Shutdown::Both);
        for t in self.threads {
            let _ = t.join();
        }
    }
}

struct Shared {
    root: PathBuf,
    deliver: Deliver,
    out: Mutex<Out>,
    wake: Condvar,
    incoming: Mutex<In>,
    chan: Mutex<Option<Chan>>,
    watcher: Mutex<Option<Arc<Watcher>>>,
    /// The clipboard, when it can take a copy before it is in.
    paste: Mutex<Option<Arc<dyn Paste>>>,
    /// The copy on that clipboard while it comes in. Taken after
    /// `incoming` when both are; never held while asking `paste`.
    pasting: Mutex<Pasting>,
    /// Held through a whole attach or detach, so that two at once cannot
    /// each close the channel before and then both put theirs in place,
    /// leaving one running that nothing stops.
    swap: Mutex<()>,
    /// Run by the read thread after writing a piece, before it puts the copy
    /// back: lets a test call the copy off right then.
    #[cfg(test)]
    after_write: Mutex<Option<Box<dyn FnMut() + Send>>>,
    /// Gets the notices in place of the process's reporter.
    #[cfg(test)]
    reporter: Mutex<Option<Reporter>>,
    /// The free space and `max_copy_size` in place of the system's and the
    /// process's.
    #[cfg(test)]
    room: Mutex<Option<(FreeSpace, Option<u64>)>>,
}

impl Shared {
    /// Tells the watcher, if any, that a copy ended; true when it took it.
    fn finished(&self, f: &Finished) -> bool {
        if let Finished::SendFailed { id, .. } = f {
            self.unshared(*id);
        }
        let w = lock(&self.watcher).clone();
        let took = w.is_some_and(|w| w(f));
        if let Finished::ReceiveFailed { id, why } = f {
            let off = lock(&self.pasting).failed(*id, why);
            if off {
                self.withdraw(*id);
            }
        }
        took
    }

    /// Asks the clipboard to take copy `id` off, if it holds it.
    fn withdraw(&self, id: u64) {
        let paste = lock(&self.paste).clone();
        if let Some(p) = paste {
            p.withdraw(id);
        }
    }

    /// Copy `id` of `entries` starts coming in; the watcher said whether it
    /// is a drag's. Else it goes on the clipboard at once, when that can
    /// take it (see [`paste`]). Called on the read thread, outside locks.
    fn coming(&self, id: u64, entries: &Arc<[Entry]>, drag: bool) {
        if drag {
            self.mark_drag(id);
            return;
        }
        let Some(paste) = lock(&self.paste).clone() else {
            return;
        };
        let feed = Feed::new(id, self.root.join(dir_name(id)), entries.clone());
        // Asked under the locks, so a call-off before it finds the copy gone
        // and an ask to take it off comes after.
        let (answer, before) = {
            let st = lock(&self.incoming);
            if st.receiving != Some(id) {
                note(&format!(
                    "copy {id:016x} called off before it went on the clipboard"
                ));
                return;
            }
            let mut p = lock(&self.pasting);
            let answer = paste.offer(feed.clone());
            (answer, p.start(feed))
        };
        if let Some((old, on)) = before {
            old.fail(notice::WHY_REPLACED);
            if on {
                paste.withdraw(old.id());
            }
        }
        match answer.wait(OFFER_WAIT) {
            Ok(()) => note(&format!(
                "copy {id:016x} on the clipboard while it comes in: a paste reads it as it comes"
            )),
            Err(e) => {
                lock(&self.pasting).forget(id);
                note(&format!(
                    "copy {id:016x} not on the clipboard while it comes in: {e}; it goes there once in"
                ));
            }
        }
    }

    /// A part of copy `id` came; the watcher said whether it is a drag's.
    /// A copy whose drop or paste target stopped reading it (the user
    /// cancelled the copy there) is called off.
    fn part(&self, id: u64, drag: bool) {
        if drag {
            self.mark_drag(id);
        }
        if stream::given_up(&self.root.join(dir_name(id))) {
            note(&format!(
                "copy {id:016x}: the program reading it stopped before the end"
            ));
            drop_copy(self, id);
            return;
        }
        let off = lock(&self.pasting).part(id, drag);
        if off {
            note(&format!(
                "copy {id:016x} is a drag's: taken off the clipboard"
            ));
            self.withdraw(id);
        }
    }

    /// Copy `id`, being received, is a drag's.
    fn mark_drag(&self, id: u64) {
        let mut st = lock(&self.incoming);
        if st.receiving == Some(id) {
            st.drag = true;
        }
    }

    /// Tells the user, through the reporter.
    fn notice(&self, n: Notice) {
        #[cfg(test)]
        if let Some(r) = lock(&self.reporter).clone() {
            r(&n);
            return;
        }
        notice::report(&n);
    }

    /// Copy `id` was not received: tells the watcher and the user.
    fn not_received(&self, id: u64, why: Reason) {
        stream::given_up(&self.root.join(dir_name(id)));
        self.finished(&Finished::ReceiveFailed {
            id,
            why: why.to_string(),
        });
        self.notice(Notice::NotReceived { id, why });
    }

    /// Copy `id` did not get to the peer: when it is the clipboard's last,
    /// copying the same files again sends them.
    fn unshared(&self, id: u64) {
        let fp = {
            let mut out = lock(&self.out);
            match out.clip {
                Some((c, fp)) if c == id => {
                    out.clip = None;
                    Some(fp)
                }
                _ => None,
            }
        };
        if let Some(fp) = fp {
            crate::gate::forget(fp);
        }
    }

    /// Copy `id` was stopped by the peer: tells the watcher. The peer tells
    /// its user why (no room, over its limit, cancelled there).
    fn stopped_by_peer(&self, id: u64) {
        self.finished(&Finished::SendFailed {
            id,
            why: WHY_REFUSED.into(),
        });
    }

    /// Copy `id` was not sent: tells the watcher and the user.
    fn not_sent(&self, id: u64, why: Reason) {
        self.finished(&Finished::SendFailed {
            id,
            why: why.to_string(),
        });
        self.notice(Notice::NotSent { why });
    }

    /// How much room there is where copies land, and the most one may take.
    fn room(&self) -> (FreeSpace, Option<u64>) {
        #[cfg(test)]
        if let Some(r) = lock(&self.room).clone() {
            return r;
        }
        (space::free_space(), space::max_copy())
    }

    /// Whether a copy of `files` may come in: at most [`MAX_ENTRIES`], and
    /// room for it (see [`space::check`]). Returns its size.
    fn admit(&self, files: &[(String, u64)]) -> Result<u64, Reason> {
        if files.len() > MAX_ENTRIES {
            return Err(Reason::TooMany);
        }
        let total = files
            .iter()
            .try_fold(0u64, |t, (_, n)| t.checked_add(*n))
            .ok_or_else(|| Reason::Other("sizes add up past 2^64 bytes".into()))?;
        let (free, limit) = self.room();
        let at = |what: &str, e: io::Error| {
            Reason::Other(format!("{what} {}: {e}", self.root.display()))
        };
        fs::create_dir_all(&self.root).map_err(|e| at("making", e))?;
        let free = free(&self.root).map_err(|e| at("free space of", e))?;
        space::check(total, total, free, limit)?;
        Ok(total)
    }

    /// Whether what is left of a copy of `total` bytes, `got` in, still fits.
    fn still_fits(&self, got: u64, total: u64) -> Result<(), Reason> {
        let (free, limit) = self.room();
        let free = free(&self.root)
            .map_err(|e| Reason::Other(format!("free space of {}: {e}", self.root.display())))?;
        space::check(total, total - got.min(total), free, limit)
    }

    /// Tells the peer that its copy `id` was refused or stopped here.
    fn refuse(&self, id: u64) {
        {
            let mut out = lock(&self.out);
            if out.refuse.contains(&id) || out.refuse.len() >= REFUSE_MAX {
                return;
            }
            out.refuse.push(id);
        }
        self.wake.notify_all();
    }

    /// An empty `FileOffer` of `id` from the peer: when `id` is a copy of
    /// ours, the peer refused or stopped it; stops it here and returns true.
    fn refused_by_peer(&self, id: u64) -> bool {
        let mut out = lock(&self.out);
        let queued = matches!(&out.job, Some(Job::Send { id: j, .. }) if *j == id);
        let active = out.active == Some(id);
        if !queued && !active && !out.sent.contains(&id) {
            return false;
        }
        note(&format!("copy {id:016x} {WHY_REFUSED}"));
        if active {
            // `send_job` sees it and says so as it stops.
            out.refused = Some(id);
            out.generation += 1;
            return true;
        }
        if queued {
            out.job = None;
            out.generation += 1;
            drop(out);
            self.stopped_by_peer(id);
        } else {
            // Gone out already, and dropped there after all.
            drop(out);
            self.unshared(id);
        }
        true
    }
}

/// File copy for one side. Copies go over the file channel last given to
/// [`Files::attach`].
pub struct Files {
    shared: Arc<Shared>,
}

/// Every [`Files`] of the process, for [`cancel_copy`].
static ALL: Mutex<Vec<Weak<Shared>>> = Mutex::new(Vec::new());

/// Drops copy `id` with its folder in whichever [`Files`] of this process
/// receives it, as [`Files::cancel_copy`]: the cancel button of the copy's
/// notification, which does not know whose file channel brings it.
pub fn cancel_copy(id: u64) {
    let all: Vec<Arc<Shared>> = lock(&ALL).iter().filter_map(Weak::upgrade).collect();
    for s in all {
        drop_copy(&s, id);
    }
}

impl Files {
    /// Receives into folders under `root`; `deliver` puts a received copy on
    /// the clipboard.
    pub fn new(root: PathBuf, deliver: Deliver) -> Files {
        let f = Files {
            shared: Arc::new(Shared {
                root,
                deliver,
                out: Mutex::new(Out::default()),
                wake: Condvar::new(),
                incoming: Mutex::new(In::default()),
                chan: Mutex::new(None),
                watcher: Mutex::new(None),
                paste: Mutex::new(None),
                pasting: Mutex::new(Pasting::default()),
                swap: Mutex::new(()),
                #[cfg(test)]
                after_write: Mutex::new(None),
                #[cfg(test)]
                reporter: Mutex::new(None),
                #[cfg(test)]
                room: Mutex::new(None),
            }),
        };
        let mut all = lock(&ALL);
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(&f.shared));
        drop(all);
        f
    }

    /// Uses `conn`, a file channel whose stream `socket` is a clone of, in
    /// place of the one before (which is closed).
    pub fn attach(&self, conn: Conn, socket: TcpStream) -> io::Result<()> {
        let _swap = lock(&self.shared.swap);
        self.close();
        let (reader, writer) = conn.split();
        let stop = Arc::new(AtomicBool::new(false));
        let closer = socket.try_clone_private()?;
        let r = {
            let (s, stop) = (self.shared.clone(), stop.clone());
            thread::Builder::new()
                .name("files-in".into())
                .spawn(move || {
                    read_loop(&s, reader, &stop);
                    // A frame that does not open (another key, changed on
                    // the way) or the peer leaving ends the channel both
                    // ways, so the peer hears of it and the writer stops.
                    let _ = closer.shutdown(Shutdown::Both);
                })?
        };
        let w = {
            let (s, stop) = (self.shared.clone(), stop.clone());
            thread::Builder::new()
                .name("files-out".into())
                .spawn(move || write_loop(&s, writer, &stop))?
        };
        *lock(&self.shared.chan) = Some(Chan {
            socket,
            stop,
            threads: vec![r, w],
        });
        Ok(())
    }

    /// Closes the file channel, calling off copies on their way both ways.
    pub fn detach(&self) {
        let _swap = lock(&self.shared.swap);
        self.close();
    }

    /// [`Files::detach`] for a caller holding `swap`.
    fn close(&self) {
        let old = lock(&self.shared.chan).take();
        if let Some(c) = old {
            {
                // Under the lock the writer checks `stop` with, so it cannot
                // miss the wake-up.
                let _out = lock(&self.shared.out);
                c.stop.store(true, Ordering::Release);
            }
            self.shared.wake.notify_all();
            c.close();
        }
        // A copy the writer never took goes with the channel: say so, or
        // whoever waits for it waits for nothing.
        let queued = {
            let mut out = lock(&self.shared.out);
            out.refuse.clear();
            out.job.take()
        };
        if let Some(Job::Send { id, .. }) = queued {
            note(&format!("copy {id:016x} not sent: {WHY_CLOSED}"));
            self.shared.not_sent(id, Reason::ConnectionLost);
        }
        drop_incoming(&self.shared, |_, _| true);
    }

    pub fn attached(&self) -> bool {
        lock(&self.shared.chan).is_some()
    }

    /// Sends the files and folders at `paths` to the peer, calling off a copy
    /// still being sent. Returns at once with the id of the copy, `None` when
    /// there is no file channel; listing and reading happen on the channel's
    /// thread.
    pub fn send(&self, paths: Vec<PathBuf>) -> Option<u64> {
        let id = new_id();
        self.queue(id, paths, false).then_some(id)
    }

    /// [`Files::send`] as copy `id`, from [`copy_id`], for a drag: a newer
    /// clipboard change does not call it off. False when there is no file
    /// channel.
    pub fn send_as(&self, id: u64, paths: Vec<PathBuf>) -> bool {
        self.queue(id, paths, true)
    }

    /// Queues copy `id` of `paths`, a drag's when `drag`; false when there
    /// is no file channel.
    fn queue(&self, id: u64, paths: Vec<PathBuf>, drag: bool) -> bool {
        if !self.attached() {
            note("files copied, but there is no file channel to the peer; not sent");
            if !drag {
                crate::files_not_shared(&paths);
            }
            self.shared.notice(Notice::NotSent {
                why: Reason::NoChannel,
            });
            return false;
        }
        let mut out = lock(&self.shared.out);
        out.generation += 1;
        if !drag {
            out.clip = Some((id, crate::gate::files_fingerprint(&paths)));
        }
        if let Some(Job::Send { id: old, .. }) = out.job.replace(Job::Send { id, paths, drag }) {
            drop(out);
            self.shared.finished(&Finished::SendFailed {
                id: old,
                why: notice::WHY_REPLACED.into(),
            });
        } else {
            drop(out);
        }
        self.shared.wake.notify_all();
        true
    }

    /// Calls `watcher` with every copy that ends from now on, in place of the
    /// one before.
    pub fn watch(&self, watcher: Watcher) {
        *lock(&self.shared.watcher) = Some(Arc::new(watcher));
    }

    /// Stops calling the watcher.
    pub fn unwatch(&self) {
        *lock(&self.shared.watcher) = None;
    }

    /// The folder copy `id` is received into.
    pub fn dir_of(&self, id: u64) -> PathBuf {
        self.shared.root.join(dir_name(id))
    }

    /// A newer clipboard change: calls off the copy being sent, if any,
    /// unless it is a drag's.
    pub fn cancel_outgoing(&self) {
        self.call_off(|id, drag| {
            if drag {
                note(&format!(
                    "copy {id:016x} is a drag's: a newer clipboard change leaves it"
                ));
            }
            !drag
        });
    }

    /// Calls off copy `id` if it is the one being sent or about to be,
    /// whatever it is for.
    pub fn cancel_sending(&self, id: u64) {
        self.call_off(|current, _| current == id);
    }

    /// Calls off the copy being sent or about to be, if any, when `which`
    /// says so of its id and whether it is a drag's.
    fn call_off(&self, which: impl FnOnce(u64, bool) -> bool) {
        let mut out = lock(&self.shared.out);
        let (id, drag, pending) = match (&out.job, out.active) {
            (Some(Job::Send { id, drag, .. }), _) => (*id, *drag, true),
            (_, Some(id)) => (id, out.dragging, false),
            _ => return,
        };
        if !which(id, drag) {
            return;
        }
        out.generation += 1;
        out.job = Some(Job::Cancel { id });
        drop(out);
        self.shared.wake.notify_all();
        // A copy being sent says so itself when it stops.
        if pending {
            self.shared.finished(&Finished::SendFailed {
                id,
                why: WHY_CALLED_OFF.into(),
            });
        }
    }

    /// Puts copies on `paste` as soon as they start coming in, from the next
    /// one on; with `None`, once they are in (through `deliver`).
    pub fn paste_to(&self, paste: Option<Arc<dyn Paste>>) {
        *lock(&self.shared.paste) = paste;
    }

    /// A newer clipboard change: drops the copy being received, if any,
    /// with its folder, unless it is a drag's or a paste reads it already,
    /// and has the peer stop sending it. Returns at once: the folder is
    /// removed on another thread.
    pub fn cancel_incoming(&self) {
        let mut dropped = None;
        drop_incoming(&self.shared, |st, pasting| {
            let Some(id) = st.receiving else {
                return true;
            };
            if st.drag {
                note(&format!(
                    "copy {id:016x} is a drag's: a newer clipboard change leaves it"
                ));
                return false;
            }
            if pasting.read(id) {
                note(&format!(
                    "copy {id:016x} is being pasted: a newer clipboard change leaves it"
                ));
                return false;
            }
            dropped = Some(id);
            true
        });
        if let Some(id) = dropped {
            self.shared.refuse(id);
        }
    }

    /// Drops copy `id` with its folder if it is the one being received,
    /// whatever it is for, and has the peer stop sending it. Returns at
    /// once, as [`Files::cancel_incoming`].
    pub fn cancel_copy(&self, id: u64) {
        drop_copy(&self.shared, id);
    }

    /// What of a local clipboard change goes to the peer as `ClipOffer`: a
    /// file list is sent as files here, and `None` returned; anything else
    /// calls off copies on their way for the clipboard (it is newer; a
    /// drag's goes on) and is returned.
    pub fn route(&self, formats: Formats) -> Option<Formats> {
        if let Some(paths) = files_of(&formats) {
            self.send(paths);
            return None;
        }
        self.cancel_outgoing();
        self.cancel_incoming();
        Some(without_files(formats))
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        self.detach();
    }
}

/// Drops copy `id` with its folder if `s` receives it, and tells the peer,
/// which stops sending it.
fn drop_copy(s: &Shared, id: u64) {
    let mut dropped = false;
    drop_incoming(s, |st, _| {
        dropped = st.receiving == Some(id);
        dropped
    });
    if dropped {
        s.refuse(id);
    }
}

/// Drops the copy `s` receives, if any, when `drop` says so of it.
fn drop_incoming(s: &Shared, drop: impl FnOnce(&In, &Pasting) -> bool) {
    let (id, taken) = {
        let mut st = lock(&s.incoming);
        if !drop(&st, &lock(&s.pasting)) {
            return;
        }
        st.cancels += 1;
        st.drag = false;
        (st.receiving.take(), st.current.take())
    };
    if let Some(id) = id {
        note(&format!("copy {id:016x} called off"));
        s.not_received(id, Reason::CalledOff);
    }
    // When the read thread has the copy out, it removes the folder itself
    // once it sees `cancels` moved on.
    if let Some(inc) = taken {
        discard(inc);
    }
}

/// Drops `inc` and removes its folder on a thread of its own, so the caller
/// does not wait for a large folder; in place if no thread can be started.
fn discard(inc: Incoming) {
    let slot = Arc::new(Mutex::new(Some(inc)));
    let theirs = slot.clone();
    let spawned = thread::Builder::new()
        .name("files-rm".into())
        .spawn(move || {
            let taken = lock(&theirs).take();
            if let Some(inc) = taken {
                inc.abort();
            }
        });
    if spawned.is_err() {
        let taken = lock(&slot).take();
        if let Some(inc) = taken {
            inc.abort();
        }
    }
}

/// What the read thread knows of the copy coming in besides [`Incoming`].
struct Coming {
    items: usize,
    entries: Arc<[Entry]>,
    /// Bytes written since the free space was looked at last.
    unchecked: u64,
    logged: Tenths,
}

fn read_loop(s: &Shared, mut reader: ConnReader, stop: &AtomicBool) {
    let mut last_note = Instant::now();
    let mut coming = Coming {
        items: 0,
        entries: Arc::from(Vec::new()),
        unchecked: 0,
        logged: Tenths::default(),
    };
    loop {
        let msg = match reader.recv() {
            Ok(m) => m,
            Err(e) => {
                if !stop.load(Ordering::Acquire) {
                    note(&format!("file channel closed: {e}"));
                }
                break;
            }
        };
        match msg {
            Msg::FileOffer { transfer_id, files }
                if files.is_empty() && s.refused_by_peer(transfer_id) => {}
            Msg::FileOffer { transfer_id, files } => {
                // Taken out under the lock; removed and made outside it.
                let (old, prev, cancels) = {
                    let mut st = lock(&s.incoming);
                    st.receiving = None;
                    st.drag = false;
                    let prev = if files.is_empty() {
                        None
                    } else {
                        st.last.take()
                    };
                    (st.current.take(), prev, st.cancels)
                };
                if let Some(inc) = old {
                    let id = inc.id();
                    note(&format!("copy {id:016x} replaced"));
                    inc.abort();
                    if id != transfer_id {
                        s.finished(&Finished::ReceiveFailed {
                            id,
                            why: notice::WHY_REPLACED.into(),
                        });
                    }
                }
                if files.is_empty() {
                    note(&format!("copy {transfer_id:016x} {WHY_PEER_CALLED_OFF}"));
                    let why = Reason::of(WHY_PEER_CALLED_OFF);
                    s.not_received(transfer_id, why);
                    continue;
                }
                if let Some(prev) = prev {
                    transfer::remove_dir(&s.root.join(dir_name(prev)));
                }
                let started = s.admit(&files).and_then(|_| {
                    Incoming::start(&s.root, transfer_id, &files).map_err(Reason::Other)
                });
                match started {
                    Ok(inc) => {
                        let mut st = lock(&s.incoming);
                        if st.cancels != cancels {
                            drop(st);
                            note(&format!("copy {transfer_id:016x} called off"));
                            inc.abort();
                            s.not_received(transfer_id, Reason::CalledOff);
                            continue;
                        }
                        let (_, total) = inc.progress();
                        coming = Coming {
                            items: inc.items(),
                            entries: Arc::from(inc.entries()),
                            unchecked: 0,
                            logged: Tenths::default(),
                        };
                        note(&format!(
                            "receiving copy {transfer_id:016x}: {} entries, {}",
                            inc.entries().len(),
                            mib(total)
                        ));
                        st.receiving = Some(transfer_id);
                        st.current = Some(inc);
                        drop(st);
                        last_note = Instant::now();
                        s.notice(Notice::Receiving {
                            id: transfer_id,
                            items: coming.items,
                            got: 0,
                            total,
                        });
                        let drag = s.finished(&Finished::Receiving {
                            id: transfer_id,
                            entries: coming.entries.clone(),
                            got: 0,
                            total,
                        });
                        s.coming(transfer_id, &coming.entries, drag);
                    }
                    Err(why) => {
                        note(&format!("copy {transfer_id:016x} refused: {why}"));
                        s.refuse(transfer_id);
                        s.not_received(transfer_id, why);
                    }
                }
            }
            Msg::FileChunk {
                transfer_id,
                index,
                offset,
                data,
            } => {
                let (mut inc, cancels) = {
                    let mut st = lock(&s.incoming);
                    if st.current.as_ref().map(Incoming::id) != Some(transfer_id) {
                        continue;
                    }
                    (st.current.take().expect("checked above"), st.cancels)
                };
                let mut written = inc.push(index, offset, &data).map_err(Reason::Other);
                coming.unchecked += data.len() as u64;
                if written.is_ok() && coming.unchecked >= space::CHECK_EVERY {
                    coming.unchecked = 0;
                    let (got, total) = inc.progress();
                    written = s.still_fits(got, total);
                }
                #[cfg(test)]
                if let Some(hook) = lock(&s.after_write).as_mut() {
                    hook();
                }
                let mut st = lock(&s.incoming);
                if st.cancels != cancels {
                    // Called off while being written: its folder is ours to
                    // remove, now that nothing writes to it.
                    drop(st);
                    inc.abort();
                    continue;
                }
                match written {
                    Err(why) => {
                        st.receiving = None;
                        drop(st);
                        note(&format!("copy {transfer_id:016x} dropped: {why}"));
                        inc.abort();
                        s.refuse(transfer_id);
                        s.not_received(transfer_id, why);
                    }
                    Ok(()) => {
                        let (got, total) = inc.progress();
                        st.current = Some(inc);
                        drop(st);
                        if coming.logged.passed(got, total) {
                            note(&format!(
                                "copy {transfer_id:016x}: {} of {}",
                                mib(got),
                                mib(total)
                            ));
                        }
                        if last_note.elapsed() >= PROGRESS_EVERY {
                            last_note = Instant::now();
                            s.notice(Notice::Receiving {
                                id: transfer_id,
                                items: coming.items,
                                got,
                                total,
                            });
                            let drag = s.finished(&Finished::Receiving {
                                id: transfer_id,
                                entries: coming.entries.clone(),
                                got,
                                total,
                            });
                            s.part(transfer_id, drag);
                        }
                    }
                }
            }
            Msg::FileDone {
                transfer_id,
                sha256,
            } => {
                let (inc, cancels) = {
                    let mut st = lock(&s.incoming);
                    if st.current.as_ref().map(Incoming::id) != Some(transfer_id) {
                        continue;
                    }
                    (st.current.take().expect("checked above"), st.cancels)
                };
                let (_, total) = inc.progress();
                let finished = inc.finish(sha256);
                let mut st = lock(&s.incoming);
                let called_off = st.cancels != cancels;
                if !called_off {
                    st.receiving = None;
                    st.drag = false;
                }
                match finished {
                    Ok(_) if called_off => {
                        drop(st);
                        transfer::remove_dir(&s.root.join(dir_name(transfer_id)));
                    }
                    Ok(paths) => {
                        st.last = Some(transfer_id);
                        drop(st);
                        let taken = s.finished(&Finished::Received {
                            id: transfer_id,
                            paths: paths.clone(),
                        });
                        // Checked: a paste reading it gets its last bytes.
                        let (landed, pasted) = {
                            let mut p = lock(&s.pasting);
                            let read = p.read(transfer_id);
                            (p.received(transfer_id, taken), read)
                        };
                        let pasted = pasted && landed == Landed::On;
                        stream::given_up(&s.root.join(dir_name(transfer_id)));
                        if landed == Landed::TakeOff {
                            s.withdraw(transfer_id);
                        }
                        if taken {
                            note(&format!(
                                "copy {transfer_id:016x} received, SHA-256 matches: {} item(s) dropped",
                                paths.len()
                            ));
                        } else if landed == Landed::On {
                            note(&format!(
                                "copy {transfer_id:016x} received, SHA-256 matches: {} item(s) on the clipboard since it began",
                                paths.len()
                            ));
                        } else {
                            note(&format!(
                                "copy {transfer_id:016x} received, SHA-256 matches: {} item(s) on the clipboard",
                                paths.len()
                            ));
                            (s.deliver)(vec![(MIME_FILES.to_owned(), uri_list(&paths))]);
                        }
                        s.notice(Notice::Received {
                            id: transfer_id,
                            items: paths.len(),
                            total,
                            dropped: taken,
                            pasted,
                        });
                    }
                    Err(e) => {
                        drop(st);
                        note(&format!("copy {transfer_id:016x} dropped: {e}"));
                        s.not_received(transfer_id, Reason::of(&e));
                    }
                }
            }
            Msg::Bye => break,
            other => note(&format!("ignoring {other:?} on the file channel")),
        }
    }
    let taken = {
        let mut st = lock(&s.incoming);
        st.receiving = None;
        st.current.take()
    };
    if let Some(inc) = taken {
        let id = inc.id();
        inc.abort();
        s.not_received(id, Reason::ConnectionLost);
    }
}

/// Sends the refusals waiting in `s`, as an empty `FileOffer` each.
fn send_refusals(s: &Shared, writer: &mut ConnWriter) -> Result<(), String> {
    let ids = std::mem::take(&mut lock(&s.out).refuse);
    for transfer_id in ids {
        writer
            .send(&Msg::FileOffer {
                transfer_id,
                files: Vec::new(),
            })
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn write_loop(s: &Shared, mut writer: ConnWriter, stop: &AtomicBool) {
    loop {
        let job = {
            let mut out = lock(&s.out);
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                if !out.refuse.is_empty() {
                    break None;
                }
                if let Some(j) = out.job.take() {
                    break Some((j, out.generation));
                }
                out = s.wake.wait(out).unwrap_or_else(|e| e.into_inner());
            }
        };
        let r = match job {
            None => send_refusals(s, &mut writer),
            Some((Job::Cancel { id }, _)) => writer
                .send(&Msg::FileOffer {
                    transfer_id: id,
                    files: Vec::new(),
                })
                .map_err(|e| e.to_string()),
            Some((Job::Send { id, paths, drag }, generation)) => {
                {
                    let mut out = lock(&s.out);
                    out.active = Some(id);
                    out.dragging = drag;
                }
                let r = send_job(s, &mut writer, id, &paths, generation, stop);
                let mut out = lock(&s.out);
                out.active = None;
                out.dragging = false;
                out.refused = None;
                drop(out);
                r
            }
        };
        if let Err(e) = r {
            if !stop.load(Ordering::Acquire) {
                note(&format!("{WHY_CHANNEL_FAILED}: {e}"));
            }
            let _ = writer.shutdown();
            return;
        }
    }
}

/// Lists and sends one copy; `Err` only when the channel failed.
fn send_job(
    s: &Shared,
    writer: &mut ConnWriter,
    id: u64,
    paths: &[PathBuf],
    generation: u64,
    stop: &AtomicBool,
) -> Result<(), String> {
    let entries = match list::expand(paths) {
        Ok(e) if e.is_empty() => {
            note("nothing to send in the copied files");
            s.not_sent(id, Reason::Other("nothing to send".into()));
            return Ok(());
        }
        Ok(e) => e,
        Err(e) => {
            note(&format!("copied files not sent: {e}"));
            let why = if list::is_too_many(&e) {
                Reason::TooMany
            } else {
                Reason::Other(e.to_string())
            };
            s.not_sent(id, why);
            return Ok(());
        }
    };
    let total = list::total_size(&entries);
    note(&format!(
        "sending copy {id:016x}: {} entries, {}",
        entries.len(),
        mib(total)
    ));
    let started = Instant::now();
    let mut logged = Tenths::default();
    let r = send(
        id,
        &entries,
        &mut |m| {
            send_refusals(s, writer)?;
            writer.send(m).map_err(|e| e.to_string())
        },
        &|| stop.load(Ordering::Acquire) || lock(&s.out).generation != generation,
        &mut |sent| {
            if logged.passed(sent, total) {
                note(&format!("copy {id:016x}: {} of {}", mib(sent), mib(total)));
            }
        },
    );
    match r {
        Ok(SendEnd::Done) => {
            let secs = started.elapsed().as_secs_f64().max(1e-3);
            note(&format!(
                "copy {id:016x} sent in {secs:.1} s ({}/s)",
                mib((total as f64 / secs) as u64)
            ));
            // No longer active and among the sent at once: a refusal coming
            // now is told by `refused_by_peer`, one that came before is here.
            let refused = {
                let mut out = lock(&s.out);
                out.active = None;
                went_out(&mut out, id);
                out.refused.take() == Some(id)
            };
            s.finished(&Finished::Sent { id });
            if refused {
                note(&format!("copy {id:016x} sent, but {WHY_REFUSED}"));
                s.unshared(id);
            }
            Ok(())
        }
        Ok(SendEnd::Cancelled) => {
            let refused = {
                let mut out = lock(&s.out);
                went_out(&mut out, id);
                out.refused == Some(id)
            };
            if refused {
                note(&format!("copy {id:016x} stopped: {WHY_REFUSED}"));
                s.stopped_by_peer(id);
            } else {
                note(&format!("copy {id:016x} called off"));
                s.finished(&Finished::SendFailed {
                    id,
                    why: WHY_CALLED_OFF.into(),
                });
            }
            Ok(())
        }
        Err(SendError::Source(e)) => {
            went_out(&mut lock(&s.out), id);
            note(&format!("copy {id:016x} called off: {e}"));
            s.not_sent(id, Reason::Other(e));
            Ok(())
        }
        Err(SendError::Channel(e)) => {
            s.not_sent(id, Reason::ConnectionLost);
            Err(e)
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use proto::Channel;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicU64;
    use std::sync::mpsc;

    /// A folder removed again when dropped.
    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> TempDir {
            let p = std::env::temp_dir().join(format!(
                "floe-files-test-{tag}-{}-{:x}",
                std::process::id(),
                new_id()
            ));
            fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sha(data: &[u8]) -> Vec<u8> {
        ring::digest::digest(&ring::digest::SHA256, data)
            .as_ref()
            .to_vec()
    }

    /// Two `Files` joined by a file channel over loopback; each delivers to a
    /// channel of its own.
    fn pair(
        t: &TempDir,
    ) -> (
        Files,
        mpsc::Receiver<Formats>,
        Files,
        mpsc::Receiver<Formats>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            assert_eq!(
                Channel::peek(&s, Duration::from_secs(5)).unwrap(),
                Some(Channel::Files)
            );
            // As the server does: the wait of `peek` would close an idle
            // channel.
            s.set_read_timeout(None).unwrap();
            let socket = s.try_clone().unwrap();
            (Conn::server_for(s, "pw", Channel::Files).unwrap(), socket)
        });
        let s = TcpStream::connect(addr).unwrap();
        let socket = s.try_clone().unwrap();
        let client = Conn::client_for(s, "pw", Channel::Files).unwrap();
        let (server, server_socket) = server.join().unwrap();
        let make = |name: &str| {
            let (tx, rx) = mpsc::channel();
            let tx = Mutex::new(tx);
            let f = Files::new(
                t.path().join(name),
                Box::new(move |formats| {
                    let _ = lock(&tx).send(formats);
                }),
            );
            (f, rx)
        };
        let (a, a_rx) = make("a-in");
        let (b, b_rx) = make("b-in");
        a.attach(client, socket).unwrap();
        b.attach(server, server_socket).unwrap();
        (a, a_rx, b, b_rx)
    }

    #[test]
    fn progress_is_logged_once_per_tenth_passed() {
        let mut t = Tenths::default();
        let logged: Vec<u64> = [0, 5, 10, 19, 20, 55, 56, 99, 100, 100]
            .into_iter()
            .filter(|&done| t.passed(done, 100))
            .collect();
        assert_eq!(logged, [10, 20, 55, 99, 100]);
        // A large copy: no overflow, and nothing past the end.
        let mut t = Tenths::default();
        assert!(!t.passed(u64::MAX / 11, u64::MAX));
        assert!(t.passed(u64::MAX / 10 + 1, u64::MAX));
        assert!(t.passed(u64::MAX, u64::MAX));
        assert!(!t.passed(u64::MAX, u64::MAX));
        // An empty copy is done at once.
        assert!(Tenths::default().passed(0, 0));
    }

    #[test]
    fn copied_files_and_a_folder_arrive_both_ways_and_replace_the_last_copy() {
        let t = TempDir::new("engine");
        let src = t.path().join("src");
        fs::create_dir_all(src.join("folder/inner")).unwrap();
        fs::write(src.join("one.txt"), b"first file").unwrap();
        fs::write(src.join("two.bin"), vec![9u8; 200_000]).unwrap();
        fs::write(src.join("folder/inner/three.txt"), b"third").unwrap();
        let (a, a_rx, b, b_rx) = pair(&t);

        let list = uri_list(&[src.join("one.txt"), src.join("two.bin"), src.join("folder")]);
        assert_eq!(
            a.route(vec![
                (MIME_FILES.to_owned(), list),
                (crate::MIME_TEXT.to_owned(), b"paths".to_vec()),
            ]),
            None
        );
        let got = b_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let paths = files_of(&got).unwrap();
        assert_eq!(paths.len(), 3);
        let dir = paths[0].parent().unwrap().to_path_buf();
        assert_eq!(dir.parent().unwrap(), t.path().join("b-in"));
        assert_eq!(
            sha(&fs::read(dir.join("two.bin")).unwrap()),
            sha(&vec![9u8; 200_000])
        );
        assert_eq!(fs::read(dir.join("one.txt")).unwrap(), b"first file");
        assert_eq!(
            fs::read(dir.join("folder/inner/three.txt")).unwrap(),
            b"third"
        );

        b.send(vec![src.join("one.txt")]);
        let back = files_of(&a_rx.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        assert_eq!(fs::read(&back[0]).unwrap(), b"first file");

        a.send(vec![src.join("folder")]);
        let next = files_of(&b_rx.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        assert_eq!(fs::read(next[0].join("inner/three.txt")).unwrap(), b"third");
        assert!(!dir.exists(), "the copy before is removed");

        assert_eq!(
            a.route(vec![(crate::MIME_TEXT.to_owned(), b"t".to_vec())]),
            Some(vec![(crate::MIME_TEXT.to_owned(), b"t".to_vec())])
        );
    }

    #[test]
    fn a_newer_change_calls_off_a_copy_on_its_way() {
        let t = TempDir::new("cancel-engine");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![1u8; 32 << 20]).unwrap();
        fs::write(src.join("small.txt"), b"small").unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);

        a.send(vec![src.join("big.bin")]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock(&b.shared.incoming).receiving.is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(lock(&b.shared.incoming).receiving.is_some());
        a.send(vec![src.join("small.txt")]);
        let got = files_of(&b_rx.recv_timeout(Duration::from_secs(20)).unwrap()).unwrap();
        assert_eq!(got.len(), 1);
        assert!(got[0].ends_with("small.txt"));
        assert!(b_rx.recv_timeout(Duration::from_millis(300)).is_err());
        let left: Vec<_> = fs::read_dir(t.path().join("b-in")).unwrap().collect();
        assert_eq!(left.len(), 1, "only the finished copy is kept");

        a.send(vec![src.join("big.bin")]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock(&b.shared.incoming).receiving.is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            a.route(vec![(crate::MIME_TEXT.to_owned(), b"newer".to_vec())]),
            Some(vec![(crate::MIME_TEXT.to_owned(), b"newer".to_vec())])
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock(&b.shared.incoming).receiving.is_some() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(lock(&b.shared.incoming).receiving.is_none());
        assert!(b_rx.recv_timeout(Duration::from_millis(500)).is_err());

        drop(a);
        drop(b);
    }

    /// One end of a file channel as `Files::attach` takes it, and the raw
    /// stream of the far end, to see whether the channel was closed.
    fn channel() -> ((Conn, TcpStream), TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            Channel::peek(&s, Duration::from_secs(5)).unwrap();
            s.set_read_timeout(None).unwrap();
            let socket = s.try_clone().unwrap();
            (Conn::server_for(s, "pw", Channel::Files).unwrap(), socket)
        });
        let s = TcpStream::connect(addr).unwrap();
        let far = s.try_clone().unwrap();
        let _client = Conn::client_for(s, "pw", Channel::Files).unwrap();
        (server.join().unwrap(), far)
    }

    /// Whether `far` still sees its channel open after `wait`.
    fn still_open(far: &TcpStream, wait: Duration) -> bool {
        use std::io::Read;
        far.set_read_timeout(Some(wait)).unwrap();
        let mut b = [0u8; 256];
        loop {
            match (&*far).read(&mut b) {
                Ok(0) => return false,
                Ok(_) => continue,
                Err(e) => {
                    return matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    );
                }
            }
        }
    }

    #[test]
    fn two_channels_attached_at_once_leave_one_to_close() {
        let t = TempDir::new("attach-race");
        let runs = 40;
        let mut left_open = 0;
        for i in 0..runs {
            let f = Files::new(t.path().join(format!("in{i}")), Box::new(|_| {}));
            let (one, far_one) = channel();
            let (two, far_two) = channel();
            let barrier = std::sync::Barrier::new(2);
            thread::scope(|sc| {
                for (conn, socket) in [one, two] {
                    let (f, barrier) = (&f, &barrier);
                    sc.spawn(move || {
                        barrier.wait();
                        f.attach(conn, socket).unwrap();
                    });
                }
            });
            f.detach();
            let wait = Duration::from_millis(500);
            if still_open(&far_one, wait) || still_open(&far_two, wait) {
                left_open += 1;
            }
        }
        assert_eq!(left_open, 0, "{left_open}/{runs} runs left a channel open");
    }

    #[test]
    fn cancel_incoming_does_not_wait_for_a_large_folder_to_go() {
        let t = TempDir::new("cancel-wait");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("small.txt"), b"small").unwrap();
        let (a, _a_rx, b, _b_rx) = pair(&t);
        // A received copy of many files, removed when the next copy starts.
        let big = t.path().join("b-in").join(dir_name(7));
        fs::create_dir_all(&big).unwrap();
        for i in 0..20_000 {
            fs::write(big.join(format!("f{i:05}")), b"x").unwrap();
        }
        lock(&b.shared.incoming).last = Some(7);

        let mut longest = Duration::ZERO;
        let mut calls = 0u32;
        a.send(vec![src.join("small.txt")]);
        let deadline = Instant::now() + Duration::from_secs(30);
        while big.exists() && Instant::now() < deadline {
            let t0 = Instant::now();
            b.cancel_incoming();
            longest = longest.max(t0.elapsed());
            calls += 1;
            thread::sleep(Duration::from_micros(200));
        }
        assert!(!big.exists(), "the copy before was removed");
        eprintln!("cancel_incoming took {longest:?} at most over {calls} calls");
        assert!(
            longest < Duration::from_millis(20),
            "cancel_incoming took {longest:?} at most over {calls} calls"
        );
    }

    #[test]
    fn a_copy_called_off_while_a_piece_is_written_is_removed_after_the_write() {
        let t = TempDir::new("cancel-write");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![3u8; 8 << 20]).unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        let inbox = t.path().join("b-in");
        // Copy folders; the `.part` mark beside one is not counted.
        let copies = || {
            fs::read_dir(&inbox)
                .map(|d| d.flatten().filter(|e| e.path().is_dir()).count())
                .unwrap_or(0)
        };
        let (written_tx, written_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let mut once = Some((written_tx, go_rx));
        *lock(&b.shared.after_write) = Some(Box::new(move || {
            if let Some((written, go)) = once.take() {
                let _ = written.send(());
                let _ = go.recv();
            }
        }));

        a.send(vec![src.join("big.bin")]);
        written_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        {
            let st = lock(&b.shared.incoming);
            assert!(st.receiving.is_some());
            assert!(st.current.is_none(), "the read thread has the copy out");
        }
        b.cancel_incoming();
        assert!(lock(&b.shared.incoming).receiving.is_none());
        assert_eq!(copies(), 1, "not removed under the read thread's write");
        go_tx.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        while copies() > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            copies(),
            0,
            "the read thread removes the folder after the write"
        );
        // The rest of the copy still arriving is not written anywhere.
        thread::sleep(Duration::from_millis(300));
        assert_eq!(copies(), 0);
        assert!(b_rx.recv_timeout(Duration::from_millis(100)).is_err());
        assert!(lock(&b.shared.incoming).current.is_none());
    }

    #[test]
    fn without_a_channel_nothing_is_sent() {
        let t = TempDir::new("nochan");
        let f = Files::new(t.path().join("in"), Box::new(|_| panic!("delivered")));
        assert!(!f.attached());
        assert_eq!(f.send(vec![t.path().to_path_buf()]), None);
        assert!(lock(&f.shared.out).job.is_none());
    }

    /// Calls `f`'s watcher into a channel; takes received copies when `take`.
    fn watched(f: &Files, take: bool) -> mpsc::Receiver<Finished> {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        f.watch(Box::new(move |e| {
            if matches!(e, Finished::Receiving { .. }) {
                return false;
            }
            let _ = lock(&tx).send(e.clone());
            take
        }));
        rx
    }

    #[test]
    fn the_watcher_hears_how_copies_end_and_may_keep_them_off_the_clipboard() {
        let t = TempDir::new("watch");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("one.txt"), b"one").unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        let sent = watched(&a, false);
        let got = watched(&b, true);
        let wait = Duration::from_secs(10);

        let id = a.send(vec![src.join("one.txt")]).unwrap();
        assert_eq!(sent.recv_timeout(wait).unwrap(), Finished::Sent { id });
        let dir = b.dir_of(id);
        assert_eq!(
            got.recv_timeout(wait).unwrap(),
            Finished::Received {
                id,
                paths: vec![dir.join("one.txt")]
            }
        );
        assert_eq!(fs::read(dir.join("one.txt")).unwrap(), b"one");
        assert!(
            b_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "taken: not on the clipboard"
        );

        // Nothing to send in it: the sender hears it failed.
        let id = a.send(vec![src.join("missing")]).unwrap();
        assert!(matches!(
            sent.recv_timeout(wait).unwrap(),
            Finished::SendFailed { id: i, .. } if i == id
        ));

        // Untaken copies still go to the clipboard.
        b.unwatch();
        a.send(vec![src.join("one.txt")]).unwrap();
        assert!(files_of(&b_rx.recv_timeout(wait).unwrap()).is_some());
    }

    #[test]
    fn a_copy_called_off_is_heard_on_both_sides() {
        let t = TempDir::new("watch-cancel");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![1u8; 64 << 20]).unwrap();
        let (a, _a_rx, b, _b_rx) = pair(&t);
        let sent = watched(&a, false);
        let got = watched(&b, true);
        let wait = Duration::from_secs(10);

        let id = a.send(vec![src.join("big.bin")]).unwrap();
        // Once the receiver has the offer, call it off from there.
        let started = Instant::now();
        while lock(&b.shared.incoming).receiving != Some(id) {
            assert!(started.elapsed() < wait, "the offer never came");
            thread::sleep(Duration::from_millis(5));
        }
        b.cancel_incoming();
        assert!(matches!(
            got.recv_timeout(wait).unwrap(),
            Finished::ReceiveFailed { id: i, .. } if i == id
        ));
        a.cancel_sending(id + 1);
        a.cancel_sending(id);
        loop {
            match sent.recv_timeout(wait).unwrap() {
                Finished::SendFailed { id: i, .. } if i == id => break,
                // It may have gone out whole before the call.
                Finished::Sent { id: i } if i == id => break,
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_copy_called_off_by_id_stops_its_sender() {
        let t = TempDir::new("cancel-stops-sender");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![1u8; 64 << 20]).unwrap();
        let (a, _a_rx, b, _b_rx) = pair(&t);
        let sent = watched(&a, false);
        let wait = Duration::from_secs(10);
        let id = a.send(vec![src.join("big.bin")]).unwrap();
        let started = Instant::now();
        while lock(&b.shared.incoming).receiving != Some(id) {
            assert!(started.elapsed() < wait, "the offer never came");
            thread::sleep(Duration::from_millis(5));
        }
        // Nothing calls it off on the sending side: the receiver's word
        // stops it.
        b.cancel_copy(id);
        let end = loop {
            match sent.recv_timeout(wait).unwrap() {
                e @ (Finished::SendFailed { id: i, .. } | Finished::Sent { id: i }) if i == id => {
                    break e;
                }
                _ => continue,
            }
        };
        assert_eq!(
            end,
            Finished::SendFailed {
                id,
                why: WHY_REFUSED.into()
            }
        );
    }

    /// The end of copy `id` that `sent` tells, whole or not.
    fn end_of(sent: &mpsc::Receiver<Finished>, id: u64) -> Finished {
        loop {
            match sent.recv_timeout(Duration::from_secs(10)).unwrap() {
                e @ (Finished::SendFailed { id: i, .. } | Finished::Sent { id: i }) if i == id => {
                    return e;
                }
                _ => continue,
            }
        }
    }

    /// Waits until `f` receives a copy other than `not`; returns its id.
    fn receiving_other_than(f: &Files, not: Option<u64>) -> u64 {
        let started = Instant::now();
        loop {
            let now = lock(&f.shared.incoming).receiving;
            if let Some(id) = now.filter(|id| Some(*id) != not) {
                return id;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the offer never came"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_newer_clipboard_change_on_the_receiver_stops_the_sender() {
        let t = TempDir::new("change-stops-sender");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![4u8; 64 << 20]).unwrap();
        let (a, _a_rx, b, _b_rx) = pair(&t);
        let sent = watched(&a, false);
        let id = a.send(vec![src.join("big.bin")]).unwrap();
        receiving_other_than(&b, None);
        b.cancel_incoming();
        assert_eq!(
            end_of(&sent, id),
            Finished::SendFailed {
                id,
                why: WHY_REFUSED.into()
            }
        );
    }

    #[test]
    fn files_the_peer_stopped_go_again_when_copied_again() {
        let t = TempDir::new("copy-again");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![2u8; 64 << 20]).unwrap();
        let (a, _a_rx, b, _b_rx) = pair(&t);
        let a = Arc::new(a);
        let sent = watched(&a, false);
        // As the server and the client do: the clipboard's changes go
        // through a gate, then to `route`.
        let gate = crate::Gate::new();
        let routed = a.clone();
        gate.watch(Box::new(move |f| {
            routed.route(f);
        }));
        let copied = vec![(MIME_FILES.to_owned(), uri_list(&[src.join("big.bin")]))];
        let copy = || {
            let g = gate.begin_read();
            gate.deliver(g, copied.clone())
        };
        assert_eq!(copy(), crate::Delivery::Sent);
        let first = receiving_other_than(&b, None);
        // Taken again while it goes (a clipboard manager): not sent twice.
        assert_eq!(copy(), crate::Delivery::Echo);
        b.cancel_copy(first);
        assert_eq!(
            end_of(&sent, first),
            Finished::SendFailed {
                id: first,
                why: WHY_REFUSED.into()
            }
        );
        // The peer holds none of it: copying the same files again sends them.
        assert_eq!(copy(), crate::Delivery::Sent);
        let second = receiving_other_than(&b, Some(first));
        b.cancel_copy(second);
        assert_eq!(
            end_of(&sent, second),
            Finished::SendFailed {
                id: second,
                why: WHY_REFUSED.into()
            }
        );

        // Called off here, by the user's word: also sent again.
        assert_eq!(copy(), crate::Delivery::Sent);
        let third = receiving_other_than(&b, Some(second));
        a.cancel_sending(third);
        assert!(matches!(
            end_of(&sent, third),
            Finished::SendFailed { why, .. } if why == WHY_CALLED_OFF
        ));
        assert_eq!(copy(), crate::Delivery::Sent);
        let fourth = receiving_other_than(&b, Some(third));
        assert_eq!(end_of(&sent, fourth), Finished::Sent { id: fourth });
        // Whole on the other side now: taken again, it is not sent again.
        assert_eq!(copy(), crate::Delivery::Echo);
    }

    #[test]
    fn a_late_refusal_of_a_copy_called_off_here_leaves_the_one_coming_in() {
        let t = TempDir::new("late-refusal");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![6u8; 64 << 20]).unwrap();
        let (a, _a_rx, b, _b_rx) = pair(&t);
        let a_ends = watched(&a, false);
        let a_says = a.notices();
        let x = a.send(vec![src.join("big.bin")]).unwrap();
        receiving_other_than(&b, None);
        a.cancel_sending(x);
        assert!(matches!(end_of(&a_ends, x), Finished::SendFailed { .. }));
        // The other way meanwhile.
        let y = b.send(vec![src.join("big.bin")]).unwrap();
        assert_eq!(receiving_other_than(&a, None), y);
        // The peer's clipboard changed before it heard `x` was called off:
        // its refusal of `x` comes after.
        b.shared.refuse(x);
        let end = loop {
            match a_ends.recv_timeout(Duration::from_secs(20)).unwrap() {
                e @ (Finished::Received { id, .. } | Finished::ReceiveFailed { id, .. })
                    if id == y =>
                {
                    break e;
                }
                _ => continue,
            }
        };
        assert!(matches!(end, Finished::Received { .. }), "{end:?}");
        assert!(
            a_says
                .try_iter()
                .all(|n| !matches!(n, Notice::NotReceived { .. } | Notice::NotSent { .. })),
            "nothing to tell"
        );
    }

    #[test]
    fn a_newer_clipboard_change_leaves_a_drag_being_sent() {
        let t = TempDir::new("drag-send");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![1u8; 64 << 20]).unwrap();
        let wait = Duration::from_secs(20);
        let text = || vec![(crate::MIME_TEXT.to_owned(), b"newer".to_vec())];
        // How copy `id` ends once the far end reads again.
        let ends = |f: &Files, far: TcpStream, sent: &mpsc::Receiver<Finished>, id: u64| {
            let drain = thread::spawn(move || {
                use std::io::Read;
                let mut b = vec![0u8; 1 << 16];
                while matches!((&far).read(&mut b), Ok(n) if n > 0) {}
            });
            let end = loop {
                match sent.recv_timeout(wait).unwrap() {
                    e @ (Finished::Sent { id: i } | Finished::SendFailed { id: i, .. })
                        if i == id =>
                    {
                        break e;
                    }
                    _ => continue,
                }
            };
            f.detach();
            drain.join().unwrap();
            end
        };
        for case in [
            "clipboard",
            "drag",
            "drag-cancel",
            "drag-refused",
            "drag-closed",
        ] {
            let f = Files::new(t.path().join(format!("in-{case}")), Box::new(|_| {}));
            let sent = watched(&f, false);
            // Nobody reads the far end yet, so the copy fills the socket and
            // stays the one being sent.
            let (conn, far) = channel();
            f.attach(conn.0, conn.1).unwrap();
            let id = if case == "clipboard" {
                f.send(vec![src.join("big.bin")]).unwrap()
            } else {
                let id = copy_id();
                assert!(f.send_as(id, vec![src.join("big.bin")]));
                id
            };
            let started = Instant::now();
            while lock(&f.shared.out).active != Some(id) {
                assert!(started.elapsed() < wait, "{case}: the copy never started");
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(f.route(text()), Some(text()), "{case}");
            match case {
                "drag-cancel" => f.cancel_sending(id),
                "drag-refused" => assert!(f.shared.refused_by_peer(id)),
                "drag-closed" => {
                    f.detach();
                    let end = sent.recv_timeout(wait).unwrap();
                    assert!(
                        matches!(end, Finished::SendFailed { id: i, .. } if i == id),
                        "{case}: {end:?}"
                    );
                    continue;
                }
                _ => {}
            }
            let end = ends(&f, far, &sent, id);
            if case == "drag" {
                assert_eq!(end, Finished::Sent { id }, "{case}");
            } else {
                assert!(
                    matches!(end, Finished::SendFailed { id: i, .. } if i == id),
                    "{case}: {end:?}"
                );
            }
        }
    }

    #[test]
    fn a_copy_still_queued_when_the_channel_goes_is_heard_as_failed() {
        let t = TempDir::new("queued");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![1u8; 64 << 20]).unwrap();
        fs::write(src.join("small.txt"), b"small").unwrap();
        let wait = Duration::from_secs(10);
        for replace in [true, false] {
            let f = Files::new(t.path().join("in"), Box::new(|_| {}));
            let sent = watched(&f, false);
            // Nobody reads the far end, so the big copy fills the socket and
            // the writer blocks in it.
            let (conn, _far) = channel();
            f.attach(conn.0, conn.1).unwrap();
            let big = f.send(vec![src.join("big.bin")]).unwrap();
            let started = Instant::now();
            while lock(&f.shared.out).active != Some(big) {
                assert!(started.elapsed() < wait, "the big copy never started");
                thread::sleep(Duration::from_millis(5));
            }
            thread::sleep(Duration::from_millis(300));
            let small = f.send(vec![src.join("small.txt")]).unwrap();
            assert!(
                matches!(lock(&f.shared.out).job, Some(Job::Send { id, .. }) if id == small),
                "the small copy waits behind the big one"
            );
            if replace {
                let (other, _other_far) = channel();
                f.attach(other.0, other.1).unwrap();
            } else {
                f.detach();
            }
            let mut heard = Vec::new();
            while let Ok(e) = sent.recv_timeout(Duration::from_secs(2)) {
                heard.push(e);
            }
            for id in [big, small] {
                assert!(
                    heard
                        .iter()
                        .any(|e| matches!(e, Finished::SendFailed { id: i, .. } if *i == id)),
                    "replace {replace}: copy {id:x} not heard as failed in {heard:?}"
                );
            }
        }
    }

    #[test]
    fn only_old_copy_folders_are_cleaned() {
        let t = TempDir::new("stale");
        let root = t.path();
        fs::create_dir_all(root.join(dir_name(1)).join("x")).unwrap();
        fs::create_dir_all(root.join("keep-me")).unwrap();
        fs::write(root.join("0123456789abcdef"), b"a file").unwrap();
        clean_stale(root, Duration::from_secs(3600));
        assert!(root.join(dir_name(1)).exists(), "new folders stay");
        thread::sleep(Duration::from_millis(20));
        clean_stale(root, Duration::from_millis(1));
        assert!(!root.join(dir_name(1)).exists());
        assert!(root.join("keep-me").exists());
        assert!(root.join("0123456789abcdef").exists());
    }

    #[test]
    fn file_lists_are_found_and_stripped() {
        let f = vec![
            (crate::MIME_TEXT.to_owned(), b"t".to_vec()),
            ("TEXT/URI-LIST".to_owned(), b"file:///x\r\n".to_vec()),
        ];
        #[cfg(unix)]
        assert_eq!(files_of(&f), Some(vec![PathBuf::from("/x")]));
        assert_eq!(
            without_files(f),
            vec![(crate::MIME_TEXT.to_owned(), b"t".to_vec())]
        );
        assert_eq!(
            files_of(&[(MIME_FILES.to_owned(), b"https://e.com/".to_vec())]),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_incoming_folder_follows_xdg() {
        // Read only: the variables are not changed, as tests run in parallel.
        let got = incoming_root();
        match std::env::var_os("XDG_CACHE_HOME").filter(|p| Path::new(p).is_absolute()) {
            Some(c) => assert_eq!(got, Some(PathBuf::from(c).join("floe/incoming"))),
            None => {
                if let Some(h) = std::env::var_os("HOME") {
                    assert_eq!(got, Some(PathBuf::from(h).join(".cache/floe/incoming")));
                }
            }
        }
    }

    impl Files {
        /// Takes `free` bytes free (or what `free` returns) and `limit` as
        /// `max_copy_size` in place of the system's.
        fn set_room(&self, free: FreeSpace, limit: Option<u64>) {
            *lock(&self.shared.room) = Some((free, limit));
        }

        /// The notices of this `Files` from now on.
        fn notices(&self) -> mpsc::Receiver<Notice> {
            let (tx, rx) = mpsc::channel();
            let tx = Mutex::new(tx);
            *lock(&self.shared.reporter) = Some(Arc::new(move |n: &Notice| {
                let _ = lock(&tx).send(n.clone());
            }));
            rx
        }
    }

    fn fixed(free: u64) -> FreeSpace {
        Arc::new(move |_: &Path| Ok(free))
    }

    /// The next notice that is not progress.
    fn next_notice(rx: &mpsc::Receiver<Notice>) -> Notice {
        loop {
            match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                Notice::Receiving { .. } => continue,
                n => return n,
            }
        }
    }

    /// Fails on any notice but progress in `rx` now or within 200 ms: a
    /// sender whose copy the receiver stopped says nothing.
    fn quiet(rx: &mpsc::Receiver<Notice>) {
        let until = Instant::now() + Duration::from_millis(200);
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(Notice::Receiving { .. }) => continue,
                Ok(n) => panic!("told {n:?}"),
                Err(_) => return,
            }
        }
    }

    /// Everything in `dir`, by name; nothing when it is not there.
    fn listing(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    #[test]
    fn a_copy_without_room_is_refused_and_both_sides_are_told() {
        let t = TempDir::new("noroom");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.bin"), vec![5u8; 300_000]).unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        let (a_says, b_says) = (a.notices(), b.notices());
        let sent = watched(&a, false);
        // 2 GiB free: 300 kB and the 1 GiB margin fit, more does not.
        let free = 2u64 << 30;
        b.set_room(fixed(free), None);
        let ok = a.send(vec![src.join("a.bin")]).unwrap();
        assert_eq!(
            sent.recv_timeout(Duration::from_secs(10)).unwrap(),
            Finished::Sent { id: ok }
        );
        assert!(files_of(&b_rx.recv_timeout(Duration::from_secs(10)).unwrap()).is_some());
        assert!(matches!(
            next_notice(&b_says),
            Notice::Received { id, items: 1, total: 300_000, dropped: false, pasted: false } if id == ok
        ));

        b.set_room(fixed(1 << 30), None);
        let id = a.send(vec![src.join("a.bin")]).unwrap();
        let want = Reason::NoSpace {
            needs: 300_000 + (1 << 30),
            free: 1 << 30,
        };
        let got = next_notice(&b_says);
        println!(
            "receiver: {got:?} = {}",
            match &got {
                Notice::NotReceived { why, .. } => why.to_string(),
                _ => String::new(),
            }
        );
        assert_eq!(got, Notice::NotReceived { id, why: want });
        // The sender stops; only the receiver tells its user, who can make
        // room. A copy this small may be out whole before the refusal is
        // back.
        loop {
            match sent.recv_timeout(Duration::from_secs(10)).unwrap() {
                Finished::SendFailed { id: i, why } if i == id => {
                    assert_eq!(why, WHY_REFUSED);
                    break;
                }
                Finished::Sent { id: i } if i == id => break,
                _ => {}
            }
        }
        assert!(!b.dir_of(id).exists(), "nothing written");
        assert!(b_rx.recv_timeout(Duration::from_millis(200)).is_err());
        quiet(&a_says);

        // Over max_copy_size, with room enough.
        b.set_room(fixed(u64::MAX), Some(100_000));
        let id = a.send(vec![src.join("a.bin")]).unwrap();
        let got = next_notice(&b_says);
        println!("receiver: {got:?}");
        assert_eq!(
            got,
            Notice::NotReceived {
                id,
                why: Reason::OverLimit {
                    size: 300_000,
                    limit: 100_000
                }
            }
        );
        quiet(&a_says);
        // Nothing of either refused copy is left, marks included.
        assert_eq!(
            listing(&t.path().join("b-in")),
            Vec::<String>::new(),
            "the received one went with the next offer"
        );
    }

    #[test]
    fn a_copy_stops_when_the_volume_fills_up_while_it_is_written() {
        let t = TempDir::new("fills");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![7u8; 16 << 20]).unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        let (a_says, b_says) = (a.notices(), b.notices());
        // Room at the offer; another program takes it all right after.
        let calls = Arc::new(AtomicU64::new(0));
        let c = calls.clone();
        b.set_room(
            Arc::new(move |_: &Path| {
                Ok(if c.fetch_add(1, Ordering::SeqCst) == 0 {
                    100 << 30
                } else {
                    0
                })
            }),
            None,
        );
        let id = a.send(vec![src.join("big.bin")]).unwrap();
        let got = next_notice(&b_says);
        println!("receiver: {got:?}");
        assert!(
            matches!(&got, Notice::NotReceived { id: i, why: Reason::NoSpace { free: 0, .. } } if *i == id),
            "{got:?}"
        );
        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "looked at again while writing"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !listing(&t.path().join("b-in")).is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            listing(&t.path().join("b-in")),
            Vec::<String>::new(),
            "partial copy removed"
        );
        assert!(b_rx.recv_timeout(Duration::from_millis(200)).is_err());
        quiet(&a_says);
    }

    /// A `Files` receiving from a sender driven by hand, which may send
    /// anything: the receiver, its notices, and the sender's end.
    fn hostile(t: &TempDir) -> (Files, mpsc::Receiver<Notice>, Conn) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let socket = s.try_clone().unwrap();
            (Conn::server_for(s, "pw", Channel::Files).unwrap(), socket)
        });
        let sender =
            Conn::client_for(TcpStream::connect(addr).unwrap(), "pw", Channel::Files).unwrap();
        let (conn, socket) = server.join().unwrap();
        let f = Files::new(t.path().join("in"), Box::new(|_| panic!("delivered")));
        let says = f.notices();
        f.set_room(fixed(u64::MAX), None);
        f.attach(conn, socket).unwrap();
        (f, says, sender)
    }

    fn chunk(id: u64, index: u32, offset: u64, data: &[u8]) -> Msg {
        Msg::FileChunk {
            transfer_id: id,
            index,
            offset,
            data: data.to_vec(),
        }
    }

    #[test]
    fn a_sender_that_breaks_its_offer_gets_its_copy_dropped_and_removed() {
        let t = TempDir::new("hostile");
        let (f, says, mut sender) = hostile(&t);
        let offer = |id: u64| Msg::FileOffer {
            transfer_id: id,
            files: vec![
                ("a.txt".into(), 10),
                ("d/".into(), 0),
                ("d/b.txt".into(), 4),
            ],
        };
        let cases: [(&str, Vec<Msg>); 5] = [
            (
                "past the declared size",
                vec![chunk(1, 0, 0, b"0123456789"), chunk(1, 0, 10, b"x")],
            ),
            ("one chunk past the size", vec![chunk(2, 0, 0, &[0u8; 11])]),
            (
                "an unknown file",
                vec![chunk(3, 0, 0, b"0123456789"), chunk(3, 7, 0, b"x")],
            ),
            (
                "a folder written to",
                vec![chunk(4, 0, 0, b"0123456789"), chunk(4, 1, 0, b"x")],
            ),
            (
                "more entries than declared",
                // Its offset is where the last file ended, as if it went on.
                vec![
                    chunk(5, 0, 0, b"0123456789"),
                    chunk(5, 2, 0, b"abcd"),
                    chunk(5, 3, 4, b"more"),
                ],
            ),
        ];
        for (n, (what, msgs)) in cases.into_iter().enumerate() {
            let id = n as u64 + 1;
            sender.send(&offer(id)).unwrap();
            for m in &msgs {
                sender.send(m).unwrap();
            }
            let got = next_notice(&says);
            println!("{what}: {got:?}");
            assert!(
                matches!(&got, Notice::NotReceived { id: i, why: Reason::Other(_) } if *i == id),
                "{what}: {got:?}"
            );
            // The sender is told to stop.
            sender
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            assert_eq!(
                sender.recv().unwrap(),
                Msg::FileOffer {
                    transfer_id: id,
                    files: Vec::new()
                },
                "{what}"
            );
            assert_eq!(
                listing(&t.path().join("in")),
                Vec::<String>::new(),
                "{what}: removed"
            );
        }
        // More bytes after the refusal are not written anywhere.
        sender.send(&chunk(5, 3, 0, b"late")).unwrap();
        sender
            .send(&Msg::FileDone {
                transfer_id: 5,
                sha256: [0; 32],
            })
            .unwrap();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(listing(&t.path().join("in")), Vec::<String>::new());
        drop(f);
    }

    #[test]
    fn offers_one_after_another_never_pile_up_on_disk() {
        let t = TempDir::new("pileup");
        let (f, says, mut sender) = hostile(&t);
        let inbox = t.path().join("in");
        for id in 1..=20u64 {
            sender
                .send(&Msg::FileOffer {
                    transfer_id: id,
                    files: vec![("f".into(), 1 << 20)],
                })
                .unwrap();
            sender.send(&chunk(id, 0, 0, &[1u8; 1000])).unwrap();
            loop {
                if let Notice::Receiving { id: i, .. } =
                    says.recv_timeout(Duration::from_secs(5)).unwrap()
                    && i == id
                {
                    break;
                }
            }
        }
        // Each offer replaced the unfinished one before it: one folder and
        // its mark.
        sender.send(&Msg::Ping { t_us: 0 }).unwrap();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(
            listing(&inbox),
            vec![dir_name(20), format!("{}.part", dir_name(20))]
        );
        // The channel going removes the unfinished copy.
        drop(sender);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !listing(&inbox).is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(listing(&inbox), Vec::<String>::new());
        assert!(matches!(
            next_notice(&says),
            Notice::NotReceived {
                id: 20,
                why: Reason::ConnectionLost
            }
        ));
        drop(f);
    }

    /// Sets the last change of `paths` to `ago` before now.
    fn changed_ago(ago: Duration, paths: &[PathBuf]) {
        let t = SystemTime::now() - ago;
        for p in paths {
            fs::File::open(p).unwrap().set_modified(t).unwrap();
        }
    }

    /// `<root>/<id>` with a file `sub/f` in it and its `.part` mark, all
    /// changed now: the folder, `sub`, `sub/f` and the mark.
    fn unfinished(root: &Path, id: u64) -> [PathBuf; 4] {
        let dir = root.join(dir_name(id));
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("f"), b"half").unwrap();
        let mark = transfer::part_mark(&dir);
        fs::write(&mark, b"").unwrap();
        [
            dir.clone(),
            dir.join("sub"),
            dir.join("sub").join("f"),
            mark,
        ]
    }

    #[test]
    fn copies_never_completed_and_left_alone_are_cleaned_at_start() {
        let t = TempDir::new("unfinished");
        let root = t.path();
        let old = UNFINISHED_AFTER + Duration::from_secs(600);
        // A copy the program stopped in the middle of, and a finished one.
        changed_ago(old, &unfinished(root, 1));
        fs::create_dir_all(root.join(dir_name(2))).unwrap();
        // A mark whose folder is gone, and a file named like one but not ours.
        let gone = root.join(format!("{}.part", dir_name(3)));
        fs::write(&gone, b"").unwrap();
        changed_ago(old, &[gone]);
        fs::write(root.join("notours.part"), b"").unwrap();
        changed_ago(old, &[root.join("notours.part")]);
        clean_stale(root, Duration::from_secs(3600));
        assert_eq!(listing(root), vec![dir_name(2), "notours.part".to_string()]);
    }

    #[test]
    fn copies_never_completed_that_still_change_stay() {
        let t = TempDir::new("coming");
        let root = t.path();
        let old = UNFINISHED_AFTER + Duration::from_secs(600);
        let recent = UNFINISHED_AFTER - Duration::from_secs(600);
        // Coming in now, into another program.
        unfinished(root, 4);
        // A file deep in it written to of late.
        let [dir, sub, file, mark] = unfinished(root, 5);
        changed_ago(old, &[dir, sub, mark]);
        changed_ago(recent, &[file]);
        // Nothing changed for long: the program receiving it is gone.
        changed_ago(old, &unfinished(root, 6));
        // Only the mark is new: the copy is starting again.
        let [dir, sub, file, mark] = unfinished(root, 7);
        changed_ago(old, &[dir, sub, file]);
        changed_ago(recent, &[mark]);
        // A missing mark tells no copy is coming in, whatever the age.
        let done = root.join(dir_name(8));
        fs::create_dir_all(&done).unwrap();
        clean_stale(root, Duration::from_secs(3600));
        let mut want = Vec::new();
        for id in [4, 5, 7] {
            want.push(dir_name(id));
            want.push(format!("{}.part", dir_name(id)));
        }
        want.push(dir_name(8));
        assert_eq!(listing(root), want);
    }

    /// `bytes` read from `from` and written to `to` until either closes; the
    /// first read after `armed` is set is changed by `change`.
    fn relay(
        mut from: TcpStream,
        mut to: TcpStream,
        armed: Arc<AtomicBool>,
        change: fn(&mut Vec<u8>),
    ) -> JoinHandle<()> {
        use std::io::{Read, Write};
        thread::spawn(move || {
            let mut buf = vec![0u8; 1 << 16];
            let mut done = false;
            loop {
                let n = match from.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let mut bytes = buf[..n].to_vec();
                if !done && armed.load(Ordering::SeqCst) {
                    change(&mut bytes);
                    done = true;
                }
                if to.write_all(&bytes).is_err() {
                    break;
                }
            }
            let _ = to.shutdown(Shutdown::Write);
        })
    }

    /// A file channel through a relay the test can arm to change what the
    /// sender sends, once the handshake is over.
    fn through_a_relay(
        t: &TempDir,
        change: fn(&mut Vec<u8>),
    ) -> (
        Files,
        mpsc::Receiver<Notice>,
        Conn,
        Arc<AtomicBool>,
        TcpStream,
    ) {
        let server_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_addr = server_listener.local_addr().unwrap();
        let relay_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay_addr = relay_listener.local_addr().unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let a = armed.clone();
        thread::spawn(move || {
            let (c, _) = relay_listener.accept().unwrap();
            let s = TcpStream::connect(server_addr).unwrap();
            relay(c.try_clone().unwrap(), s.try_clone().unwrap(), a, change);
            relay(s, c, Arc::new(AtomicBool::new(false)), |_| {});
        });
        let server = thread::spawn(move || {
            let (s, _) = server_listener.accept().unwrap();
            let socket = s.try_clone().unwrap();
            (Conn::server_for(s, "pw", Channel::Files).unwrap(), socket)
        });
        let stream = TcpStream::connect(relay_addr).unwrap();
        let far = stream.try_clone().unwrap();
        let sender = Conn::client_for(stream, "pw", Channel::Files).unwrap();
        // The receiver has the whole handshake once it returns: nothing of
        // it is left in the relay to change.
        let (conn, socket) = server.join().unwrap();
        let f = Files::new(t.path().join("in"), Box::new(|_| panic!("delivered")));
        let says = f.notices();
        f.set_room(fixed(u64::MAX), None);
        f.attach(conn, socket).unwrap();
        (f, says, sender, armed, far)
    }

    #[test]
    fn a_frame_changed_or_slipped_in_on_the_way_closes_the_channel_and_writes_nothing() {
        type Change = fn(&mut Vec<u8>);
        // A bit flipped in the sealed offer; a frame of the right shape
        // made up by someone without the key, put in front of it.
        let flip: Change = |b| b[10] ^= 1;
        let forge: Change = |b| {
            let mut fake = 64u32.to_be_bytes().to_vec();
            fake.extend((0..64u8).map(|i| i.wrapping_mul(37)));
            b.splice(0..0, fake);
        };
        for (what, change) in [("changed", flip), ("slipped in", forge)] {
            let t = TempDir::new("mitm");
            let (f, says, mut sender, armed, far) = through_a_relay(&t, change);
            armed.store(true, Ordering::SeqCst);
            sender
                .send(&Msg::FileOffer {
                    transfer_id: 9,
                    files: vec![("evil.sh".into(), 5)],
                })
                .unwrap();
            // Whatever comes after is not read either.
            let _ = sender.send(&chunk(9, 0, 0, b"rm -r"));
            let _ = sender.send(&Msg::FileDone {
                transfer_id: 9,
                sha256: [0; 32],
            });
            assert!(
                !still_open(&far, Duration::from_secs(5)),
                "{what}: the channel is closed"
            );
            assert_eq!(
                listing(&t.path().join("in")),
                Vec::<String>::new(),
                "{what}: nothing on disk"
            );
            assert!(
                says.recv_timeout(Duration::from_millis(200)).is_err(),
                "{what}: no copy was ever taken"
            );
            println!(
                "{what}: channel closed, {} has nothing",
                t.path().join("in").display()
            );
            drop(f);
        }
    }

    #[test]
    #[ignore = "writes over 4 GiB to the temp folder; run with --ignored"]
    fn a_copy_past_4_gib_arrives_whole_and_checked() {
        use std::io::{Seek, SeekFrom, Write};
        let t = TempDir::new("past4g");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let size = (4u64 << 30) + (1 << 20) + 7;
        let mut f = fs::File::create(src.join("big.bin")).unwrap();
        f.set_len(size).unwrap();
        f.seek(SeekFrom::Start(size - 5)).unwrap();
        f.write_all(b"tail!").unwrap();
        drop(f);
        let (a, _a_rx, b, b_rx) = pair(&t);
        let says = b.notices();
        let started = Instant::now();
        a.send(vec![src.join("big.bin")]).unwrap();
        let got = files_of(&b_rx.recv_timeout(Duration::from_secs(900)).unwrap()).unwrap();
        let mut last = None;
        while let Ok(n) = says.try_recv() {
            last = Some(n);
        }
        let meta = fs::metadata(&got[0]).unwrap();
        assert_eq!(meta.len(), size);
        let mut f = fs::File::open(&got[0]).unwrap();
        f.seek(SeekFrom::Start(size - 5)).unwrap();
        let mut tail = [0u8; 5];
        std::io::Read::read_exact(&mut f, &mut tail).unwrap();
        assert_eq!(&tail, b"tail!");
        println!(
            "received {} ({size} bytes) in {:.1} s, SHA-256 checked; last notice {last:?}",
            notice::size_text(size),
            started.elapsed().as_secs_f64()
        );
        assert!(matches!(last, Some(Notice::Received { total, .. }) if total == size));
    }

    /// A clipboard that takes copies before they are in, keeping what it is
    /// asked.
    #[derive(Default)]
    struct FakePaste {
        offered: Mutex<Vec<Arc<Feed>>>,
        withdrawn: Mutex<Vec<u64>>,
    }

    impl Paste for FakePaste {
        fn offer(&self, feed: Arc<Feed>) -> Answer {
            lock(&self.offered).push(feed);
            Answer::given(Ok(()))
        }

        fn withdraw(&self, id: u64) {
            lock(&self.withdrawn).push(id);
        }
    }

    /// The parts of [`pasting`].
    struct Pasted {
        f: Files,
        paste: Arc<FakePaste>,
        /// The copy the watcher says is a drag's.
        drag: Arc<Mutex<Option<u64>>>,
        delivered: mpsc::Receiver<Formats>,
        says: mpsc::Receiver<Notice>,
        sender: Conn,
    }

    impl Pasted {
        fn offer(&mut self, id: u64, size: u64) {
            self.sender
                .send(&Msg::FileOffer {
                    transfer_id: id,
                    files: vec![("a.bin".into(), size)],
                })
                .unwrap();
        }

        /// Sends `data` of file 0 of copy `id` from `offset`, in chunks.
        fn part(&mut self, id: u64, offset: u64, data: &[u8]) {
            for (i, c) in data.chunks(50_000).enumerate() {
                let at = offset + i as u64 * 50_000;
                self.sender.send(&chunk(id, 0, at, c)).unwrap();
            }
        }

        fn receiving(&self) -> Option<u64> {
            lock(&self.f.shared.incoming).receiving
        }

        /// Waits until copy `id` is coming in and the clipboard heard of it.
        fn wait_coming(&mut self, id: u64) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.receiving() != Some(id) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(self.receiving(), Some(id));
            // Past the watcher and the clipboard: the next message.
            self.sender.send(&Msg::Ping { t_us: 0 }).unwrap();
            thread::sleep(Duration::from_millis(100));
        }

        fn feed(&self, id: u64) -> Arc<Feed> {
            lock(&self.paste.offered)
                .iter()
                .find(|f| f.id() == id)
                .cloned()
                .unwrap()
        }
    }

    /// A `Files` putting copies on a fake clipboard as they start, receiving
    /// from a sender driven by hand.
    fn pasting(t: &TempDir) -> Pasted {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let socket = s.try_clone().unwrap();
            (Conn::server_for(s, "pw", Channel::Files).unwrap(), socket)
        });
        let sender =
            Conn::client_for(TcpStream::connect(addr).unwrap(), "pw", Channel::Files).unwrap();
        let (conn, socket) = server.join().unwrap();
        let (tx, delivered) = mpsc::channel();
        let tx = Mutex::new(tx);
        let f = Files::new(
            t.path().join("in"),
            Box::new(move |formats| {
                let _ = lock(&tx).send(formats);
            }),
        );
        let says = f.notices();
        f.set_room(fixed(u64::MAX), None);
        let paste = Arc::new(FakePaste::default());
        f.paste_to(Some(paste.clone()));
        let drag = Arc::new(Mutex::new(None));
        let d = drag.clone();
        f.watch(Box::new(move |e| match e {
            Finished::Receiving { id, .. } | Finished::Received { id, .. } => {
                *lock(&d) == Some(*id)
            }
            _ => false,
        }));
        f.attach(conn, socket).unwrap();
        Pasted {
            f,
            paste,
            drag,
            delivered,
            says,
            sender,
        }
    }

    fn done(id: u64, data: &[u8]) -> Msg {
        Msg::FileDone {
            transfer_id: id,
            sha256: sha(data).try_into().unwrap(),
        }
    }

    #[test]
    fn a_copy_goes_on_the_clipboard_as_it_starts_and_is_read_whole_once_checked() {
        let t = TempDir::new("paste-now");
        let mut p = pasting(&t);
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        p.offer(1, body.len() as u64);
        p.part(1, 0, &body[..100_000]);
        p.wait_coming(1);
        let feed = p.feed(1);
        assert_eq!(feed.dir(), p.f.dir_of(1));
        let reader = {
            let mut r = feed.reader(0).unwrap();
            thread::spawn(move || {
                let mut got = Vec::new();
                std::io::Read::read_to_end(&mut r, &mut got).map(|_| got)
            })
        };
        thread::sleep(Duration::from_millis(100));
        assert_eq!(feed.state(), stream::State::Coming);
        p.part(1, 100_000, &body[100_000..]);
        p.sender.send(&done(1, &body)).unwrap();
        assert!(reader.join().unwrap().unwrap() == body, "read whole");
        assert_eq!(feed.state(), stream::State::Done);
        assert!(matches!(
            next_notice(&p.says),
            Notice::Received {
                id: 1,
                dropped: false,
                pasted: true,
                ..
            }
        ));
        assert!(
            p.delivered
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "on the clipboard already: its paths do not go there"
        );
        assert!(lock(&p.paste.withdrawn).is_empty(), "it stays");

        // One whose SHA-256 does not match: its readers fail, and it goes off.
        p.offer(2, 10);
        p.sender.send(&chunk(2, 0, 0, &[7u8; 10])).unwrap();
        p.wait_coming(2);
        let feed = p.feed(2);
        let mut r = feed.reader(0).unwrap();
        p.sender.send(&done(2, b"something else")).unwrap();
        let mut got = Vec::new();
        assert!(std::io::Read::read_to_end(&mut r, &mut got).is_err());
        assert!(got.is_empty(), "nothing of an unchecked end");
        assert!(matches!(feed.state(), stream::State::Failed(_)));
        assert!(matches!(
            next_notice(&p.says),
            Notice::NotReceived { id: 2, .. }
        ));
        assert_eq!(*lock(&p.paste.withdrawn), [2]);
    }

    #[test]
    fn a_copy_whose_paste_is_cancelled_is_called_off_and_taken_off() {
        let t = TempDir::new("paste-given-up");
        let mut p = pasting(&t);
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        p.offer(1, body.len() as u64);
        p.part(1, 0, &body[..100_000]);
        p.wait_coming(1);
        let feed = p.feed(1);
        let r = feed.reader(0).unwrap();
        assert!(feed.reading());
        // The paste stops before the end: the next part told calls it off.
        feed.give_up();
        drop(r);
        thread::sleep(PROGRESS_EVERY);
        p.part(1, 100_000, &body[100_000..200_000]);
        assert_eq!(
            next_notice(&p.says),
            Notice::NotReceived {
                id: 1,
                why: Reason::CalledOff
            }
        );
        assert_eq!(p.receiving(), None);
        assert!(matches!(feed.state(), stream::State::Failed(_)));
        assert_eq!(*lock(&p.paste.withdrawn), [1]);

        // One read to its end is not called off: it says it was pasted.
        p.offer(2, 4);
        p.wait_coming(2);
        let mut r = p.feed(2).reader(0).unwrap();
        p.sender.send(&chunk(2, 0, 0, b"abcd")).unwrap();
        p.sender.send(&done(2, b"abcd")).unwrap();
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut r, &mut got).unwrap();
        p.feed(2).give_up();
        assert!(matches!(
            next_notice(&p.says),
            Notice::Received {
                id: 2,
                pasted: true,
                ..
            }
        ));
        assert_eq!(*lock(&p.paste.withdrawn), [1], "it stays");
    }

    #[test]
    fn a_newer_clipboard_change_calls_off_only_a_clipboard_copy_nobody_reads() {
        let t = TempDir::new("paste-cancel");
        let mut p = pasting(&t);

        // On the clipboard, nobody reads it: called off and taken off.
        p.offer(1, 100);
        p.wait_coming(1);
        p.f.cancel_incoming();
        assert!(matches!(
            next_notice(&p.says),
            Notice::NotReceived {
                id: 1,
                why: Reason::CalledOff
            }
        ));
        assert!(matches!(p.feed(1).state(), stream::State::Failed(_)));
        assert_eq!(*lock(&p.paste.withdrawn), [1]);

        // A paste reads it: it comes in whole.
        p.offer(2, 4);
        p.wait_coming(2);
        let mut r = p.feed(2).reader(0).unwrap();
        p.f.cancel_incoming();
        assert_eq!(p.receiving(), Some(2), "goes on");
        p.sender.send(&chunk(2, 0, 0, b"abcd")).unwrap();
        p.sender.send(&done(2, b"abcd")).unwrap();
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut r, &mut got).unwrap();
        assert_eq!(got, b"abcd");
        assert!(matches!(
            next_notice(&p.says),
            Notice::Received { id: 2, .. }
        ));

        // A drag's: never on the clipboard, and a newer change leaves it.
        *lock(&p.drag) = Some(3);
        p.offer(3, 100);
        p.wait_coming(3);
        assert_eq!(lock(&p.paste.offered).len(), 2, "not offered");
        p.f.cancel_incoming();
        assert_eq!(p.receiving(), Some(3), "goes on");
        // Only the copy named is called off by id.
        p.f.cancel_copy(4);
        assert_eq!(p.receiving(), Some(3));
        p.f.cancel_copy(3);
        assert!(matches!(
            next_notice(&p.says),
            Notice::NotReceived {
                id: 3,
                why: Reason::CalledOff
            }
        ));
        assert_eq!(p.receiving(), None);
        assert_eq!(*lock(&p.paste.withdrawn), [1], "nothing more taken off");
    }

    #[test]
    fn a_copy_is_called_off_by_id_in_whichever_files_receives_it() {
        let t = TempDir::new("cancel-anywhere");
        let mut a = pasting(&t);
        let u = TempDir::new("cancel-anywhere-b");
        let mut b = pasting(&u);
        // Ids no other test receives: the call reaches every Files.
        let (x, y) = (0x6e33_0000_0000_0001, 0x6e33_0000_0000_0002);
        a.offer(x, 100);
        a.wait_coming(x);
        b.offer(y, 100);
        b.wait_coming(y);
        cancel_copy(0x6e33_0000_0000_0003);
        assert_eq!((a.receiving(), b.receiving()), (Some(x), Some(y)));
        cancel_copy(y);
        assert!(matches!(
            next_notice(&b.says),
            Notice::NotReceived {
                id,
                why: Reason::CalledOff
            } if id == y
        ));
        assert_eq!((a.receiving(), b.receiving()), (Some(x), None));
        // A dropped Files is not reached any more, and nothing fails.
        drop(b);
        cancel_copy(x);
        assert_eq!(a.receiving(), None);
    }

    #[test]
    fn a_copy_called_off_as_it_starts_does_not_stay_on_the_clipboard() {
        let t = TempDir::new("paste-cancel-start");
        let mut p = pasting(&t);
        // The watcher hears copy 1 start and holds the read thread there,
        // before the copy is offered to the clipboard.
        let (heard_tx, heard_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let hold = Mutex::new(Some((heard_tx, go_rx)));
        p.f.watch(Box::new(move |e| {
            if let Finished::Receiving { id: 1, got: 0, .. } = e
                && let Some((heard, go)) = lock(&hold).take()
            {
                let _ = heard.send(());
                let _ = go.recv();
            }
            false
        }));
        p.offer(1, 100);
        heard_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        p.f.cancel_incoming();
        assert!(matches!(
            next_notice(&p.says),
            Notice::NotReceived {
                id: 1,
                why: Reason::CalledOff
            }
        ));
        go_tx.send(()).unwrap();
        // Past the clipboard: the next message.
        p.sender.send(&Msg::Ping { t_us: 0 }).unwrap();
        thread::sleep(Duration::from_millis(200));
        let offered = lock(&p.paste.offered).iter().any(|f| f.id() == 1);
        let withdrawn = lock(&p.paste.withdrawn).contains(&1);
        assert!(
            !offered || withdrawn,
            "a copy called off stays on the clipboard"
        );
        assert!(!lock(&p.f.shared.pasting).read(1));
        assert!(
            !lock(&p.f.shared.pasting).failed(1, "x"),
            "not held as on the clipboard"
        );
    }

    #[test]
    fn a_drag_copy_is_left_by_a_newer_change_without_a_clipboard_that_pastes() {
        let t = TempDir::new("drag-cancel");
        let mut p = pasting(&t);
        p.f.paste_to(None);
        *lock(&p.drag) = Some(1);
        p.offer(1, 100);
        p.wait_coming(1);
        p.f.cancel_incoming();
        assert_eq!(p.receiving(), Some(1), "a drag's goes on");
        *lock(&p.drag) = None;
        p.offer(2, 100);
        p.wait_coming(2);
        p.f.cancel_incoming();
        assert_eq!(p.receiving(), None, "a clipboard copy is called off");
        assert!(lock(&p.paste.offered).is_empty());
    }

    #[test]
    fn a_copy_found_to_be_a_drags_late_goes_off_the_clipboard_once() {
        let t = TempDir::new("paste-drag-late");
        let mut p = pasting(&t);
        let body = vec![5u8; 3000];
        p.offer(1, body.len() as u64);
        p.sender.send(&chunk(1, 0, 0, &body[..1000])).unwrap();
        p.wait_coming(1);
        assert!(lock(&p.paste.withdrawn).is_empty());
        // Its drag is heard of now; the next part told says so.
        *lock(&p.drag) = Some(1);
        thread::sleep(PROGRESS_EVERY);
        p.sender
            .send(&chunk(1, 0, 1000, &body[1000..2000]))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock(&p.paste.withdrawn).is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*lock(&p.paste.withdrawn), [1]);
        p.f.cancel_incoming();
        assert_eq!(p.receiving(), Some(1), "a drag's goes on");
        p.sender.send(&chunk(1, 0, 2000, &body[2000..])).unwrap();
        p.sender.send(&done(1, &body)).unwrap();
        assert!(matches!(
            next_notice(&p.says),
            Notice::Received {
                id: 1,
                dropped: true,
                ..
            }
        ));
        assert_eq!(p.feed(1).state(), stream::State::Done);
        assert_eq!(*lock(&p.paste.withdrawn), [1], "once");
        assert!(
            p.delivered
                .recv_timeout(Duration::from_millis(200))
                .is_err()
        );
    }
}
