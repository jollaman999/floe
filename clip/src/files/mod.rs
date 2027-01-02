//! Copying files through the clipboard: copy files or folders in the file
//! manager of one computer, paste them in the other's.
//!
//! A copy of files shows up from a backend as a [`MIME_FILES`] format, a
//! `text/uri-list` of local paths. [`Files::route`] takes it out of what goes
//! to the peer as `ClipOffer` and sends the files themselves, at once, over a
//! file channel: a TCP connection of its own (`proto::Channel::Files`), so a
//! large file does not hold up keys and pings on the control channel.
//! Copies made one after another (a drag while another copy goes, say) go
//! at once: each is offered at once, and those with a slot (a few, see
//! [`COPIES_START`], and small ones besides) send their pieces in turn on
//! the channel; the others wait for a slot. While pieces come, the
//! receiver holds every copy offered as going, so one waiting for its turn
//! is not given up as stalled.
//!
//! The receiver writes them into `<incoming>/<transfer id>/` (see
//! [`incoming_root`]), checks the size and SHA-256, and puts the received
//! items on its clipboard as a file list; pasting makes the file manager
//! copy them from there. The folder of the copy before is removed once a
//! new one is on the clipboard in its place ([`placed`]), so a copy that is
//! refused or called off, or a drag's, leaves it to be pasted; sooner when
//! the new one has no room beside it. That of a drag goes when the next copy
//! starts, and that of a copy put on the clipboard as it came in (see
//! [`paste`]) once the clipboard no longer holds it and no paste reads it.
//! Folders older than [`STALE_AFTER`], or never completed and left alone for
//! [`UNFINISHED_AFTER`] (those of this computer at once after
//! [`receiving_alone`]), go when the program starts ([`clean_stale`]); those
//! of a run before that are newer then, later ([`clean_stale_later`]).
//!
//! There is no fixed limit on the size of a copy: the receiver takes one
//! only when it leaves a margin free where it lands, and not over the
//! `max_copy_size` set (see [`space`]); it refuses one otherwise, and stops
//! one whose sender sends more than its offer declared or that the volume
//! filling up leaves no room for; the room counts what is still to come of
//! the copies coming in with it. A side with no clipboard refuses a copy
//! for the clipboard too (see [`Files::set_clipboard`]). A refused or
//! stopped copy is answered with an empty `FileOffer` of its id, which stops
//! the sender.
//!
//! On a side whose clipboard can offer files before they are in (see
//! [`paste`]), a received copy goes on the clipboard as soon as it starts
//! coming in instead, and a paste reads it while it comes.
//!
//! A newer clipboard change on either side calls off the copies still on
//! their way, so they cannot land on top of what was copied after them; not
//! a copy coming in for a drag, nor one a paste reads already. A newer copy
//! of files is called off on the receiver: the sender offers it after the
//! ones before, and the receiver calls those off as it starts but one a
//! paste reads, which comes in whole while the newer one takes the
//! clipboard ([`Files::send`]). So are the copies offered before a newer
//! clipboard change of anything else on the sender: that goes as
//! `ClipOffer` on the control channel, which can pass a copy's offer on the
//! way, so the sender also tells it on the file channel after the offers
//! before it (`Msg::FileClipChange`), and the receiver calls those off then
//! but one a paste reads ([`Files::cancel_outgoing`]). Each offer says
//! whether the copy is a drag's, so the receiver knows as it starts.
//! A copy called off on either side leaves the others going. What happens
//! to a copy is told to the user through [`notice`].
//!
//! The sender numbers its clipboard changes in the order it made them, a
//! copy of files for the clipboard among them: the offer of the copy, the
//! `ClipOffer` and the `FileClipChange` say the number (`seq`). The two
//! channels may bring them in another order (a large text copied before
//! files comes slowly), so the receiver keeps the newest number it heard
//! of the peer and takes a change only when it is not older: an older
//! copy is refused as it is offered, an older `ClipOffer` dropped
//! ([`Files::peer_change`]), and a newer change calls off only the copies
//! numbered before it.
//!
//! What is received was changed last when it was at its source, and may be
//! run if it may there (see [`meta`]). Each side says as the channel opens
//! that it takes that (`proto::FILES_TAKE_METAS`), and gets it with each
//! offer (`Msg::FileMetas`) only then: a Floe up to 0.4.4 closes the
//! channel at a message it does not know. It says too that it tells of each
//! copy that is in (`proto::FILES_SAY_IN`): one all sent of which the peer
//! did not say so as the connection is lost goes again (see [`again`]).

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use proto::{Conn, ConnReader, ConnWriter, Msg};

use crate::Formats;

pub mod again;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod cloud_win;
pub mod hdrop;
pub mod list;
pub mod meta;
pub mod notice;
mod pace;
pub mod paste;
pub mod space;
pub mod stream;
mod sum;
mod transfer;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod virtual_win;

pub use pace::LinkPace;

pub use list::{
    Entry, check_name, gnome_copied_files, parse_gnome_copied_files, parse_uri_list, uri_list,
};
pub use notice::{Fault, NameFault, Notice, Reason, Reporter, TooLarge, report, report_to};
pub use paste::{Answer, Paste};
pub use transfer::{
    Incoming, Keep, Outgoing, SendEnd, SendError, Step, dir_name, keep, remove_dir,
    remove_kept_asked, send,
};

use notice::{
    WHY_CALLED_OFF, WHY_CHANNEL_FAILED, WHY_CLOSED, WHY_DAMAGED, WHY_PEER_CALLED_OFF, WHY_QUIT,
    WHY_REFUSED,
};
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
/// another program sharing the folder; after [`receiving_alone`], none on
/// this computer is.
pub const UNFINISHED_AFTER: Duration = Duration::from_secs(3600);
/// Longest a copy read while it comes ([`stream`]) hears nothing of it
/// before its readers give up; a drop waiting for its files waits as long.
pub const STALL: Duration = Duration::from_secs(60);
/// How often a copy coming in is told to the tray ([`Notice::Receiving`]).
const PROGRESS_EVERY: Duration = Duration::from_secs(1);
/// Longest a copy starting to come in waits for the clipboard to take it.
const OFFER_WAIT: Duration = Duration::from_secs(5);
/// Copies (not small ones) sent at once to begin with, the fewest and the
/// most: how many is found while they go (see `Slots`). The others are
/// offered at once and wait for a slot.
pub const COPIES_START: usize = 4;
pub const COPIES_MIN: usize = 1;
pub const COPIES_MAX: usize = 32;
/// A copy smaller than this takes no slot of those: it is one of
/// [`SMALL_AT_ONCE`] instead, so that small copies do not wait behind large
/// ones.
pub const SMALL: u64 = 1 << 20;
/// Most small copies sent at once.
pub const SMALL_AT_ONCE: usize = 64;
/// How long after a channel opened a copy to be offered waits for the peer
/// to say that it takes `Msg::FileMetas`: it says so at once or, up to
/// 0.4.4, never.
const METAS_WAIT: Duration = Duration::from_millis(200);
/// How often the number of copies sent at once is looked at again.
const PACE_EVERY: Duration = Duration::from_secs(3);
/// One more copy at once is kept when all of them then go this much faster.
const PACE_GAIN: f64 = 1.05;
/// Windows to wait after a try of one more that did not pay.
const PACE_REST: u32 = 3;
/// Most refusals waiting to go out at once; more are dropped.
const REFUSE_MAX: usize = 1024;
/// Copies that went out last, kept to know a late refusal of one of them.
const SENT_KEPT: usize = 256;
/// Most copies coming in at once; one more is refused. A person's copies
/// are one for the clipboard (a newer one calls it off) and drags, each a
/// gesture of its own; each copy coming in holds its list and a folder.
pub const COMING_MAX: usize = 256;
/// Most entries, and bytes of names in the offers, the copies coming in
/// hold in all: those of four copies as large as one may be
/// ([`MAX_ENTRIES`], [`list::OFFER_MAX`]); a copy past them is refused.
pub const COMING_ENTRIES_MAX: usize = 4 * MAX_ENTRIES;
pub const COMING_NAMES_MAX: usize = 4 * list::OFFER_MAX;

fn note(msg: &str) {
    #[cfg(test)]
    tests::NOTED.with(|f| {
        if let Some(f) = &*f.borrow() {
            f(msg);
        }
    });
    proto::logln!("clip: files: {msg}");
}

/// The log line of a message with no business on the file channel: its kind
/// alone, as it may hold what was copied or typed.
fn ignored(m: &Msg) -> String {
    format!("ignoring {} on the file channel", m.name())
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

/// Set by [`receiving_alone`], until the next [`clean_stale`].
static ALONE: AtomicBool = AtomicBool::new(false);

/// Tells that no other program of this user on this computer receives into
/// [`incoming_root`] (this one holds the user's one-instance lock): the
/// next [`clean_stale`] removes at once the copies never completed whose
/// mark this computer made, as what received them is gone (it was killed).
/// Those of another computer sharing the folder (a home on the network)
/// keep to [`UNFINISHED_AFTER`].
pub fn receiving_alone() {
    ALONE.store(true, Ordering::Release);
}

/// This computer's name, which the `.part` marks made here hold:
/// `COMPUTERNAME` on Windows, the host name elsewhere; `None` when empty.
pub(crate) fn this_computer() -> Option<&'static str> {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        #[cfg(windows)]
        let name = std::env::var("COMPUTERNAME").ok();
        #[cfg(unix)]
        let name = host_name();
        name.map(|n| n.trim().to_owned()).filter(|n| !n.is_empty())
    })
    .as_deref()
}

/// The host name, from `gethostname`.
#[cfg(unix)]
fn host_name() -> Option<String> {
    unsafe extern "C" {
        fn gethostname(name: *mut std::ffi::c_char, len: usize) -> std::ffi::c_int;
    }
    let mut buf = [0u8; 256];
    // SAFETY: buf is writable for its whole length.
    if unsafe { gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0)?;
    String::from_utf8(buf[..end].to_vec()).ok()
}

/// The name the mark `mark` holds, if any.
fn mark_computer(mark: &Path) -> Option<String> {
    use std::io::Read;
    let mut name = String::new();
    fs::File::open(mark)
        .and_then(|f| f.take(256).read_to_string(&mut name))
        .ok()?;
    Some(name.trim().to_owned()).filter(|n| !n.is_empty())
}

/// Removes the copy folders in `root` (named by [`dir_name`]) last changed
/// more than `age` ago, and those never completed (a `.part` mark beside
/// them: the program stopped while one came in) in which nothing changed for
/// [`UNFINISHED_AFTER`], or whose mark this computer made after
/// [`receiving_alone`], with their marks; anything else in `root` stays.
/// For the start of the program; another one may be receiving into `root`.
pub fn clean_stale(root: &Path, age: Duration) {
    let here = ALONE
        .swap(false, Ordering::AcqRel)
        .then(this_computer)
        .flatten();
    transfer::narrow_root(root);
    clean(root, age, here);
}

/// Removes what [`clean_stale`] finds too new at the start of the program
/// once it is [`STALE_AFTER`] old as well, as the program may run on for long:
/// nothing else knows of a copy of a run before, such as one a drag dropped as
/// paths that Floe ended too soon to remove. Of this process only once.
pub fn clean_stale_later(root: &Path) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    let (root, began) = (root.to_path_buf(), SystemTime::now());
    ONCE.call_once(|| {
        let spawned = thread::Builder::new()
            .name("files-old".into())
            .spawn(move || {
                thread::sleep(STALE_AFTER);
                clean_before(&root, began);
            });
        if let Err(e) = spawned {
            note(&format!("old copies stay until the next start: {e}"));
        }
    });
}

/// Removes the complete copy folders in `root` last changed before `began`.
fn clean_before(root: &Path, began: SystemTime) {
    for e in fs::read_dir(root).into_iter().flatten().flatten() {
        remove_old(&e, |t| t < began);
    }
}

/// Removes `e` when it is the folder of a complete copy that is `old` by its
/// last change.
fn remove_old(e: &fs::DirEntry, old: impl FnOnce(SystemTime) -> bool) {
    let copy = e.file_name().to_str().is_some_and(copy_name);
    let changed = e.metadata().and_then(|m| m.modified());
    let unfinished = || transfer::part_mark(&e.path()).exists();
    let dir = || e.file_type().is_ok_and(|t| t.is_dir());
    if copy && changed.is_ok_and(old) && dir() && !unfinished() {
        note(&format!("removing old copy {}", e.path().display()));
        transfer::remove_dir(&e.path());
    }
}

/// [`clean_stale`]; copies never completed whose mark holds `here`, this
/// computer's name when nothing else on it receives, go whatever their age.
fn clean(root: &Path, age: Duration, here: Option<&str>) {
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
            let ours = here.is_some_and(|h| mark_computer(&e.path()).as_deref() == Some(h));
            if !ours && left.is_none_or(|t| changed_since(&e.path(), &folder, t)) {
                continue;
            }
            note(&format!("removing unfinished copy {}", folder.display()));
            transfer::remove_dir(&folder);
            continue;
        }
        remove_old(&e, |t| now.duration_since(t).is_ok_and(|d| d > age));
    }
}

/// Whether the mark `mark`, the folder `folder` or anything in it changed
/// after `since`. Links are not followed.
fn changed_since(mark: &Path, folder: &Path, since: SystemTime) -> bool {
    let after = |m: fs::Metadata| m.modified().is_ok_and(|t| t > since);
    // What is in it may have the time of its source, any time: one still to
    // come says nothing.
    let now = SystemTime::now();
    let changed = |m: fs::Metadata| m.modified().is_ok_and(|t| t > since && t <= now);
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
            if changed(m) {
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
    /// Copy `id` was not received: refused, called off on either side
    /// (also for a newer one), or broken.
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
/// [`Finished::Receiving`] it returns true when it knows the copy as a
/// drag's; the offer of a drag's says so anyway (`Msg::FileOffer`). A
/// drag's does not go on the clipboard while it comes (and is taken off
/// when it went before it was known), and a newer clipboard change or
/// copy does not call it off. What it returns for the others does not
/// matter. Runs on the channel's threads, so it must not wait for long.
pub type Watcher = Box<dyn Fn(&Finished) -> bool + Send + Sync>;

/// A copy waiting for its turn to be sent; `drag` when it is a drag's,
/// which a newer clipboard change leaves. `seq` places one for the
/// clipboard among the clipboard changes here (see `Msg::FileOffer`). One
/// from a feed is sent as that comes in ([`Files::send_fed`]).
struct Queued {
    id: u64,
    drag: bool,
    seq: u32,
    /// The folders its files are read in.
    from: Vec<PathBuf>,
    what: Source,
}

/// What a copy queued is sent from.
enum Source {
    /// Its files are still being listed: the writer leaves it.
    Listing {
        _stop: Listing,
    },
    Listed(Vec<Entry>),
    Fed(Arc<Feed>),
}

/// The listing of a copy's files, on a thread of its own: a large folder on
/// a slow disk takes long, and the copies being sent go on meanwhile. Told
/// to stop when dropped: it is over, or the copy is not to be sent any more.
struct Listing(Arc<Told>);

impl Drop for Listing {
    fn drop(&mut self) {
        let _ = self.0.at.set(Instant::now());
        self.0.stop.store(true, Ordering::Release);
    }
}

/// Tells a thread that lists to stop.
#[derive(Default)]
struct Told {
    stop: AtomicBool,
    at: OnceLock<Instant>,
}

impl Told {
    /// Whether the thread, not ended yet, was told so long ago that it
    /// hangs. Right after it is only on its way out, as many are when many
    /// copies come one after another.
    fn hangs(&self) -> bool {
        self.at.get().is_some_and(|at| at.elapsed() >= CLOSE_WAIT)
    }
}

/// A thread that lists, until it ends.
struct Lists {
    thread: JoinHandle<()>,
    /// As in [`Listing`].
    stop: Arc<Told>,
    /// The folders it lists in.
    from: Vec<PathBuf>,
}

/// Why a copy being sent is to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// Called off here, for this reason: the peer is told.
    Off(&'static str),
    /// The peer refused or stopped it.
    Refused,
}

/// A copy the writer sends.
struct Active {
    id: u64,
    drag: bool,
    stop: Option<Stop>,
    /// The bytes that went out of it and, while it waits for a slot, of the
    /// copies it waits for.
    moved: u64,
    /// The folders its files are read in.
    from: Vec<PathBuf>,
}

#[derive(Default)]
struct Out {
    /// The file channel is there and has not failed or closed: copies may
    /// be queued.
    open: bool,
    /// One is being opened ([`Files::expect`]): copies are queued for it.
    coming: bool,
    /// Counts the file channels: the number of the one attached last. The
    /// threads of the one before may still be ending as copies are queued
    /// for it, and leave `open` and those copies alone.
    channel: u64,
    /// The number of the channel whose peer said last that it takes
    /// `Msg::FileMetas`.
    metas: u64,
    /// The number of the channel whose peer said last that it tells of each
    /// copy that is in (`proto::FILES_SAY_IN`).
    says: u64,
    /// The channels up to this number are over or left behind ([`leave`]):
    /// nothing here is theirs any more.
    past: u64,
    /// Copies the writer did not take yet, oldest first: those being
    /// listed too, which it passes over.
    queue: VecDeque<Queued>,
    /// The copies the writer has: offered, and sent piece by piece in turn
    /// once they have a slot.
    active: Vec<Active>,
    /// Copies (not small ones) that may be sent at once now, and how many
    /// are; small ones being sent.
    slots: usize,
    running: usize,
    running_small: usize,
    /// In place of the copies at once the writer finds.
    #[cfg(test)]
    fixed_slots: Option<usize>,
    /// The most there were of `running`, `running_small` and `slots`.
    #[cfg(test)]
    peak: (usize, usize, usize),
    /// Copies of the peer's this side refused or stopped, to tell it with an
    /// empty `FileOffer` of each.
    refuse: Vec<u64>,
    /// Copies of the peer's that came in, to tell it.
    came_in: Vec<again::CameIn>,
    /// Drags of ours called off before they started, to tell the peer the
    /// same way: it may wait for one. One for the clipboard not offered
    /// yet is not told: the peer never heard of it.
    called_off: Vec<u64>,
    /// The copies that went out last, whole or in part, newest last: an
    /// empty `FileOffer` of one is the peer's word on it, coming late.
    sent: VecDeque<u64>,
    /// The copy for the clipboard queued last and the fingerprint of its
    /// files: when it does not get through, copying them again sends them
    /// (see [`crate::files_not_shared`]).
    clip: Option<(u64, u64)>,
    /// The clipboard changed to something other than files after copies
    /// for the clipboard were offered, as change `seq` (the newest if
    /// more): the writer tells the peer (`Msg::FileClipChange`) before the
    /// offers of the copies after.
    clip_changed: Option<u32>,
    /// The copy for the clipboard that went last, unless something newer was
    /// copied since on either side, or it was refused (see [`again`]).
    last: Option<again::Last>,
}

impl Out {
    /// Whether the peer of the channel attached last tells of each copy that
    /// is in.
    fn peer_says(&self) -> bool {
        self.says == self.channel
    }

    /// The channel attached last is gone.
    fn channel_gone(&mut self) {
        let says = self.peer_says();
        if let Some(l) = &mut self.last {
            l.channel_gone(says);
        }
    }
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

/// A copy being received.
struct Taking {
    id: u64,
    /// Tells this copy from one of the same id before it.
    serial: u64,
    /// Where it falls among the peer's clipboard changes (its offer says).
    seq: u32,
    /// `None` while it starts and while the read thread writes into it.
    inc: Option<Incoming>,
    /// A drag's (its offer or the watcher said so).
    drag: bool,
    items: usize,
    entries: Arc<[Entry]>,
    /// The entries of its offer, and the bytes their names take there.
    listed: (usize, usize),
    got: u64,
    total: u64,
    /// Bytes written since the free space was looked at last.
    unchecked: u64,
    logged: Tenths,
    /// When its progress was told last.
    told: Instant,
}

impl Taking {
    /// Copy `id` of offer `files` starting to come in, before its folder
    /// is made.
    fn starting(id: u64, serial: u64, seq: u32, files: &[(String, u64)]) -> Taking {
        Taking {
            id,
            serial,
            seq,
            inc: None,
            drag: false,
            items: 0,
            entries: Arc::from(Vec::new()),
            listed: listed(files),
            got: 0,
            total: 0,
            unchecked: 0,
            logged: Tenths::default(),
            told: Instant::now(),
        }
    }
}

/// Folders are made, written and removed outside this lock: `cancel_incoming`
/// takes it on the hub and clipboard threads, which must not wait for a large
/// folder.
#[derive(Default)]
struct In {
    /// The copies being received, oldest first, also those offered that
    /// wait for their turn on the sender. A copy called off is taken out;
    /// the read thread, finding it gone after working on it, removes what
    /// it wrote.
    copies: Vec<Taking>,
    /// When the copies coming in were last told to be going (see `piece`).
    swept: Option<Instant>,
    /// The copies received that went to the clipboard, oldest first, whose
    /// folders go once another is there ([`placed`]).
    last: Vec<Kept>,
    /// The other copies received since one started last (a drag's), whose
    /// folders go when the next one starts.
    dropped: Vec<u64>,
    /// The serial of the copy that started last.
    serials: u64,
    /// The copies that started last by id and serial, newest last: a folder
    /// is that of the newest one of its id.
    begun: VecDeque<(u64, u64)>,
    /// The newest of the peer's clipboard changes heard of, by its `seq`:
    /// one older that comes after it is not taken.
    newest: Option<u32>,
    /// The peer's copy for the clipboard that started last, and whether it
    /// still comes or was cut off with the connection.
    clip: Option<(u64, bool)>,
    /// The peer's copy for the clipboard that came in last, for the peer to
    /// be told again on the next channel.
    came_in: Option<again::CameIn>,
    /// As [`Out::past`].
    past: u64,
}

/// A received copy kept for the clipboard.
struct Kept {
    id: u64,
    /// Its bytes.
    size: u64,
    /// Which of those of the process went to the clipboard first
    /// ([`next_order`]).
    order: u64,
    /// It got there.
    placed: bool,
}

/// Numbers the copies of the process as they go to the clipboard.
fn next_order() -> u64 {
    static ORDER: AtomicU64 = AtomicU64::new(0);
    ORDER.fetch_add(1, Ordering::Relaxed)
}

impl In {
    /// Keeps copy `id` of `size` bytes, about to go to the clipboard.
    /// Returns those before it that did not get there, whose folders go.
    fn keep(&mut self, id: u64, size: u64) -> Vec<u64> {
        self.dropped.retain(|d| *d != id);
        let gone = self.last.extract_if(.., |k| !k.placed || k.id == id);
        let gone = gone.map(|k| k.id).filter(|k| *k != id).collect();
        self.last.push(Kept {
            id,
            size,
            order: next_order(),
            placed: false,
        });
        gone
    }

    /// Takes the peer's clipboard change `seq` as the newest; false when a
    /// newer one came before it.
    fn newer(&mut self, seq: u32) -> bool {
        if self.newest.is_some_and(|n| seq < n) {
            return false;
        }
        self.newest = Some(seq);
        true
    }

    fn find(&self, id: u64) -> Option<&Taking> {
        self.copies.iter().find(|t| t.id == id)
    }

    /// Where copy `id` is in `copies` if it is the one numbered `serial`.
    fn position(&self, id: u64, serial: u64) -> Option<usize> {
        self.copies
            .iter()
            .position(|t| t.id == id && t.serial == serial)
    }

    /// Whether copy `id` started again since the one numbered `serial`: its
    /// folder is no longer that one's to remove.
    fn begun_since(&self, id: u64, serial: u64) -> bool {
        self.begun.iter().any(|&(i, n)| i == id && n > serial)
    }

    /// Why a copy of offer `files` cannot come in beside those coming in
    /// already, if it cannot: [`COMING_MAX`] of them, or what they would
    /// hold past [`COMING_ENTRIES_MAX`] or [`COMING_NAMES_MAX`].
    fn crowded(&self, files: &[(String, u64)]) -> Option<Reason> {
        let (entries, names) = self.copies.iter().fold(listed(files), |(e, n), t| {
            (e.saturating_add(t.listed.0), n.saturating_add(t.listed.1))
        });
        if self.copies.len() >= COMING_MAX {
            Some(Reason::CopiesAtOnce)
        } else if entries > COMING_ENTRIES_MAX {
            Some(Reason::EntriesAtOnce)
        } else if names > COMING_NAMES_MAX {
            Some(Reason::NamesAtOnce)
        } else {
            None
        }
    }

    /// The bytes still to come of the copies other than `id`.
    fn others_left(&self, id: u64) -> u64 {
        self.copies
            .iter()
            .filter(|t| t.id != id)
            .fold(0u64, |n, t| n.saturating_add(t.total.saturating_sub(t.got)))
    }
}

struct Chan {
    socket: TcpStream,
    stop: Arc<AtomicBool>,
    /// The read thread; it hands its reader back as it ends, so the socket
    /// handle a read is blocked in stays open until the join.
    reader: JoinHandle<ConnReader>,
    writer: JoinHandle<()>,
    /// The handle the read thread reads from (see [`ConnReader::raw_socket`]).
    #[cfg(windows)]
    reading: std::os::windows::io::RawSocket,
    /// Its number ([`Out::channel`]).
    number: u64,
    /// The channels before it that its read thread waits for before it
    /// reads anything, or, once it was stopped ([`stop`]), that whatever
    /// waits for it is to wait for too.
    before: Arc<Mutex<Vec<Chan>>>,
    /// When it was stopped.
    stopped: Option<Instant>,
}

/// Longest a file channel closed is waited for: a thread of it may be stuck
/// opening, reading or writing a file (a network drive that went away), and
/// the next session has copies of its own. One that takes longer is left
/// behind ([`leave`]).
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// Most threads left behind ([`leave`]) that hang at one place. While that
/// many do, the copies from there, or into there, are given up at once: they
/// would hang too, each session leaving one more thread. All other copies
/// go on.
const LEFT_MAX: usize = 4;

/// The threads of a channel left behind, until they end.
struct Left {
    reader: JoinHandle<ConnReader>,
    writer: JoinHandle<()>,
    /// The folders its copies were sent from.
    from: Vec<PathBuf>,
}

impl Chan {
    /// Has both threads end, without waiting for them.
    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.socket.shutdown(Shutdown::Both);
        // On Windows a shutdown from another handle does not end a read
        // blocked in the socket: with a peer that went silent (a network
        // gone) the join would wait for TCP to give up, hours. Its read is
        // called off on its own handle, open until the join.
        #[cfg(windows)]
        cancel_reads(self.reading);
    }

    fn is_finished(&self) -> bool {
        self.reader.is_finished() && self.writer.is_finished()
    }

    /// Whether it was waited for long enough.
    fn overdue(&self) -> bool {
        self.stopped.is_some_and(|t| t.elapsed() >= CLOSE_WAIT)
    }

    /// Waits for both threads to end, after [`Chan::stop`].
    fn join(self) {
        let _ = self.reader.join();
        let _ = self.writer.join();
    }
}

struct Shared {
    root: PathBuf,
    deliver: Deliver,
    /// The `seq` of the next clipboard change here, shared with what
    /// numbers the `ClipOffer`s (see [`Files::with_changes`]).
    changes: Arc<AtomicU32>,
    out: Mutex<Out>,
    wake: Condvar,
    incoming: Mutex<In>,
    chan: Mutex<Option<Chan>>,
    watcher: Mutex<Option<Arc<Watcher>>>,
    /// The clipboard, when it can take a copy before it is in.
    paste: Mutex<Option<Arc<dyn Paste>>>,
    /// There is a clipboard for `deliver` to put copies on (see
    /// [`Files::set_clipboard`]).
    clipboard: AtomicBool,
    /// The copy on that clipboard while it comes in. Taken after
    /// `incoming` when both are; never held while asking `paste`.
    pasting: Mutex<Pasting>,
    /// Held through a whole attach or detach, so that two at once cannot
    /// each close the channel before and then both put theirs in place,
    /// leaving one running that nothing stops.
    swap: Mutex<()>,
    /// The threads left behind ([`leave`]).
    left: Mutex<Vec<Left>>,
    /// The threads that list copies.
    lists: Mutex<Vec<Lists>>,
    /// This program is ending ([`quit_all`]): copies dropped as the channel
    /// closes are told as dropped for that.
    quitting: AtomicBool,
    /// The pieces go at most a share of the speed of the link (see
    /// [`Files::set_paced`]).
    paced: AtomicBool,
    /// The pace shared with the channels that leave through the same link
    /// ([`Files::pace_with`]).
    link: Mutex<Option<Arc<LinkPace>>>,
    /// The clipboard's answer the read thread waits for, if any.
    asking: Mutex<Option<Answer>>,
    /// The peer ([`Files::peer_is`]).
    who: Mutex<Option<proto::Fingerprint>>,
    /// Run by the read thread after writing a piece, before it puts the copy
    /// back: lets a test call the copy off right then.
    #[cfg(test)]
    after_write: Mutex<Option<Box<dyn FnMut(u64) + Send>>>,
    /// Run by the write thread before it reads the next piece of a copy.
    #[cfg(test)]
    before_read: Mutex<Option<Box<dyn FnMut(u64) + Send>>>,
    /// Run by the thread that lists a copy before it does.
    #[cfg(test)]
    before_list: Mutex<Option<Hook>>,
    /// Gets the notices in place of the process's reporter.
    #[cfg(test)]
    reporter: Mutex<Option<Reporter>>,
    /// The free space and `max_copy_size` in place of the system's and the
    /// process's.
    #[cfg(test)]
    room: Mutex<Option<(FreeSpace, Option<u64>)>>,
    /// In place of [`STALL`] for the copies put on the clipboard.
    #[cfg(test)]
    stall: Mutex<Option<Duration>>,
    /// The `Ping`s the read thread came to: a test sends one to know the
    /// messages before it were dealt with.
    #[cfg(test)]
    pings: std::sync::atomic::AtomicU64,
    /// Holds the writer before each piece, as a channel nobody reads does,
    /// until the channel is to close; `holding` once it is held.
    #[cfg(test)]
    hold: AtomicBool,
    #[cfg(test)]
    holding: AtomicBool,
    /// The channel thread of this name does not start.
    #[cfg(test)]
    unstarted: Mutex<Option<&'static str>>,
}

impl Shared {
    /// Whether channel number `channel` was left behind ([`leave`]): its
    /// threads are to end without touching anything here.
    fn left_behind(&self, channel: u64) -> bool {
        channel <= lock(&self.incoming).past
    }

    /// Whether [`LEFT_MAX`] threads left behind hang at a place `at` says
    /// yes to.
    fn hangs(&self, at: impl Fn(&Left) -> bool) -> bool {
        self.hanging(at) >= LEFT_MAX
    }

    /// How many threads left behind hang at a place `at` says yes to.
    fn hanging(&self, at: impl Fn(&Left) -> bool) -> usize {
        let mut left = lock(&self.left);
        left.retain(|l| !(l.reader.is_finished() && l.writer.is_finished()));
        left.iter().filter(|l| at(l)).count()
    }

    /// Whether too many threads hang sending files next to one of `paths`,
    /// in one or above, or listing them for a copy no longer wanted.
    fn hangs_at(&self, paths: &[PathBuf]) -> bool {
        let near = |f: &PathBuf| paths.iter().any(|p| p.starts_with(f) || f.starts_with(p));
        let sending = self.hanging(|l| !l.writer.is_finished() && l.from.iter().any(near));
        let mut lists = lock(&self.lists);
        lists.retain(|l| !l.thread.is_finished());
        let listing = lists
            .iter()
            .filter(|l| l.stop.hangs() && l.from.iter().any(near))
            .count();
        sending + listing >= LEFT_MAX
    }

    /// Starts the channel thread `name`, running `f` behind the threads that
    /// carry input (see [`proto::prio::lower_current_thread`]).
    fn start<T: Send + 'static>(
        &self,
        name: &'static str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<JoinHandle<T>> {
        #[cfg(test)]
        if *lock(&self.unstarted) == Some(name) {
            return Err(io::Error::other("not started"));
        }
        let low = || {
            proto::prio::lower_current_thread();
            f()
        };
        thread::Builder::new().name(name.into()).spawn(low)
    }

    /// Tells the watcher, if any, that a copy ended; true when it took it.
    fn finished(&self, f: &Finished) -> bool {
        match f {
            Finished::SendFailed { id, why } => {
                let cut = why == WHY_CLOSED;
                let mut out = lock(&self.out);
                if let Some(l) = out.last.as_mut().filter(|l| l.id == *id) {
                    if cut {
                        l.cut();
                    } else {
                        out.last = None;
                    }
                }
                drop(out);
                self.unshared(*id);
            }
            Finished::Received { id, .. } => self.clip_over(*id),
            Finished::ReceiveFailed { id, why } if why != WHY_CLOSED => self.clip_over(*id),
            _ => {}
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

    /// Copy `id` of the peer's ended, not with the connection.
    fn clip_over(&self, id: u64) {
        if let Some((_, coming)) = lock(&self.incoming).clip.as_mut().filter(|c| c.0 == id) {
            *coming = false;
        }
    }

    /// Asks the clipboard to take copy `id` off, if it holds it.
    fn withdraw(&self, id: u64) {
        let paste = lock(&self.paste).clone();
        if let Some(p) = paste {
            p.withdraw(id);
        }
    }

    /// Copy `id` of `entries` starts coming in; its offer or the watcher
    /// said whether it is a drag's. Else it goes on the clipboard at once,
    /// when that can take it (see [`paste`]). Called on the read thread of
    /// the channel `stop` closes, outside locks.
    fn coming(&self, id: u64, entries: &Arc<[Entry]>, drag: bool, stop: &AtomicBool) {
        if drag {
            self.mark_drag(id);
            return;
        }
        let Some(paste) = lock(&self.paste).clone() else {
            return;
        };
        let dir = self.root.join(dir_name(id));
        #[cfg(test)]
        let feed = match *lock(&self.stall) {
            Some(stall) => Feed::with_stall(id, dir, entries.clone(), stall),
            None => Feed::new(id, dir, entries.clone()),
        };
        #[cfg(not(test))]
        let feed = Feed::new(id, dir, entries.clone());
        let order = next_order();
        // Asked under the locks, so a call-off before it finds the copy gone
        // and an ask to take it off comes after. A copy on the clipboard
        // before it goes off it but goes on coming in: one a newer
        // clipboard copy replaces was called off by its sender already.
        let answer = {
            let st = lock(&self.incoming);
            if st.find(id).is_none() {
                drop(st);
                note(&format!(
                    "copy {id:016x} called off before it went on the clipboard"
                ));
                return;
            }
            let mut p = lock(&self.pasting);
            let answer = paste.offer(feed.clone());
            p.start(feed);
            answer
        };
        // Closing the channel gives the wait up, so that it does not wait
        // for this thread: under the lock it takes the answer with, after
        // it set `stop`.
        {
            let mut asking = lock(&self.asking);
            if stop.load(Ordering::Acquire) {
                answer.give_up();
            } else {
                *asking = Some(answer.clone());
            }
        }
        let answered = answer.wait(OFFER_WAIT);
        {
            // Once `stop` is set, what is there may be the next channel's.
            let mut asking = lock(&self.asking);
            if !stop.load(Ordering::Acquire) {
                *asking = None;
            }
        }
        match answered {
            Ok(()) => {
                note(&format!(
                    "copy {id:016x} on the clipboard while it comes in: a paste reads it as it comes"
                ));
                let_go(&self.root, |k| k.order < order);
            }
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
        if let Some(t) = st.copies.iter_mut().find(|t| t.id == id) {
            t.drag = true;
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

    /// [`Shared::notice`] for `n`, about copy `id` without saying so.
    fn notice_for(&self, id: u64, n: Notice) {
        #[cfg(test)]
        if let Some(r) = lock(&self.reporter).clone() {
            r(&n);
            return;
        }
        notice::report_for(id, &n);
    }

    /// Why the copies of a channel that closes end.
    fn closing(&self) -> Reason {
        if self.quitting.load(Ordering::Acquire) {
            Reason::Quit
        } else {
            Reason::ConnectionLost
        }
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
        self.notice_for(id, Notice::NotSent { why });
    }

    /// Tells the user copies `ids` were not sent, for `why`: those of a
    /// drag each as its drop says, the others once.
    fn not_sent_all(&self, ids: &[(u64, bool)], why: Reason) {
        for &(id, _) in ids.iter().filter(|(_, drag)| *drag) {
            self.notice_for(id, Notice::NotSent { why: why.clone() });
        }
        if ids.iter().any(|(_, drag)| !drag) {
            self.notice(Notice::NotSent { why });
        }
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
    /// room for it besides the `others` bytes still to come of the copies
    /// coming in with it (see [`space::check`]). Returns its size.
    fn admit(&self, files: &[(String, u64)], others: u64) -> Result<u64, Reason> {
        if files.len() > MAX_ENTRIES {
            return Err(Reason::TooMany);
        }
        let total = files
            .iter()
            .try_fold(0u64, |t, (_, n)| t.checked_add(*n))
            .ok_or(Reason::Failed(Fault::SizeOverflow))?;
        let (free, limit) = self.room();
        let root = || self.root.clone();
        transfer::make_root(&self.root)
            .map_err(|e| Reason::Failed(Fault::Making(root(), e.to_string())))?;
        self.with_room(|more| {
            let free = free(&self.root)
                .map_err(|e| Reason::Failed(Fault::FreeSpace(root(), e.to_string())))?;
            let free = free.saturating_add(more);
            space::check(total, total.saturating_add(others), free, limit)
        })?;
        Ok(total)
    }

    /// What `fits` says of the room there is, given how many bytes more
    /// there would be. When it is short of only what the copies kept for the
    /// clipboard take ([`In::last`]), they go first, here: what comes in now
    /// is what the user wants, and there is no room for both.
    fn with_room(&self, fits: impl Fn(u64) -> Result<(), Reason>) -> Result<(), Reason> {
        let short = |r: &Result<(), Reason>| matches!(r, Err(Reason::NoSpace { .. }));
        let r = fits(0);
        if !short(&r) {
            return r;
        }
        let last = {
            let mut st = lock(&self.incoming);
            let size = st.last.iter().fold(0u64, |n, k| n.saturating_add(k.size));
            if size == 0 || fits(size).is_err() {
                return r;
            }
            std::mem::take(&mut st.last)
        };
        for k in last {
            note(&format!(
                "copy {:016x} removed: no room for a newer one beside it",
                k.id
            ));
            let dir = self.root.join(dir_name(k.id));
            again::let_go(&dir);
            transfer::remove_dir(&dir);
        }
        fits(0)
    }

    /// Whether what is left of a copy of `total` bytes, `got` in, still
    /// fits besides the `others` bytes still to come of the other copies.
    fn still_fits(&self, got: u64, total: u64, others: u64) -> Result<(), Reason> {
        let (free, limit) = self.room();
        let left = (total - got.min(total)).saturating_add(others);
        self.with_room(|more| {
            let free = free(&self.root)
                .map_err(|e| Reason::Failed(Fault::FreeSpace(self.root.clone(), e.to_string())))?;
            space::check(total, left, free.saturating_add(more), limit)
        })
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

    /// Tells the peer that `copy` of its came in.
    fn say_in(&self, copy: again::CameIn) {
        {
            let mut out = lock(&self.out);
            if out.came_in.len() >= REFUSE_MAX {
                return;
            }
            out.came_in.push(copy);
        }
        self.wake.notify_all();
    }

    /// The peer sends the `FileDone` of copy `id`: when `id` is the copy of
    /// ours that went last, it is in there and does not go again; true then.
    fn is_there(&self, id: u64) -> bool {
        let there = lock(&self.out).last.take_if(|l| l.id == id);
        there.is_some()
    }

    /// An empty `FileOffer` of `id` from the peer: when `id` is a copy of
    /// ours, the peer refused or stopped it; stops it here and returns true.
    fn refused_by_peer(&self, id: u64) -> bool {
        let mut out = lock(&self.out);
        // Said with `out` let go of: a drag that crosses to the peer waits for
        // it ([`Files::attached`]).
        if let Some(a) = out.active.iter_mut().find(|a| a.id == id) {
            // The writer sees it and says so as it stops.
            a.stop = Some(Stop::Refused);
            drop(out);
            self.wake.notify_all();
            note(&format!("copy {id:016x} {WHY_REFUSED}"));
            return true;
        }
        if let Some(i) = out.queue.iter().position(|q| q.id == id) {
            out.queue.remove(i);
            drop(out);
            note(&format!("copy {id:016x} {WHY_REFUSED}"));
            self.stopped_by_peer(id);
            return true;
        }
        if out.sent.contains(&id) {
            // Gone out already, and dropped there after all.
            out.last.take_if(|l| l.id == id);
            drop(out);
            note(&format!("copy {id:016x} {WHY_REFUSED}"));
            self.unshared(id);
            return true;
        }
        false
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

/// The clipboard holds the files at `paths` now. When they are of a received
/// copy, the copies it held before go with their folders, whichever
/// [`Files`] of this process that receives into the same folder brought
/// them. Returns at once: the folders are removed on another thread.
pub fn placed(paths: &[PathBuf]) {
    let Some(path) = paths.first() else {
        return;
    };
    let all: Vec<Arc<Shared>> = lock(&ALL).iter().filter_map(Weak::upgrade).collect();
    let found = all.iter().find_map(|s| {
        let dir = path.strip_prefix(&s.root).ok()?.components().next()?;
        let mut st = lock(&s.incoming);
        let of = |k: &&mut Kept| dir.as_os_str() == dir_name(k.id).as_str();
        let k = st.last.iter_mut().find(of)?;
        k.placed = true;
        Some((&s.root, k.order))
    });
    if let Some((root, order)) = found {
        let_go(root, |k| k.order < order);
    }
}

/// Removes the folders of the copies under `root` kept for the clipboard of
/// which `which` says so: something else is there.
fn let_go(root: &Path, which: impl Fn(&Kept) -> bool) {
    let all: Vec<Arc<Shared>> = lock(&ALL).iter().filter_map(Weak::upgrade).collect();
    let mut dirs = Vec::new();
    for s in all.iter().filter(|s| s.root == root) {
        let mut st = lock(&s.incoming);
        let gone = st.last.extract_if(.., |k| which(k));
        dirs.extend(gone.map(|k| root.join(dir_name(k.id))));
    }
    remove_later(dirs);
}

impl Files {
    /// Receives into folders under `root`; `deliver` puts a received copy on
    /// the clipboard.
    pub fn new(root: PathBuf, deliver: Deliver) -> Files {
        Files::with_changes(root, deliver, Arc::default())
    }

    /// [`Files::new`], the clipboard changes here numbered by `changes`,
    /// the `seq` of the next one: what numbers the `ClipOffer`s takes from
    /// it too, so that the peer can tell which came first (see
    /// `Msg::ClipOffer`).
    pub fn with_changes(root: PathBuf, deliver: Deliver, changes: Arc<AtomicU32>) -> Files {
        let f = Files {
            shared: Arc::new(Shared {
                root,
                deliver,
                changes,
                out: Mutex::new(Out::default()),
                wake: Condvar::new(),
                incoming: Mutex::new(In::default()),
                chan: Mutex::new(None),
                watcher: Mutex::new(None),
                paste: Mutex::new(None),
                clipboard: AtomicBool::new(true),
                pasting: Mutex::new(Pasting::default()),
                swap: Mutex::new(()),
                left: Mutex::new(Vec::new()),
                lists: Mutex::new(Vec::new()),
                quitting: AtomicBool::new(false),
                paced: AtomicBool::new(false),
                link: Mutex::new(None),
                asking: Mutex::new(None),
                who: Mutex::new(None),
                #[cfg(test)]
                after_write: Mutex::new(None),
                #[cfg(test)]
                before_read: Mutex::new(None),
                #[cfg(test)]
                before_list: Mutex::new(None),
                #[cfg(test)]
                reporter: Mutex::new(None),
                #[cfg(test)]
                room: Mutex::new(None),
                #[cfg(test)]
                stall: Mutex::new(None),
                #[cfg(test)]
                pings: std::sync::atomic::AtomicU64::new(0),
                #[cfg(test)]
                hold: AtomicBool::new(false),
                #[cfg(test)]
                holding: AtomicBool::new(false),
                #[cfg(test)]
                unstarted: Mutex::new(None),
            }),
        };
        let mut all = lock(&ALL);
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(&f.shared));
        drop(all);
        f
    }

    /// Uses `conn`, a file channel whose stream `socket` is a clone of, in
    /// place of the one before (which is closed). Does not wait for the
    /// threads of that one, which may be listing a large folder or waiting
    /// on the clipboard: those of `conn` do, before they read or send
    /// anything, up to [`CLOSE_WAIT`]. Copies queued from now on go over
    /// `conn`. When it fails, there is no channel, and the next one waits
    /// for what still runs.
    pub fn attach(&self, mut conn: Conn, socket: TcpStream) -> io::Result<()> {
        let _swap = lock(&self.shared.swap);
        let before = stop(&self.shared);
        let closer = match socket.try_clone_private() {
            Ok(c) => c,
            Err(e) => {
                self.put_back(before);
                return Err(e);
            }
        };
        // Before the threads start: a channel failing at once marks itself
        // gone after this.
        let channel = {
            let mut out = lock(&self.shared.out);
            out.open = true;
            out.channel += 1;
            out.channel
        };
        // One the peer dropped unheard of (a firewall on the way forgot it,
        // say) looks open for ever: nothing opens it again, and what is
        // copied there does not come.
        if let Err(e) = proto::sock::keep_alive(&socket) {
            note(&format!("file channel: not looked after while idle: {e}"));
        }
        // At once, not from the write thread, which waits for the channel
        // before: the peer may have a copy waiting. Nothing went yet, so
        // there is room for it; the threads find a channel that failed.
        let _ = conn.send(&Msg::ClipAck {
            len: proto::FILES_TAKE_METAS | proto::FILES_SAY_IN,
        });
        // Said before too, but maybe as the channel before was lost.
        if let Some(c) = self.came_in() {
            let _ = conn.send(&in_whole(c));
        }
        let (mut reader, writer) = conn.split();
        #[cfg(windows)]
        let reading = reader.raw_socket();
        let stop = Arc::new(AtomicBool::new(false));
        // Apart from the read thread, which waits for it, to have it back
        // when that does not start.
        let before = Arc::new(Mutex::new(before));
        // From the read thread, once the channel before is over; never when
        // that thread does not start.
        let (over, wait_over) = mpsc::channel::<()>();
        // First, as it only waits: when either does not start, none is left
        // and the channel before is still the one to wait for.
        let w = {
            let (s, stop) = (self.shared.clone(), stop.clone());
            self.shared.start("files-out", move || {
                if wait_over.recv().is_ok() {
                    write_loop(&s, writer, &stop, channel)
                }
            })
        };
        let w = match w {
            Ok(w) => w,
            Err(e) => return self.unattached(&before, e),
        };
        let r = {
            let (s, stop, before) = (self.shared.clone(), stop.clone(), before.clone());
            self.shared.start("files-in", move || {
                if wait_ended(&s, &before, &stop) {
                    let _ = over.send(());
                    read_loop(&s, &mut reader, &stop, channel);
                }
                // A frame that does not open (another key, changed on
                // the way) or the peer leaving ends the channel both
                // ways, so the peer hears of it and the writer stops.
                let _ = closer.shutdown(Shutdown::Both);
                reader
            })
        };
        let r = match r {
            Ok(r) => r,
            Err(e) => {
                let _ = w.join();
                return self.unattached(&before, e);
            }
        };
        let chan = Chan {
            socket,
            stop,
            reader: r,
            writer: w,
            #[cfg(windows)]
            reading,
            number: channel,
            before,
            stopped: None,
        };
        *lock(&self.shared.chan) = Some(chan);
        Ok(())
    }

    /// A thread of a new channel did not start: `before` are again those to
    /// wait for.
    fn unattached(&self, before: &Mutex<Vec<Chan>>, e: io::Error) -> io::Result<()> {
        lock(&self.shared.out).open = false;
        self.put_back(std::mem::take(&mut *lock(before)));
        Err(e)
    }

    /// Has the next channel wait for `before`, from [`stop`].
    fn put_back(&self, mut before: Vec<Chan>) {
        let last = before.pop();
        if let Some(c) = &last {
            lock(&c.before).append(&mut before);
        }
        *lock(&self.shared.chan) = last;
    }

    /// A new connection to the peer came up and its file channel is being
    /// opened: copies queued from now on wait for it instead of failing for
    /// want of one, until [`Files::expected`]. The peer's clipboard changes
    /// are numbered anew, as after [`Files::detach`].
    pub fn expect(&self) {
        let _swap = lock(&self.shared.swap);
        lock(&self.shared.incoming).newest = None;
        lock(&self.shared.out).coming = true;
    }

    /// The channel of [`Files::expect`] was attached, or does not come: then
    /// the copies that waited for it are told as not sent, and the ids of
    /// the drags' among them returned.
    pub fn expected(&self) -> Vec<u64> {
        let s = &self.shared;
        let queued: Vec<(u64, bool)> = {
            let mut out = lock(&s.out);
            if !std::mem::take(&mut out.coming) || out.open {
                return Vec::new();
            }
            out.called_off.clear();
            out.queue.drain(..).map(|q| (q.id, q.drag)).collect()
        };
        not_sent_queued(s, &queued, "there is no file channel", Reason::NoChannel);
        let drags = queued.iter().filter(|(_, drag)| *drag);
        drags.map(|&(id, _)| id).collect()
    }

    /// Closes the file channel, calling off copies on their way both ways.
    /// Threads of it that do not end in [`CLOSE_WAIT`] are left behind, for
    /// good: nothing waits for them again.
    /// The peer's clipboard changes are numbered anew from now on: the
    /// next peer may be another run of it.
    pub fn detach(&self) {
        let _swap = lock(&self.shared.swap);
        close(&self.shared);
        lock(&self.shared.incoming).newest = None;
    }

    /// [`Files::detach`] as this program ends: the copies on their way are
    /// told as dropped for that ([`Reason::Quit`]), not as the connection
    /// lost. See [`quit_all`].
    pub fn quit(&self) {
        quit(&self.shared);
    }

    /// Whether there is a file channel that has not failed or closed.
    pub fn attached(&self) -> bool {
        lock(&self.shared.chan).is_some() && lock(&self.shared.out).open
    }

    /// Sends the files and folders at `paths` to the peer, calling off the
    /// copies for the clipboard queued and not offered yet (not a drag's).
    /// Those offered before go on: the peer calls them off as this one
    /// starts there, but one a paste reads (see [`replace_older`]). Returns
    /// at once with the id of the copy, `None` when there is no file
    /// channel; they are listed on a thread of their own, and read on the
    /// channel's.
    pub fn send(&self, paths: Vec<PathBuf>) -> Option<u64> {
        let id = new_id();
        self.queue(id, paths, false, None, None).then_some(id)
    }

    /// [`Files::send`] of the copy coming in through `feed` (from another
    /// peer), sent on while it still comes: see [`Outgoing::fed`]. Its
    /// last bytes go once it is in and checked; it is called off when it
    /// does not come in.
    pub fn send_fed(&self, feed: Arc<Feed>) -> Option<u64> {
        let id = new_id();
        let paths = again::top_paths(&feed);
        self.queue(id, paths, false, Some(feed), None).then_some(id)
    }

    /// [`Files::send`] as copy `id`, from [`copy_id`], for a drag: it calls
    /// off no other copy, and a newer clipboard change does not call it
    /// off. False when there is no file channel.
    pub fn send_as(&self, id: u64, paths: Vec<PathBuf>) -> bool {
        self.queue(id, paths, true, None, None)
    }

    /// Queues copy `id` of `paths`, a drag's when `drag`, sent from `feed`
    /// when there is one; false when there is no file channel. With `again`
    /// the copy cut off that goes again and its tries, this one among them:
    /// false when something newer was copied meanwhile.
    fn queue(
        &self,
        id: u64,
        paths: Vec<PathBuf>,
        drag: bool,
        feed: Option<Arc<Feed>>,
        again: Option<(u64, u32)>,
    ) -> bool {
        if drag {
            notice::hold_sent(id);
        }
        // Looked at under `out`, which the writer marks the channel gone
        // under as it takes what is queued: nothing queued after is left.
        let there = lock(&self.shared.chan).is_some();
        let hangs = self.shared.hangs_at(&paths);
        let stop = Arc::new(Told::default());
        let mut last = again::Last::new(id, paths.clone(), again.map_or(0, |(_, tries)| tries));
        if let Some(f) = &feed {
            last = last.from(f.clone());
        }
        let (from, what) = match feed {
            Some(f) => (vec![f.dir().to_path_buf()], Source::Fed(f)),
            None => {
                let mut from: Vec<_> = paths.iter().filter_map(|p| p.parent()).collect();
                from.dedup();
                let from = from.into_iter().map(Path::to_path_buf).collect();
                (
                    from,
                    Source::Listing {
                        _stop: Listing(stop.clone()),
                    },
                )
            }
        };
        let lists = matches!(what, Source::Listing { .. }).then(|| from.clone());
        let mut out = lock(&self.shared.out);
        if again.is_some_and(|(old, _)| out.last.as_ref().is_none_or(|l| l.id != old)) {
            return false;
        }
        let open = out.coming || there && out.open;
        if !drag {
            // For the channel that takes the place of the one that is gone.
            // One passed on is the caller's to send again.
            let waits = !open && !hangs && matches!(what, Source::Listing { .. });
            out.last = waits.then(|| {
                last.cut();
                last.clone()
            });
        }
        if !open || hangs {
            drop(out);
            let why = if open {
                note(&format!(
                    "files copied, but {LEFT_MAX} copies from there still hang; not sent"
                ));
                Reason::Failed(Fault::Listing(timed_out()))
            } else {
                note("files copied, but there is no file channel to the peer; not sent");
                Reason::NoChannel
            };
            if !drag {
                crate::files_not_shared(&paths);
            }
            self.shared.notice_for(id, Notice::NotSent { why });
            return false;
        }
        let mut replaced = Vec::new();
        // Taken under `out`, so that copies go out in the order of their
        // numbers.
        let seq = if drag {
            0
        } else {
            self.shared.changes.fetch_add(1, Ordering::Relaxed)
        };
        if !drag {
            out.clip = Some((id, crate::gate::files_fingerprint(&paths)));
            out.last = Some(last);
            // The copies for the clipboard before it not offered yet go
            // here; the peer never heard of them. Those offered go on: this
            // one's offer comes after theirs, and the peer calls them off
            // then unless a paste reads them.
            out.queue.retain(|q| {
                if q.drag {
                    return true;
                }
                replaced.push(q.id);
                false
            });
        }
        out.queue.push_back(Queued {
            id,
            drag,
            seq,
            from,
            what,
        });
        drop(out);
        if let Some(from) = lists {
            self.list(id, paths, from, stop);
        }
        self.shared.wake.notify_all();
        for old in replaced {
            self.shared.finished(&Finished::SendFailed {
                id: old,
                why: notice::WHY_REPLACED.into(),
            });
        }
        true
    }

    /// Lists `paths`, in the folders `from`, for copy `id`, queued already,
    /// on a thread of its own, until `stop`.
    fn list(&self, id: u64, paths: Vec<PathBuf>, from: Vec<PathBuf>, stop: Arc<Told>) {
        let (s, stopped) = (self.shared.clone(), stop.clone());
        let run = move || list_queued(&s, id, &paths, &stopped.stop);
        match self.shared.start("files-list", run) {
            Ok(thread) => lock(&self.shared.lists).push(Lists { thread, stop, from }),
            Err(e) => {
                let why = Fault::Listing(e.to_string());
                got_list(&self.shared, id, Err(Reason::Failed(why)));
            }
        }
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

    /// Whether copy `id`, coming in, is a drag's: its offer or the watcher
    /// said so.
    pub fn coming_drag(&self, id: u64) -> bool {
        lock(&self.shared.incoming).find(id).is_some_and(|t| t.drag)
    }

    /// The folder copy `id` is received into.
    pub fn dir_of(&self, id: u64) -> PathBuf {
        self.shared.root.join(dir_name(id))
    }

    /// A newer clipboard change of something other than files, numbered
    /// `seq` (see [`Files::with_changes`]): calls off the copies for the
    /// clipboard queued and not offered yet (not a drag's), without a word
    /// to the peer, which never heard of them. Those offered go on: the
    /// peer is told of the change after their offers, and calls them off
    /// but one a paste reads already, which comes in whole (see
    /// [`clip_changed`]).
    pub fn cancel_outgoing(&self, seq: u32) {
        let mut drags = Vec::new();
        let pending = {
            let mut out = lock(&self.shared.out);
            out.last = None;
            let mut pending = Vec::new();
            out.queue.retain(|q| {
                if q.drag {
                    drags.push(q.id);
                    return true;
                }
                pending.push(q.id);
                false
            });
            if out.active.iter().any(|a| !a.drag && a.stop.is_none()) {
                out.clip_changed = Some(out.clip_changed.map_or(seq, |c| c.max(seq)));
            }
            pending
        };
        self.shared.wake.notify_all();
        for id in drags {
            note(&format!(
                "copy {id:016x} is a drag's: a newer clipboard change leaves it"
            ));
        }
        for id in pending {
            self.shared.finished(&Finished::SendFailed {
                id,
                why: WHY_CALLED_OFF.into(),
            });
        }
    }

    /// Calls off copy `id` if it is being sent or about to be, whatever it
    /// is for.
    pub fn cancel_sending(&self, id: u64) {
        self.call_off(|current, _| current == id);
    }

    /// Calls off the copies being sent or about to be of which `which` says
    /// so, from their id and whether they are a drag's.
    fn call_off(&self, mut which: impl FnMut(u64, bool) -> bool) {
        let mut out = lock(&self.shared.out);
        let mut pending = Vec::new();
        let mut drags = Vec::new();
        out.queue.retain(|q| {
            if !which(q.id, q.drag) {
                return true;
            }
            pending.push(q.id);
            if q.drag {
                drags.push(q.id);
            }
            false
        });
        out.called_off.append(&mut drags);
        for a in out.active.iter_mut() {
            if a.stop.is_none() && which(a.id, a.drag) {
                a.stop = Some(Stop::Off(WHY_CALLED_OFF));
            }
        }
        drop(out);
        self.shared.wake.notify_all();
        // A copy being sent says so itself when it stops.
        for id in pending {
            self.shared.finished(&Finished::SendFailed {
                id,
                why: WHY_CALLED_OFF.into(),
            });
        }
    }

    /// Whether `deliver` has a clipboard to put received copies on, from the
    /// next copy on; there is to begin with. Without one, a copy offered for
    /// the clipboard is refused as soon as it is offered, its folder made and
    /// gone again, and the user told why ([`Reason::NoClipboard`]): a copy
    /// nothing can paste is not worth its bytes. A drag's (its offer says
    /// so) still comes in.
    pub fn set_clipboard(&self, there: bool) {
        self.shared.clipboard.store(there, Ordering::Release);
    }

    /// While `paced`, the copies sent go at most [`pace::SHARE`] of the
    /// speed the channel was found to carry, and wait once they queue on
    /// their way ([`pace::Way`]), so they do not fill the queue the
    /// cursor and keys wait in on their way to the peer (see [`pace`]); as
    /// fast as they can otherwise.
    pub fn set_paced(&self, paced: bool) {
        self.shared.paced.store(paced, Ordering::Release);
    }

    /// While paced, the copies sent also go at most their share of `link`
    /// together with those of the other channels that go through it (a
    /// server's to each client), from the next channel on.
    pub fn pace_with(&self, link: Arc<LinkPace>) {
        *lock(&self.shared.link) = Some(link);
    }

    /// While copy `id` is queued or not all written to the channel: a count
    /// that grows as it gets on (see [`Active::moved`]).
    pub fn sending(&self, id: u64) -> Option<u64> {
        let out = lock(&self.shared.out);
        match out.active.iter().find(|a| a.id == id) {
            Some(a) => Some(a.moved),
            None => out.queue.iter().any(|q| q.id == id).then_some(0),
        }
    }

    /// Whether the copies sent are paced ([`Files::set_paced`]).
    pub fn paced(&self) -> bool {
        self.shared.paced.load(Ordering::Acquire)
    }

    /// Puts copies on `paste` as soon as they start coming in, from the next
    /// one on; with `None`, once they are in (through `deliver`).
    pub fn paste_to(&self, paste: Option<Arc<dyn Paste>>) {
        *lock(&self.shared.paste) = paste;
    }

    /// A newer clipboard change: drops the copies being received with their
    /// folders, but a drag's and one a paste reads already, which comes in
    /// whole and stays off the clipboard, and has the peer stop sending
    /// them. Returns at once: the folders are removed on another thread.
    pub fn cancel_incoming(&self) {
        clip_changed(&self.shared, None, "a newer clipboard change");
    }

    /// The peer's clipboard change `seq` came on the control channel
    /// (`ClipOffer`): false when a newer change of the peer came before it
    /// (a copy of files, or a `Msg::FileClipChange`), and it is to be
    /// dropped. Else it is the newest, and [`Files::cancel_incoming`] for
    /// the copies the peer offered before it; those offered after it go on.
    pub fn peer_change(&self, seq: u32) -> bool {
        peer_changed(
            &self.shared,
            seq,
            "a newer clipboard change on the peer",
            None,
        )
    }

    /// Drops copy `id` with its folder if it is being received, whatever it
    /// is for, and has the peer stop sending it; the other copies coming
    /// in go on. Returns at once, as [`Files::cancel_incoming`].
    pub fn cancel_copy(&self, id: u64) {
        drop_copy(&self.shared, id);
    }

    /// What of a local clipboard change goes to the peer as `ClipOffer`: a
    /// file list is sent as files here, and `None` returned; anything else
    /// is returned with the `seq` it takes (see [`Files::with_changes`]).
    /// Either calls off copies on their way for the clipboard (it is newer;
    /// a drag's and one a paste reads go on).
    pub fn route(&self, formats: Formats) -> Option<(u32, Formats)> {
        if let Some(paths) = files_of(&formats) {
            self.cancel_incoming();
            self.send(paths);
            return None;
        }
        let seq = self.shared.changes.fetch_add(1, Ordering::Relaxed);
        self.cancel_outgoing(seq);
        self.cancel_incoming();
        Some((seq, without_files(formats)))
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        self.detach();
    }
}

/// The copies of every [`Files`] of this process still going: queued or
/// being sent, and being received (also those offered that wait for their
/// turn on the sender). What quitting now would cut off.
pub fn copies_going() -> usize {
    let all: Vec<Arc<Shared>> = lock(&ALL).iter().filter_map(Weak::upgrade).collect();
    all.iter().map(|s| going_in(s)).sum()
}

fn going_in(s: &Shared) -> usize {
    let sending = {
        let out = lock(&s.out);
        out.queue.len() + out.active.len()
    };
    sending + lock(&s.incoming).copies.len()
}

/// [`Files::quit`] of every [`Files`] of this process: for the program
/// ending by the user's word, before it goes. Every one, also those of
/// another server or client in the same process (tests).
pub fn quit_all() {
    let all: Vec<Arc<Shared>> = lock(&ALL).iter().filter_map(Weak::upgrade).collect();
    for s in all {
        quit(&s);
    }
}

fn quit(s: &Shared) {
    s.quitting.store(true, Ordering::Release);
    let _swap = lock(&s.swap);
    close(s);
}

/// Closes the file channel of `s` and waits for its threads, up to
/// [`CLOSE_WAIT`], for a caller holding `swap`.
fn close(s: &Shared) {
    lock(&s.out).coming = false;
    let before = Mutex::new(stop(s));
    wait_ended(s, &before, &AtomicBool::new(false));
    drop_incoming(s, |_, _| true);
}

/// Waits for the channels `before`, stopped with [`stop`], to end, each up
/// to [`CLOSE_WAIT`] from its stop, and drops what they leave behind, before
/// anything of a channel after them. Gives up, returning false, when
/// `stopped`: whoever set that waits for them itself.
fn wait_ended(s: &Shared, before: &Mutex<Vec<Chan>>, stopped: &AtomicBool) -> bool {
    loop {
        {
            let mut before = lock(before);
            for c in before.extract_if(.., |c| c.is_finished() || c.overdue()) {
                if c.is_finished() {
                    ended(s, c);
                } else {
                    leave(s, c);
                }
            }
            if stopped.load(Ordering::Acquire) {
                return false;
            }
            if before.is_empty() {
                return true;
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Drops what channel `c`, whose threads ended, leaves behind.
fn ended(s: &Shared, c: Chan) {
    c.join();
    // Refused of the copies that came over it: the next channel's peer is
    // not to hear of them.
    {
        let mut out = lock(&s.out);
        out.refuse.clear();
        out.came_in.clear();
        out.clip_changed = None;
    }
    drop_incoming(s, |_, _| true);
}

/// Leaves channel `c` behind, whose threads did not end in time: its copies
/// end now, and what its threads still do is their own. They find that as
/// they get on ([`Out::past`]), and end without touching anything.
fn leave(s: &Shared, c: Chan) {
    note(&format!(
        "file channel: its threads did not end in {} s; left to end by themselves",
        CLOSE_WAIT.as_secs()
    ));
    let sending = {
        let mut out = lock(&s.out);
        out.past = out.past.max(c.number);
        out.refuse.clear();
        out.came_in.clear();
        out.clip_changed = None;
        std::mem::take(&mut out.active)
    };
    {
        let mut st = lock(&s.incoming);
        st.past = st.past.max(c.number);
    }
    drop_incoming(s, |_, _| true);
    let ids: Vec<(u64, bool)> = sending.iter().map(|a| (a.id, a.drag)).collect();
    let (why, reason) = if s.quitting.load(Ordering::Acquire) {
        (WHY_QUIT, Reason::Quit)
    } else {
        (WHY_CLOSED, Reason::ConnectionLost)
    };
    not_sent_queued(s, &ids, why, reason);
    lock(&s.left).push(Left {
        reader: c.reader,
        writer: c.writer,
        from: sending.into_iter().flat_map(|a| a.from).collect(),
    });
}

/// What a test has a thread run for a copy, given its id.
#[cfg(test)]
type Hook = Box<dyn FnMut(u64) + Send>;

/// Runs `hook` for copy `id`, not locked meanwhile: it may hold this thread
/// up.
#[cfg(test)]
fn run_hook(hook: &Mutex<Option<Box<dyn FnMut(u64) + Send>>>, id: u64) {
    let taken = lock(hook).take();
    if let Some(mut f) = taken {
        f(id);
        lock(hook).get_or_insert(f);
    }
}

/// What the system says of something that took too long.
fn timed_out() -> String {
    io::Error::from(io::ErrorKind::TimedOut).to_string()
}

/// Has the file channel of `s` end, if it has one, and returns it to wait
/// for with [`wait_ended`], after those it waited for itself; the copies
/// queued for it go with it, but not those waiting for the one expected
/// ([`Files::expect`]). For a caller holding `swap`.
fn stop(s: &Shared) -> Vec<Chan> {
    let mut old = lock(&s.chan).take();
    if let Some(c) = &mut old {
        c.stopped.get_or_insert_with(Instant::now);
        {
            // Under the lock the writer checks `stop` with, so it cannot
            // miss the wake-up.
            let mut out = lock(&s.out);
            out.open = false;
            out.channel_gone();
            // Its threads, should they end late, find it is not theirs any
            // more.
            out.channel += 1;
            c.stop.store(true, Ordering::Release);
        }
        s.wake.notify_all();
        // The read thread may wait for the clipboard to take a copy.
        if let Some(a) = lock(&s.asking).take() {
            a.give_up();
        }
        c.stop();
    }
    // Copies the writer never took go with the channel: say so, or
    // whoever waits for them waits for nothing.
    let queued: Vec<(u64, bool)> = {
        let mut out = lock(&s.out);
        out.refuse.clear();
        out.came_in.clear();
        out.clip_changed = None;
        if out.coming {
            Vec::new()
        } else {
            out.called_off.clear();
            out.queue.drain(..).map(|q| (q.id, q.drag)).collect()
        }
    };
    let (why, reason) = if s.quitting.load(Ordering::Acquire) {
        (WHY_QUIT, Reason::Quit)
    } else {
        (WHY_CLOSED, Reason::ConnectionLost)
    };
    not_sent_queued(s, &queued, why, reason);
    let Some(c) = old else {
        return Vec::new();
    };
    let mut all = std::mem::take(&mut *lock(&c.before));
    all.push(c);
    all
}

/// Says that the copies `queued` (their ids, and whether a drag's), taken
/// off the queue, are not sent.
fn not_sent_queued(s: &Shared, queued: &[(u64, bool)], why: &str, reason: Reason) {
    for &(id, _) in queued {
        note(&format!("copy {id:016x} not sent: {why}"));
        s.finished(&Finished::SendFailed {
            id,
            why: why.into(),
        });
    }
    s.not_sent_all(queued, reason);
}

/// Drops copy `id` with its folder if `s` receives it, and tells the peer,
/// which stops sending it.
fn drop_copy(s: &Shared, id: u64) {
    for id in drop_incoming(s, |t, _| t.id == id) {
        s.refuse(id);
    }
}

/// Drops the copies `s` receives of which `pick` says so; returns their ids.
fn drop_incoming(s: &Shared, mut pick: impl FnMut(&Taking, &mut Pasting) -> bool) -> Vec<u64> {
    let dropped: Vec<Taking> = {
        let mut st = lock(&s.incoming);
        let mut pasting = lock(&s.pasting);
        let mut dropped = Vec::new();
        let mut i = 0;
        while i < st.copies.len() {
            if pick(&st.copies[i], &mut pasting) {
                dropped.push(st.copies.remove(i));
            } else {
                i += 1;
            }
        }
        dropped
    };
    let mut ids = Vec::with_capacity(dropped.len());
    for t in dropped {
        note(&format!("copy {:016x} called off", t.id));
        s.not_received(t.id, Reason::CalledOff);
        ids.push(t.id);
        // When the read thread has the copy out, it removes the folder
        // itself once it finds the copy gone.
        if let Some(inc) = t.inc {
            discard(inc);
        }
    }
    ids
}

/// Removes the copy folders `dirs` on a thread of their own, so that a
/// large one does not hold up the caller (the read thread); in place if no
/// thread can be started.
fn remove_later(dirs: Vec<PathBuf>) {
    if dirs.is_empty() {
        return;
    }
    let slot = Arc::new(Mutex::new(dirs));
    let theirs = slot.clone();
    let spawned = thread::Builder::new()
        .name("files-rm".into())
        .spawn(move || {
            for d in std::mem::take(&mut *lock(&theirs)) {
                transfer::remove_dir(&d);
            }
        });
    if spawned.is_err() {
        for d in std::mem::take(&mut *lock(&slot)) {
            transfer::remove_dir(&d);
        }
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

/// Calls off what is pending on the socket handle `socket` (Windows): a
/// read blocked in it ends with an error.
#[cfg(windows)]
fn cancel_reads(socket: std::os::windows::io::RawSocket) {
    use windows_sys::Win32::System::IO::CancelIoEx;
    // SAFETY: the handle is the read thread's, open until it is joined
    // after this call; no OVERLAPPED is named, so all of its I/O goes.
    unsafe { CancelIoEx(socket as _, std::ptr::null()) };
}

/// Reads channel number `channel` ([`Out::channel`]) until it ends.
fn read_loop(s: &Shared, reader: &mut ConnReader, stop: &AtomicBool, channel: u64) {
    let mut joiner = transfer::Joiner::default();
    // A frame that failed authentication: the copies coming in are told
    // as damaged on the way, not as a lost connection.
    let mut damaged = false;
    loop {
        let msg = match reader.recv() {
            Ok(m) => m,
            Err(e) => {
                damaged = matches!(e, proto::ProtoError::Decrypt);
                if !stop.load(Ordering::Acquire) {
                    if damaged {
                        note(&format!("file channel closed: {e}: {WHY_DAMAGED}"));
                    } else {
                        note(&format!("file channel closed: {e}"));
                    }
                }
                break;
            }
        };
        if stop.load(Ordering::Acquire) && s.left_behind(channel) {
            return;
        }
        let (msg, over) = match msg {
            Msg::FileOfferMore {
                transfer_id, files, ..
            } => {
                joiner.more(transfer_id, files);
                continue;
            }
            Msg::FileMetas { transfer_id, metas } => {
                joiner.metas(transfer_id, metas);
                continue;
            }
            Msg::ClipAck { len } => {
                let mut out = lock(&s.out);
                if len & proto::FILES_SAY_IN != 0 {
                    out.says = out.says.max(channel);
                }
                if len & proto::FILES_TAKE_METAS != 0 {
                    out.metas = out.metas.max(channel);
                    drop(out);
                    s.wake.notify_all();
                }
                continue;
            }
            Msg::FileOffer {
                transfer_id,
                drag,
                seq,
                files,
            } => {
                let (files, over) = joiner.join(transfer_id, files);
                (
                    Msg::FileOffer {
                        transfer_id,
                        drag,
                        seq,
                        files,
                    },
                    over,
                )
            }
            m => (m, None),
        };
        match msg {
            Msg::FileOffer {
                transfer_id, files, ..
            } if files.is_empty() => {
                joiner.take_metas(transfer_id);
                if !s.refused_by_peer(transfer_id) {
                    called_off_by_peer(s, transfer_id);
                }
            }
            Msg::FileOffer {
                transfer_id,
                drag,
                seq,
                files,
            } => {
                let metas = joiner.take_metas(transfer_id);
                offered(s, transfer_id, drag, seq, (&files, &metas), over, stop)
            }
            Msg::FileChunk {
                transfer_id,
                index,
                offset,
                data,
            } => piece(s, transfer_id, index, offset, data, stop),
            Msg::FileDone {
                transfer_id,
                sha256,
            } => {
                if !s.is_there(transfer_id) {
                    done(s, transfer_id, sha256, channel);
                }
            }
            Msg::FileClipChange { seq } => {
                let change = "a newer clipboard change on the peer";
                if !peer_changed(s, seq, change, Some(stop)) {
                    note(&format!(
                        "clipboard change {seq} of the peer: a newer one came first; left"
                    ));
                }
            }
            Msg::Bye => break,
            #[cfg(test)]
            Msg::Ping { .. } => {
                s.pings.fetch_add(1, Ordering::AcqRel);
            }
            other => note(&ignored(&other)),
        }
    }
    // The channel is gone both ways: the writer stops, and copies queued
    // from now on are not.
    {
        let mut out = lock(&s.out);
        if out.channel == channel {
            out.open = false;
            out.channel_gone();
        }
        stop.store(true, Ordering::Release);
    }
    s.wake.notify_all();
    let left = {
        let mut st = lock(&s.incoming);
        if channel <= st.past {
            return;
        }
        std::mem::take(&mut st.copies)
    };
    let why = match s.closing() {
        Reason::ConnectionLost if damaged => Reason::Damaged,
        why => why,
    };
    for t in left {
        note(&format!("copy {:016x} not received: {why}", t.id));
        if let Some(inc) = t.inc {
            inc.abort();
        }
        s.not_received(t.id, why.clone());
    }
}

/// The peer's clipboard change `seq`, `change`: false, and nothing done,
/// when a newer one of the peer came before it. Else it is the newest, and
/// the copies the peer offered before it go as for [`clip_changed`].
/// One that came over a channel closed meanwhile (`stop`) is no longer the
/// peer's.
fn peer_changed(s: &Shared, seq: u32, change: &str, stop: Option<&AtomicBool>) -> bool {
    {
        let mut st = lock(&s.incoming);
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return true;
        }
        if !st.newer(seq) {
            return false;
        }
    }
    clip_changed(s, Some(seq), change);
    true
}

/// A newer clipboard change, `change` (here, or on the peer: before it, the
/// copies the peer offered numbered before `before`): drops the copies being
/// received but a drag's and one a paste reads already, and has the peer
/// stop sending them. One a paste reads comes in whole, no longer what the
/// clipboard holds.
fn clip_changed(s: &Shared, before: Option<u32>, change: &str) {
    lock(&s.out).last = None;
    // Noted once the locks `drop_incoming` holds are let go of.
    let mut said = Vec::new();
    let dropped = drop_incoming(s, |t, pasting| {
        if before.is_some_and(|b| t.seq >= b) {
            return false;
        }
        if t.drag {
            said.push(format!(
                "copy {:016x} is a drag's: {change} leaves it",
                t.id
            ));
            return false;
        }
        if pasting.read(t.id) {
            said.push(format!(
                "copy {:016x} is being pasted: {change} leaves it",
                t.id
            ));
            pasting.passed(t.id);
            return false;
        }
        true
    });
    said.iter().for_each(|m| note(m));
    for id in dropped {
        s.refuse(id);
    }
}

/// An empty `FileOffer` of copy `id` the peer sends: it called the copy
/// off. The other copies coming in go on.
fn called_off_by_peer(s: &Shared, id: u64) {
    let taken = {
        let mut st = lock(&s.incoming);
        let i = st.copies.iter().position(|t| t.id == id);
        i.map(|i| st.copies.remove(i))
    };
    note(&format!("copy {id:016x} {WHY_PEER_CALLED_OFF}"));
    // Also one not coming in: dropped here already, or called off before
    // its offer went, which a drop may wait for.
    if let Some(inc) = taken.and_then(|t| t.inc) {
        inc.abort();
    }
    s.not_received(id, Reason::of(WHY_PEER_CALLED_OFF));
}

/// The entries of offer `files`, and the bytes their names take in it.
fn listed(files: &[(String, u64)]) -> (usize, usize) {
    let names = files.iter().map(|(n, _)| list::wire_len(n)).sum();
    (files.len(), names)
}

/// The offer of copy `id`, a drag's when `drag`, else clipboard change
/// `seq` of the peer: it starts coming in, beside the copies coming in
/// already, if there is room for it and they are not too many (see
/// [`In::crowded`]); refused for `over` when its parts went past the limits
/// of one offer (see [`transfer::Joiner`]), and one for the clipboard when
/// a newer change of the peer came before it. What the peer said of the
/// entries comes with `files`.
fn offered(
    s: &Shared,
    id: u64,
    drag: bool,
    seq: u32,
    (files, metas): (&[(String, u64)], &[meta::FileMeta]),
    over: Option<Reason>,
    stop: &AtomicBool,
) {
    let hangs = s.hangs(|l| !l.reader.is_finished());
    // Taken in under the lock as starting, so a call-off finds it; its
    // folder is made outside.
    let (serial, others, prev, again, over) = {
        let mut st = lock(&s.incoming);
        if stop.load(Ordering::Acquire) {
            // The channel closed meanwhile: it does not come, and its number
            // says nothing of the next peer's changes.
            drop(st);
            s.not_received(id, s.closing());
            return;
        }
        if !drag && !st.newer(seq) {
            drop(st);
            note(&format!(
                "copy {id:016x} is clipboard change {seq} of the peer, older than one that came first: refused"
            ));
            s.refuse(id);
            s.not_received(id, Reason::of(notice::WHY_REPLACED));
            return;
        }
        let again = st.copies.iter().position(|t| t.id == id);
        let again = again.map(|i| st.copies.remove(i));
        let over = over
            .or_else(|| st.crowded(files))
            .or_else(|| hangs.then(|| Reason::Failed(Fault::Making(s.root.clone(), timed_out()))));
        st.serials += 1;
        let serial = st.serials;
        if st.begun.len() == SENT_KEPT {
            st.begun.pop_front();
        }
        st.begun.push_back((id, serial));
        let others = st.others_left(id);
        st.copies.push(Taking {
            drag,
            ..Taking::starting(id, serial, seq, files)
        });
        if !drag {
            st.clip = Some((id, true));
        }
        // Those kept for the clipboard stay until this one is there.
        (serial, others, std::mem::take(&mut st.dropped), again, over)
    };
    if !drag {
        // Newer than what went to the peer.
        lock(&s.out).last = None;
    }
    // Offered again: what came of it before goes.
    if let Some(inc) = again.and_then(|t| t.inc) {
        note(&format!("copy {id:016x} offered again"));
        inc.abort();
    }
    remove_later(prev.iter().map(|p| s.root.join(dir_name(*p))).collect());
    let started = match over {
        Some(why) => Err(why),
        None => s
            .admit(files, others)
            .and_then(|_| Incoming::start(&s.root, id, files).map_err(Reason::from))
            .map(|inc| inc.with_metas(metas)),
    };
    let mut st = lock(&s.incoming);
    let Some(i) = st.position(id, serial) else {
        // Called off meanwhile, and told so.
        drop(st);
        if let Ok(inc) = started {
            inc.abort();
        }
        return;
    };
    let inc = match started {
        Ok(inc) => inc,
        Err(why) => {
            st.copies.remove(i);
            drop(st);
            note(&format!("copy {id:016x} refused: {why}"));
            s.refuse(id);
            s.not_received(id, why);
            return;
        }
    };
    let (_, total) = inc.progress();
    let (items, entries) = (inc.items(), Arc::<[Entry]>::from(inc.entries()));
    let renamed = inc.renamed();
    let t = &mut st.copies[i];
    t.items = items;
    t.entries = entries.clone();
    t.total = total;
    t.told = Instant::now();
    t.inc = Some(inc);
    drop(st);
    note(&format!(
        "receiving copy {id:016x}: {} entries, {}",
        entries.len(),
        mib(total)
    ));
    // Its offer says whether it is a drag's, also when the drag's
    // `DragFiles` comes after it; the watcher may know it too.
    let known = s.finished(&Finished::Receiving {
        id,
        entries: entries.clone(),
        got: 0,
        total,
    });
    if lock(&s.incoming).position(id, serial).is_none() {
        // Called off meanwhile, and told so.
        return;
    }
    let drag = drag || known;
    if !drag && !s.clipboard.load(Ordering::Acquire) {
        let t = {
            let mut st = lock(&s.incoming);
            st.position(id, serial).map(|i| st.copies.remove(i))
        };
        // Else called off meanwhile, and told so.
        if let Some(t) = t {
            note(&format!("copy {id:016x} refused: {}", Reason::NoClipboard));
            if let Some(inc) = t.inc {
                inc.abort();
            }
            s.refuse(id);
            s.not_received(id, Reason::NoClipboard);
        }
        return;
    }
    if drag {
        notice::hold_drag(id);
    }
    if renamed > 0 {
        note(&format!("copy {id:016x}: {renamed} renamed to fit here"));
        s.notice_for(
            id,
            Notice::Renamed {
                renamed,
                left_out: 0,
            },
        );
    }
    s.notice(Notice::Receiving {
        id,
        items,
        got: 0,
        total,
    });
    s.coming(id, &entries, drag, stop);
    if !drag {
        replace_older(s, id, serial);
    }
}

/// Copy `id`, numbered `serial`, is a newer copy of the peer's for the
/// clipboard, now on it: the copies for the clipboard offered before it go,
/// as on the sender, but one a paste reads already, which comes in whole
/// and stays off the clipboard. The peer stops sending those that go.
fn replace_older(s: &Shared, id: u64, serial: u64) {
    // Noted once the locks `drop_incoming` holds are let go of.
    let mut said = Vec::new();
    let dropped = drop_incoming(s, |t, pasting| {
        if t.id == id || t.serial > serial || t.drag {
            return false;
        }
        if pasting.read(t.id) {
            said.push(format!(
                "copy {:016x} is being pasted: newer copy {id:016x} leaves it to come in whole",
                t.id
            ));
            return false;
        }
        said.push(format!(
            "copy {:016x} {} {id:016x}",
            t.id,
            notice::WHY_REPLACED
        ));
        true
    });
    said.iter().for_each(|m| note(m));
    for old in dropped {
        s.refuse(old);
    }
}

/// Whether a piece that could not open its file for too many open files,
/// tried since `since`, is tried again: until [`STALL`], and not once the
/// channel closes (`stop`).
fn waits_for_room(since: Instant, stop: &AtomicBool) -> bool {
    since.elapsed() < STALL && !stop.load(Ordering::Acquire)
}

/// A piece of copy `id`, written if the copy is coming in. Waiting for
/// room to open a file, it gives up once the channel closes (`stop`).
fn piece(s: &Shared, id: u64, index: u32, offset: u64, mut data: Vec<u8>, stop: &AtomicBool) {
    let (mut inc, serial, check, others) = {
        let mut st = lock(&s.incoming);
        let others = st.others_left(id);
        let Some(t) = st.copies.iter_mut().find(|t| t.id == id) else {
            return;
        };
        let Some(inc) = t.inc.take() else {
            return;
        };
        t.unchecked += data.len() as u64;
        let check = t.unchecked >= space::CHECK_EVERY;
        if check {
            t.unchecked = 0;
        }
        (inc, t.serial, check, others)
    };
    let mut written = inc.push(index, offset, &mut data);
    let since = Instant::now();
    if written.is_err() && inc.busy() {
        note(&format!(
            "copy {id:016x} waits: too many files open to make its next one"
        ));
    }
    while written.is_err() && inc.busy() && waits_for_room(since, stop) {
        // The other copies close theirs (they open them again with their
        // next piece), else something else of the program holds them.
        lock(&s.incoming)
            .copies
            .iter_mut()
            .filter_map(|t| t.inc.as_mut())
            .for_each(Incoming::rest);
        written = inc.push(index, offset, &mut data);
        if written.is_err() && inc.busy() {
            thread::sleep(transfer::WAIT);
            written = inc.push(index, offset, &mut data);
        }
    }
    if written.is_err() && inc.busy() && stop.load(Ordering::Acquire) {
        let mut st = lock(&s.incoming);
        match st.position(id, serial) {
            Some(i) => st.copies[i].inc = Some(inc),
            None => {
                let again = st.begun_since(id, serial);
                drop(st);
                if !again {
                    inc.abort();
                }
            }
        }
        return;
    }
    let mut written = written.map_err(Reason::from);
    if written.is_ok() && check {
        let (got, total) = inc.progress();
        written = s.still_fits(got, total, others);
    }
    #[cfg(test)]
    run_hook(&s.after_write, id);
    let mut st = lock(&s.incoming);
    let Some(i) = st.position(id, serial) else {
        // Called off while being written: its folder is ours to remove,
        // now that nothing writes to it, unless the same copy came again
        // while this thread hung.
        let again = st.begun_since(id, serial);
        drop(st);
        if !again {
            inc.abort();
        }
        return;
    };
    if let Err(why) = written {
        st.copies.remove(i);
        drop(st);
        note(&format!("copy {id:016x} dropped: {why}"));
        inc.abort();
        s.refuse(id);
        s.not_received(id, why);
        return;
    }
    let (got, total) = inc.progress();
    let t = &mut st.copies[i];
    t.inc = Some(inc);
    t.got = got;
    let logged = t.logged.passed(got, total);
    let tell = t.told.elapsed() >= PROGRESS_EVERY;
    if tell {
        t.told = Instant::now();
    }
    let (items, entries) = (t.items, t.entries.clone());
    let mut told = Vec::new();
    if tell {
        told.push((id, items, entries, got, total));
    }
    // While pieces come, every copy offered is going, also one that waits
    // for its turn on the sender: tell it, so that nothing waiting for it
    // gives up on it as stalled.
    if st.swept.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
        st.swept = Some(Instant::now());
        for t in st.copies.iter_mut() {
            if t.id != id && !t.entries.is_empty() && t.told.elapsed() >= PROGRESS_EVERY {
                t.told = Instant::now();
                told.push((t.id, t.items, t.entries.clone(), t.got, t.total));
            }
        }
    }
    drop(st);
    if logged {
        note(&format!("copy {id:016x}: {} of {}", mib(got), mib(total)));
    }
    for (id, items, entries, got, total) in told {
        s.notice(Notice::Receiving {
            id,
            items,
            got,
            total,
        });
        let drag = s.finished(&Finished::Receiving {
            id,
            entries,
            got,
            total,
        });
        s.part(id, drag);
    }
}

/// The end of copy `id`: checked, and put where it goes.
fn done(s: &Shared, id: u64, sha256: [u8; 32], channel: u64) {
    let (inc, serial) = {
        let mut st = lock(&s.incoming);
        let Some(t) = st.copies.iter_mut().find(|t| t.id == id) else {
            return;
        };
        let Some(inc) = t.inc.take() else {
            return;
        };
        (inc, t.serial)
    };
    let (_, total) = inc.progress();
    let finished = inc.finish(sha256);
    let mut st = lock(&s.incoming);
    let Some(i) = st.position(id, serial) else {
        // Called off while it was checked, and told so; a copy that failed
        // the check is removed already.
        let again = st.begun_since(id, serial);
        drop(st);
        if finished.is_ok() && !again {
            transfer::remove_dir(&s.root.join(dir_name(id)));
        }
        return;
    };
    let drag = st.copies.remove(i).drag;
    let paths = match finished {
        Ok(paths) => paths,
        Err(e) => {
            drop(st);
            note(&format!("copy {id:016x} dropped: {e}"));
            s.refuse(id);
            s.not_received(id, Reason::from(e));
            return;
        }
    };
    st.dropped.push(id);
    drop(st);
    let taken = s.finished(&Finished::Received {
        id,
        paths: paths.clone(),
    });
    if s.left_behind(channel) {
        // What was copied since is not to be replaced.
        note(&format!("copy {id:016x} received too late: left"));
        return;
    }
    if !drag {
        let copy = again::CameIn { id, sha256 };
        lock(&s.incoming).came_in = Some(copy);
        s.say_in(copy);
    }
    // Checked: a paste reading it gets its last bytes.
    let (landed, pasted) = {
        let mut p = lock(&s.pasting);
        let read = p.read(id);
        (p.received(id, taken), read)
    };
    let pasted = pasted && matches!(landed, Landed::On | Landed::Replaced);
    let dir = s.root.join(dir_name(id));
    stream::given_up(&dir);
    // Put on the clipboard as it came, its folder goes once the clipboard
    // no longer holds it and no paste reads it: the feed keeps it till
    // then. One replaced there while it came is held by its paste alone.
    // One the watcher took is the drop's.
    if !taken && matches!(landed, Landed::On | Landed::Replaced) {
        lock(&s.incoming).dropped.retain(|l| *l != id);
        transfer::remove_dir(&dir);
    }
    if landed == Landed::TakeOff {
        s.withdraw(id);
    }
    if taken {
        note(&format!(
            "copy {id:016x} received, SHA-256 matches: {} item(s) taken by the file drag",
            paths.len()
        ));
    } else if landed == Landed::Replaced {
        note(&format!(
            "copy {id:016x} received, SHA-256 matches: {} item(s) kept for the paste reading it, not put on the clipboard",
            paths.len()
        ));
    } else if landed == Landed::On {
        note(&format!(
            "copy {id:016x} received, SHA-256 matches: {} item(s) on the clipboard since it began",
            paths.len()
        ));
    } else {
        note(&format!(
            "copy {id:016x} received, SHA-256 matches: {} item(s) on the clipboard",
            paths.len()
        ));
        let before = lock(&s.incoming).keep(id, total);
        (s.deliver)(vec![(MIME_FILES.to_owned(), uri_list(&paths))]);
        remove_later(before.iter().map(|p| s.root.join(dir_name(*p))).collect());
    }
    s.notice(Notice::Received {
        id,
        items: paths.len(),
        total,
        dropped: taken,
        pasted,
    });
}

/// A copy the writer has: offered at once, its pieces sent once it has a
/// slot ([`Slots`]; a small one, one of [`SMALL_AT_ONCE`]).
struct Going {
    out: Outgoing,
    total: u64,
    /// Smaller than [`SMALL`].
    small: bool,
    /// Has a slot: its pieces go.
    running: bool,
    /// See [`Active::moved`].
    moved: u64,
    /// Could not open a file for too many open files: tries again then.
    retry: Option<Instant>,
    logged: Tenths,
    started: Instant,
}

/// A change of the copies sent at once, with the speed of all of them in
/// the window before and in the one that ended (bytes a second).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Change {
    from: usize,
    to: usize,
    before: f64,
    after: f64,
}

/// How many copies (not small ones) are sent at once. While copies wait
/// for a slot, one more is tried every [`PACE_EVERY`] and kept only when
/// all of them then go at least [`PACE_GAIN`] faster; a try that does not
/// pay is taken back, and the next waits a few windows. None is tried
/// while the channel is full most of the time (the link or the receiver
/// writing to its disk holds the copies up, not their number), and too many
/// open files lowers the most there may be.
struct Slots {
    now: usize,
    /// The most there may be, lowered when files could not be opened.
    ceiling: usize,
    /// The number before the one being tried, and the speed with it.
    trying: Option<(usize, f64)>,
    /// Windows left before the next try.
    rest: u32,
    since: Instant,
    bytes: u64,
    /// Time spent waiting for the channel to take pieces.
    blocked: Duration,
    /// The speed of the window before.
    last: f64,
}

impl Slots {
    fn new(at: Instant) -> Slots {
        Slots {
            now: COPIES_START,
            ceiling: COPIES_MAX,
            trying: None,
            rest: 0,
            since: at,
            bytes: 0,
            blocked: Duration::ZERO,
            last: 0.0,
        }
    }

    /// `n` bytes went out; the channel took `blocked` to take them.
    fn sent(&mut self, n: u64, blocked: Duration) {
        self.bytes += n;
        self.blocked += blocked;
    }

    /// A copy could not open a file for too many open files while
    /// `running` copies had slots: no more than one less from now on.
    fn starved(&mut self, running: usize) {
        let most = running.saturating_sub(1).max(COPIES_MIN);
        if most < self.ceiling {
            self.ceiling = most;
            self.now = self.now.min(most);
            self.trying = None;
        }
    }

    /// Ends the window at `at` once it is [`PACE_EVERY`] long; `waiting`
    /// when copies wait for a slot. Returns the change made, if any.
    fn look(&mut self, at: Instant, waiting: bool) -> Option<Change> {
        let dt = at.saturating_duration_since(self.since);
        if dt < PACE_EVERY {
            return None;
        }
        let speed = self.bytes as f64 / dt.as_secs_f64();
        let full = self.blocked.as_secs_f64() >= dt.as_secs_f64() / 2.0;
        let before = self.last;
        self.since = at;
        self.bytes = 0;
        self.blocked = Duration::ZERO;
        self.last = speed;
        let from = self.now;
        if let Some((back, base)) = self.trying.take() {
            if speed < base * PACE_GAIN {
                self.now = back;
                self.rest = PACE_REST;
            }
        } else if self.rest > 0 {
            self.rest -= 1;
            return None;
        }
        if self.now == from && waiting && !full && speed > 0.0 && self.now < self.ceiling {
            self.trying = Some((self.now, speed));
            self.now += 1;
        }
        (self.now != from).then_some(Change {
            from,
            to: self.now,
            before,
            after: speed,
        })
    }
}

/// What the writer is to do before its next piece.
#[derive(Default)]
struct Work {
    /// Copies to tell the peer of with an empty `FileOffer`: of its, refused;
    /// of ours, called off before they started.
    refuse: Vec<u64>,
    /// Copies of its that came in, to tell it.
    came_in: Vec<again::CameIn>,
    /// Copies of ours that stop, and why.
    stopped: Vec<(u64, Stop)>,
    /// Copies of ours that start.
    start: Vec<Queued>,
    /// Tell the peer of a newer clipboard change, numbered so, before these
    /// start.
    clip_changed: Option<u32>,
}

/// Takes what there is for the writer to do; when there is nothing, waits
/// for it up to `wait` (`None`: as long as it takes). `None` when the
/// channel is to close.
fn take_work(s: &Shared, stop: &AtomicBool, wait: Option<Duration>) -> Option<Work> {
    let until = wait.map(|w| Instant::now() + w);
    let mut out = lock(&s.out);
    loop {
        if stop.load(Ordering::Acquire) {
            return None;
        }
        let mut w = Work {
            refuse: std::mem::take(&mut out.refuse),
            came_in: std::mem::take(&mut out.came_in),
            clip_changed: std::mem::take(&mut out.clip_changed),
            ..Work::default()
        };
        w.refuse.append(&mut out.called_off);
        let mut i = 0;
        while i < out.active.len() {
            match out.active[i].stop {
                Some(why) => {
                    let id = out.active.remove(i).id;
                    // Among the sent at once: a refusal coming now is told
                    // by `refused_by_peer`.
                    went_out(&mut out, id);
                    w.stopped.push((id, why));
                }
                None => i += 1,
            }
        }
        // One still being listed keeps none after it waiting: only a
        // drag's can be there with others, and those go in any order.
        let ready = |q: &Queued| !matches!(q.what, Source::Listing { .. });
        while let Some(i) = out.queue.iter().position(ready)
            && let Some(mut q) = out.queue.remove(i)
        {
            out.active.push(Active {
                id: q.id,
                drag: q.drag,
                stop: None,
                moved: 0,
                from: std::mem::take(&mut q.from),
            });
            w.start.push(q);
        }
        let left = until.map(|u| u.saturating_duration_since(Instant::now()));
        let some = !w.refuse.is_empty()
            || !w.came_in.is_empty()
            || !w.stopped.is_empty()
            || !w.start.is_empty()
            || w.clip_changed.is_some();
        if some || left.is_some_and(|l| l.is_zero()) {
            return Some(w);
        }
        out = match left {
            Some(l) => {
                s.wake
                    .wait_timeout(out, l)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            }
            None => s.wake.wait(out).unwrap_or_else(|e| e.into_inner()),
        };
    }
}

/// An empty `FileOffer` of copy `id`: it is refused or called off.
fn empty_offer(id: u64) -> Msg {
    Msg::FileOffer {
        transfer_id: id,
        drag: false,
        seq: 0,
        files: Vec::new(),
    }
}

/// The peer's `copy` came in whole.
fn in_whole(copy: again::CameIn) -> Msg {
    Msg::FileDone {
        transfer_id: copy.id,
        sha256: copy.sha256,
    }
}

/// Sends over channel number `channel` ([`Out::channel`]) until it ends.
fn write_loop(s: &Shared, mut writer: ConnWriter, stop: &AtomicBool, channel: u64) {
    let mut going = Vec::new();
    let r = send_all(s, &mut writer, stop, &mut going, channel);
    let quit = s.quitting.load(Ordering::Acquire);
    if let Err(e) = &r {
        if !stop.load(Ordering::Acquire) {
            note(&format!("{WHY_CHANNEL_FAILED}: {e}"));
        }
        let _ = writer.shutdown();
    }
    // The copies still on their way go with the channel, and those queued
    // for it: none is queued after, and whoever waits for one hears. Those
    // queued for a channel attached meanwhile are that one's.
    let queued: Vec<(u64, bool)> = {
        let mut out = lock(&s.out);
        if channel <= out.past {
            return;
        }
        out.active.clear();
        out.refuse.clear();
        out.came_in.clear();
        out.clip_changed = None;
        if out.channel == channel {
            out.open = false;
            out.called_off.clear();
            out.queue.drain(..).map(|q| (q.id, q.drag)).collect()
        } else {
            Vec::new()
        }
    };
    let why = if quit { WHY_QUIT } else { WHY_CLOSED };
    let failed = r.is_err();
    for id in going
        .iter()
        .map(|g| g.out.id())
        .chain(queued.iter().map(|&(id, _)| id))
    {
        note(&format!("copy {id:016x} not sent: {why}"));
        s.finished(&Finished::SendFailed {
            id,
            why: why.into(),
        });
    }
    if !failed {
        s.not_sent_all(
            &queued,
            if quit {
                Reason::Quit
            } else {
                Reason::ConnectionLost
            },
        );
    }
}

/// Sends the copies queued, a piece of each that has a slot in turn, and
/// the refusals, until the channel is to close or fails (`Err`).
fn send_all(
    s: &Shared,
    writer: &mut ConnWriter,
    stop: &AtomicBool,
    going: &mut Vec<Going>,
    channel: u64,
) -> Result<(), String> {
    // The channel was left behind while a file held this up.
    let left = || stop.load(Ordering::Acquire) && s.left_behind(channel);
    let opened = Instant::now();
    let mut buf = vec![0u8; proto::FILE_CHUNK_MAX];
    let mut turn = 0;
    let mut slots = Slots::new(Instant::now());
    let mut pacer = pace::Pacer::new(Instant::now());
    let mut way = pace::Way::new();
    let link = lock(&s.link).clone();
    let part = link.as_ref().map_or(0, |l| l.part());
    let mut paced_logged = None;
    let mut wait = None;
    loop {
        let Some(w) = take_work(s, stop, wait) else {
            return Ok(());
        };
        for id in w.refuse {
            writer.send(&empty_offer(id)).map_err(|e| e.to_string())?;
        }
        for c in w.came_in {
            writer.send(&in_whole(c)).map_err(|e| e.to_string())?;
        }
        // After the offers of the copies before the change (every copy the
        // writer had is offered), before those of the copies after it.
        if let Some(seq) = w.clip_changed {
            note(&format!(
                "newer clipboard change {seq}: telling the peer after the copies offered before it"
            ));
            writer
                .send(&Msg::FileClipChange { seq })
                .map_err(|e| e.to_string())?;
        }
        for (id, why) in w.stopped {
            let Some(i) = going.iter().position(|g| g.out.id() == id) else {
                continue;
            };
            going.remove(i);
            match why {
                Stop::Refused => {
                    note(&format!("copy {id:016x} stopped: {WHY_REFUSED}"));
                    s.stopped_by_peer(id);
                }
                Stop::Off(why) => {
                    note(&format!("copy {id:016x} {why}"));
                    s.finished(&Finished::SendFailed {
                        id,
                        why: why.into(),
                    });
                    // Also when its offer did not go yet: the peer may wait
                    // for it (a drag's).
                    writer.send(&empty_offer(id)).map_err(|e| e.to_string())?;
                }
            }
        }
        for mut g in w.start.into_iter().filter_map(start) {
            if takes_metas(s, stop, channel, opened) {
                g.out.tell_metas();
            }
            going.push(g);
        }
        if left() {
            return Ok(());
        }
        // Every copy is offered at once, so that the peer can drop or paste
        // it while it waits for a slot; a long offer in all its parts.
        for g in going.iter_mut() {
            while !g.out.offered() {
                g.out
                    .step(&mut buf, &mut |m| writer.send(m).map_err(|e| e.to_string()))
                    .map_err(|e| match e {
                        SendError::Channel(e) => e,
                        SendError::Source(f) => f.to_string(),
                    })?;
            }
        }
        let now = Instant::now();
        #[cfg(test)]
        if let Some(n) = lock(&s.out).fixed_slots {
            slots.now = n;
        }
        give_slots(going, slots.now);
        let waiting = going.iter().any(|g| !g.running && !g.small);
        if let Some(c) = slots.look(now, waiting) {
            note(&format!(
                "concurrent copies {} -> {}: {}/s -> {}/s",
                c.from,
                c.to,
                mib(c.before as u64),
                mib(c.after as u64)
            ));
        }
        {
            let mut out = lock(&s.out);
            out.slots = slots.now;
            out.running = going.iter().filter(|g| g.running && !g.small).count();
            out.running_small = going.iter().filter(|g| g.running && g.small).count();
            for a in out.active.iter_mut() {
                if let Some(g) = going.iter().find(|g| g.out.id() == a.id) {
                    a.moved = g.moved;
                }
            }
            #[cfg(test)]
            {
                out.peak.0 = out.peak.0.max(out.running);
                out.peak.1 = out.peak.1.max(out.running_small);
                out.peak.2 = out.peak.2.max(out.slots);
            }
        }
        // The next copy with a slot whose turn it is, and that may go now.
        let ready = |g: &Going| g.running && g.retry.is_none_or(|t| t <= now);
        let n = going.len();
        let Some(i) = (0..n)
            .map(|k| (turn + k) % n.max(1))
            .find(|&i| ready(&going[i]))
        else {
            // Nothing may go now: wait for work, or for a copy to try again.
            wait = going.iter().filter_map(|g| g.retry).min().map(|t| {
                t.saturating_duration_since(now)
                    .max(Duration::from_millis(1))
            });
            continue;
        };
        let paced = s.paced.load(Ordering::Acquire);
        if let Some(d) = pacer.wait(paced, now).or_else(|| {
            let d = link.as_ref().and_then(|l| l.wait(paced, now));
            if d.is_some() {
                pacer.held();
            }
            d
        }) {
            // Held up as by a full channel: no more copies at once for it.
            slots.sent(0, d);
            wait = Some(d);
            continue;
        }
        if let Some(rate) = pacer.news(paced_logged) {
            paced_logged = Some(rate);
            note(&format!(
                "copies paced: at most {}/s, the channel carries {}/s",
                mib(rate as u64),
                mib(pacer.speed().unwrap_or_default() as u64)
            ));
        }
        wait = Some(Duration::ZERO);
        let g = &mut going[i];
        let id = g.out.id();
        let before = g.out.sent();
        let mut blocked = Duration::ZERO;
        #[cfg(test)]
        run_hook(&s.before_read, id);
        let len = pacer.piece(&way);
        let r = g.out.step(&mut buf[..len], &mut |m| {
            #[cfg(test)]
            while s.hold.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
                s.holding.store(true, Ordering::Release);
                thread::sleep(Duration::from_millis(1));
            }
            let t = Instant::now();
            // Until the socket is shut down, as a send held up.
            while writer.backlog().is_ok_and(|b| way.full(&b, Instant::now()))
                && s.paced.load(Ordering::Acquire)
                && !stop.load(Ordering::Acquire)
            {
                thread::sleep(pace::LOOK);
            }
            let r = writer.send(m).map_err(|e| e.to_string());
            blocked += t.elapsed();
            r
        });
        if left() {
            return Ok(());
        }
        let n = g.out.sent() - before;
        slots.sent(n, blocked);
        way.sent(n);
        // Held up by what is let on the way, not by the link: no speed of it.
        if way.growing() {
            blocked = Duration::ZERO;
        }
        let at = Instant::now();
        let tried = pacer.trying();
        pacer.sent(n, blocked, way.takes(), at);
        if pacer.trying() && !tried {
            way.look_again();
        } else if way.queues() {
            pacer.queues(way.takes());
        }
        if let Some(l) = &link {
            l.sent(part, n, blocked, way.takes(), at);
        }
        g.moved += n;
        for g in going.iter_mut().filter(|g| !g.running) {
            g.moved += n;
        }
        let g = &mut going[i];
        match r {
            Ok(Step::More) => {
                let sent = g.out.sent();
                if g.logged.passed(sent, g.total) {
                    note(&format!(
                        "copy {id:016x}: {} of {}",
                        mib(sent),
                        mib(g.total)
                    ));
                }
                g.retry = None;
                turn = i + 1;
            }
            Ok(Step::Behind) => {
                g.retry = Some(now + transfer::WAIT);
                turn = i + 1;
            }
            Ok(Step::Wait) => {
                if g.retry.is_none() {
                    note(&format!(
                        "copy {id:016x} waits: too many files open to open its next one"
                    ));
                }
                g.retry = Some(now + transfer::WAIT);
                if !g.small {
                    let running = going.iter().filter(|g| g.running && !g.small).count();
                    slots.starved(running);
                }
                turn = i + 1;
            }
            Ok(Step::Done) => {
                let g = going.remove(i);
                sent_whole(s, &g);
                turn = i;
            }
            Err(SendError::Source(e)) => {
                going.remove(i);
                {
                    let mut out = lock(&s.out);
                    out.active.retain(|a| a.id != id);
                    went_out(&mut out, id);
                }
                note(&format!("copy {id:016x} called off: {e}"));
                s.not_sent(id, Reason::from(e));
                turn = i;
            }
            Err(SendError::Channel(e)) => {
                going.remove(i);
                let why = if s.quitting.load(Ordering::Acquire) {
                    Reason::Quit
                } else {
                    Reason::ConnectionLost
                };
                s.not_sent(id, why);
                return Err(e);
            }
        }
    }
}

/// Whether the peer of channel number `channel`, opened at `opened`, takes
/// `Msg::FileMetas`; just opened, waits for it to say so ([`METAS_WAIT`]).
fn takes_metas(s: &Shared, stop: &AtomicBool, channel: u64, opened: Instant) -> bool {
    let mut out = lock(&s.out);
    loop {
        if out.metas == channel {
            return true;
        }
        let left = METAS_WAIT.saturating_sub(opened.elapsed());
        if left.is_zero() || stop.load(Ordering::Acquire) {
            return false;
        }
        out = s
            .wake
            .wait_timeout(out, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// Gives slots to the copies waiting for one, oldest first: `slots` to
/// copies that are not small, [`SMALL_AT_ONCE`] to small ones. A copy keeps
/// its slot until it ends, also when there are fewer slots by then.
fn give_slots(going: &mut [Going], slots: usize) {
    let mut big = going.iter().filter(|g| g.running && !g.small).count();
    let mut small = going.iter().filter(|g| g.running && g.small).count();
    for g in going.iter_mut().filter(|g| !g.running) {
        if g.small && small < SMALL_AT_ONCE {
            g.running = true;
            small += 1;
        } else if !g.small && big < slots {
            g.running = true;
            big += 1;
        }
    }
}

/// Lists `paths` for copy `id` in the queue, until `stop`.
fn list_queued(s: &Shared, id: u64, paths: &[PathBuf], stop: &AtomicBool) {
    #[cfg(test)]
    run_hook(&s.before_list, id);
    let l = list::list_until(paths, stop);
    if stop.load(Ordering::Acquire) {
        // Not to be sent any more, and told so.
        return;
    }
    let l = match l {
        Ok(l) if l.entries.is_empty() => {
            note("nothing to send in the copied files");
            Err(Reason::NothingToSend)
        }
        Ok(l) => {
            if l.renamed > 0 || l.left_out > 0 {
                s.notice_for(
                    id,
                    Notice::Renamed {
                        renamed: l.renamed,
                        left_out: l.left_out,
                    },
                );
            }
            Ok(l.entries)
        }
        Err(e) => {
            note(&format!("copied files not sent: {e}"));
            Err(if list::is_too_many(&e) {
                Reason::TooMany
            } else if list::is_too_large(&e) {
                Reason::ListTooLarge
            } else {
                Reason::Failed(
                    notice::fault_of(&e).unwrap_or_else(|| Fault::Listing(e.to_string())),
                )
            })
        }
    };
    got_list(s, id, l);
}

/// Copy `id` in the queue was listed: the writer may take it, or it is not
/// sent. Nothing when it went meanwhile, and was told so: replaced, called
/// off, refused, or gone with the channel.
fn got_list(s: &Shared, id: u64, l: Result<Vec<Entry>, Reason>) {
    let failed = {
        let mut out = lock(&s.out);
        let Some(i) = out.queue.iter().position(|q| q.id == id) else {
            return;
        };
        match l {
            Ok(entries) => {
                out.queue[i].what = Source::Listed(entries);
                None
            }
            Err(why) => {
                out.queue.remove(i);
                Some(why)
            }
        }
    };
    match failed {
        None => s.wake.notify_all(),
        Some(why) => s.not_sent(id, why),
    }
}

/// Copy `q`, to start sending; `None` for one still being listed.
fn start(q: Queued) -> Option<Going> {
    match q.what {
        Source::Listing { .. } => None,
        Source::Fed(feed) => {
            let total = feed.total();
            note(&format!(
                "sending copy {:016x} as copy {:016x} comes in: {} entries, {}",
                q.id,
                feed.id(),
                feed.entries().len(),
                mib(total)
            ));
            Some(going(Outgoing::fed(q.id, q.seq, feed), total))
        }
        Source::Listed(entries) => {
            let total = list::total_size(&entries);
            note(&format!(
                "sending copy {:016x}: {} entries, {}",
                q.id,
                entries.len(),
                mib(total)
            ));
            Some(going(Outgoing::new(q.id, q.drag, q.seq, entries), total))
        }
    }
}

/// Copy `out` of `total` bytes, to start sending.
fn going(out: Outgoing, total: u64) -> Going {
    Going {
        out,
        total,
        small: total < SMALL,
        running: false,
        moved: 0,
        retry: None,
        logged: Tenths::default(),
        started: Instant::now(),
    }
}

/// Copy `g` went out whole.
fn sent_whole(s: &Shared, g: &Going) {
    let id = g.out.id();
    let secs = g.started.elapsed().as_secs_f64().max(1e-3);
    note(&format!(
        "copy {id:016x} sent in {secs:.1} s ({}/s)",
        mib((g.total as f64 / secs) as u64)
    ));
    // No longer active and among the sent at once: a refusal coming now is
    // told by `refused_by_peer`, one that came before is here.
    let refused = {
        let mut out = lock(&s.out);
        let i = out.active.iter().position(|a| a.id == id);
        let a = i.map(|i| out.active.remove(i));
        went_out(&mut out, id);
        let refused = a.is_some_and(|a| a.stop == Some(Stop::Refused));
        let says = out.peer_says();
        // Not there when the peer said already that it is in.
        if let Some(l) = out.last.as_mut().filter(|l| l.id == id) {
            l.written(g.total, says);
        }
        if refused {
            out.last.take_if(|l| l.id == id);
        }
        refused
    };
    s.finished(&Finished::Sent { id });
    if refused {
        note(&format!("copy {id:016x} sent, but {WHY_REFUSED}"));
        s.unshared(id);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use proto::Channel;
    use std::net::TcpListener;

    /// The `seq` of a clipboard change of a sender driven by hand: each
    /// newer than the one before.
    fn next_seq() -> u32 {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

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

    /// What each side says first on a file channel, as far as metas go.
    const TAKES_METAS: Msg = Msg::ClipAck {
        len: proto::FILES_TAKE_METAS,
    };

    /// The two ends of a file channel over loopback, as `Files::attach`
    /// takes them.
    fn ends() -> ((Conn, TcpStream), (Conn, TcpStream)) {
        ends_over(|server| server)
    }

    /// [`ends`] over a link that loses what goes to the server, or to the
    /// client, once `lost` of that way says so. It ends as either side does.
    fn ends_losing(lost: [Arc<AtomicBool>; 2]) -> ((Conn, TcpStream), (Conn, TcpStream)) {
        ends_over(|server| {
            let link = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = link.local_addr().unwrap();
            thread::spawn(move || {
                let (client, _) = link.accept().unwrap();
                let server = TcpStream::connect(server).unwrap();
                let two = |s: &TcpStream| [s.try_clone().unwrap(), s.try_clone().unwrap()];
                let ([c, c2], [s, s2]) = (two(&client), two(&server));
                let [there, back] = lost;
                for (mut from, mut to, lost) in [(c, s, there), (s2, c2, back)] {
                    thread::spawn(move || {
                        use std::io::{Read, Write};
                        let mut b = vec![0u8; 64 << 10];
                        while let Ok(n @ 1..) = from.read(&mut b) {
                            if !lost.load(Ordering::Acquire) && to.write_all(&b[..n]).is_err() {
                                break;
                            }
                        }
                        let _ = from.shutdown(Shutdown::Both);
                        let _ = to.shutdown(Shutdown::Both);
                    });
                }
            });
            addr
        })
    }

    /// [`ends`], the client going to the address `way` gives for the
    /// server's.
    fn ends_over(
        way: impl FnOnce(std::net::SocketAddr) -> std::net::SocketAddr,
    ) -> ((Conn, TcpStream), (Conn, TcpStream)) {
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
        let s = TcpStream::connect(way(addr)).unwrap();
        let socket = s.try_clone().unwrap();
        let client = Conn::client_for(s, "pw", None, Channel::Files).unwrap();
        ((client, socket), server.join().unwrap())
    }

    /// Waits up to 30 s for `f`.
    fn until(f: impl Fn() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(30);
        while !f() {
            if Instant::now() >= end {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        true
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
        let ((client, socket), (server, server_socket)) = ends();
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

    /// The connection was lost under a large copy: it was not received, and
    /// nothing sent it again.
    #[test]
    fn a_copy_cut_off_with_the_connection_goes_again_unless_something_is_newer() {
        let t = TempDir::new("cut-off");
        let big = t.path().join("big.bin");
        fs::write(&big, vec![9u8; 8 << 20]).unwrap();
        let (one, other) = (proto::Identity::generate(), proto::Identity::generate());
        let (one, other) = (one.unwrap().fingerprint(), other.unwrap().fingerprint());
        for case in ["nothing", "here", "not sent", "there", "other peer", "drag"] {
            let (a, _a_rx, b, b_rx) = pair(&t);
            let a = Arc::new(a);
            a.peer_is(one);
            a.shared.hold.store(true, Ordering::Release);
            let id = if case == "drag" {
                let id = copy_id();
                a.send_as(id, vec![big.clone()]).then_some(id)
            } else {
                a.send(vec![big.clone()])
            };
            let until = Instant::now() + Duration::from_secs(20);
            while !a.shared.holding.load(Ordering::Acquire) && Instant::now() < until {
                thread::sleep(Duration::from_millis(1));
            }
            assert!(id.is_some() && a.shared.holding.load(Ordering::Acquire));
            b.detach();
            a.detach();
            a.shared.hold.store(false, Ordering::Release);
            match case {
                "here" => a.cancel_outgoing(1),
                "not sent" => a.changed_here(),
                "there" => assert!(a.peer_change(1)),
                "other peer" => a.peer_is(other),
                _ => a.peer_is(one),
            }
            let ((client, socket), (server, server_socket)) = ends();
            a.attach(client, socket).unwrap();
            b.attach(server, server_socket).unwrap();
            if case == "nothing" {
                a.send_again_soon();
                let got = files_of(&b_rx.recv_timeout(Duration::from_secs(20)).unwrap()).unwrap();
                assert_eq!(fs::read(&got[0]).unwrap(), vec![9u8; 8 << 20]);
            }
            assert_eq!(a.send_again(), None, "{case}");
        }
    }

    /// The connection was lost with the end of a copy still on its way: all
    /// of it was sent, and one of more than 64 MiB did not go again. One
    /// whose end got there went twice.
    #[test]
    fn a_copy_all_sent_goes_again_only_when_it_is_not_in_there() {
        let t = TempDir::new("all-sent");
        for (len, gets_there) in [
            (65 << 20, false),
            (65 << 20, true),
            (2 << 20, false),
            (2 << 20, true),
        ] {
            let case = format!("{len} bytes, got there: {gets_there}");
            let big = t.path().join("big.bin");
            fs::File::create(&big).unwrap().set_len(len).unwrap();
            let make = |name: &str| {
                let (tx, rx) = mpsc::channel();
                let tx = Mutex::new(tx);
                let deliver = move |f| {
                    let _ = lock(&tx).send(f);
                };
                (Files::new(t.path().join(name), Box::new(deliver)), rx)
            };
            let ((a, _a_rx), (b, b_rx)) = (make("a-in"), make("b-in"));
            let lost: [Arc<AtomicBool>; 2] = Default::default();
            let ((client, socket), (server, server_socket)) = ends_losing(lost.clone());
            a.attach(client, socket).unwrap();
            b.attach(server, server_socket).unwrap();
            // What each says first is there.
            let said = |f: &Files| lock(&f.shared.out).metas == 1;
            assert!(until(|| said(&a) && said(&b)), "{case}");
            a.shared.hold.store(true, Ordering::Release);
            let id = a.send(vec![big]).unwrap();
            let comes = || lock(&b.shared.incoming).find(id).is_some();
            assert!(until(comes), "{case}");
            lost[usize::from(gets_there)].store(true, Ordering::Release);
            a.shared.hold.store(false, Ordering::Release);
            assert!(until(|| lock(&a.shared.out).sent.contains(&id)), "{case}");
            if gets_there {
                b_rx.recv_timeout(Duration::from_secs(30)).expect(&case);
            }
            b.detach();
            a.detach();

            let ((client, socket), (server, server_socket)) = ends();
            a.attach(client, socket).unwrap();
            b.attach(server, server_socket).unwrap();
            thread::sleep(again::SETTLES);
            let goes = a.send_again();
            assert_eq!(goes.is_some(), !gets_there, "{case}");
            if goes.is_some() {
                let got = b_rx.recv_timeout(Duration::from_secs(30)).expect(&case);
                let got = files_of(&got).unwrap();
                assert_eq!(fs::metadata(&got[0]).unwrap().len(), len, "{case}");
                // It is in now, however the connection ends.
                assert!(until(|| lock(&a.shared.out).last.is_none()), "{case}");
            }
        }
    }

    /// The file channel alone was lost, and what was copied until it was
    /// there again never went.
    #[test]
    fn what_is_copied_while_the_channel_is_gone_goes_once_there_is_one() {
        let t = TempDir::new("no-channel");
        let file = t.path().join("f.bin");
        fs::write(&file, [7u8; 1000]).unwrap();
        for newer in [false, true] {
            let (tx, rx) = mpsc::channel();
            let tx = Mutex::new(tx);
            let a = Files::new(t.path().join("a-in"), Box::new(|_| {}));
            let deliver = move |f| {
                let _ = lock(&tx).send(f);
            };
            let b = Files::new(t.path().join("b-in"), Box::new(deliver));
            let ((client, socket), (server, server_socket)) = ends();
            a.attach(client, socket).unwrap();
            b.attach(server, server_socket).unwrap();
            b.detach();
            assert!(until(|| !a.attached()));
            assert_eq!(a.send(vec![file.clone()]), None);
            assert!(!a.send_as(5, vec![file.clone()]), "a drag's");
            if newer {
                a.cancel_outgoing(1);
            }

            let ((client, socket), (server, server_socket)) = ends();
            a.attach(client, socket).unwrap();
            b.attach(server, server_socket).unwrap();
            thread::sleep(again::SETTLES);
            assert_eq!(a.send_again().is_some(), !newer);
            if !newer {
                let got = files_of(&rx.recv_timeout(Duration::from_secs(20)).unwrap()).unwrap();
                assert_eq!(fs::read(&got[0]).unwrap(), [7u8; 1000]);
            }
        }
    }

    #[test]
    fn a_copy_goes_again_a_few_times_and_once_written_only_right_after() {
        let cut = |tries| {
            let mut l = again::Last::new(1, Vec::new(), tries);
            assert!(!l.due(), "going");
            l.cut();
            l
        };
        assert!(cut(0).due());
        assert!(cut(2).due());
        assert!(!cut(3).due());
        for (bytes, says, due) in [
            (1 << 20, false, true),
            (1 << 30, false, false),
            (1 << 20, true, true),
            (1 << 30, true, true),
        ] {
            let mut l = again::Last::new(1, Vec::new(), 0);
            l.written(bytes, says);
            assert!(!l.due());
            l.channel_gone(says);
            assert_eq!(l.due(), due, "{bytes}, says: {says}");
        }
    }

    #[test]
    fn a_piece_waiting_for_room_to_open_its_file_gives_up_as_the_channel_closes() {
        let open = AtomicBool::new(false);
        let now = Instant::now();
        assert!(waits_for_room(now, &open));
        if let Some(long_ago) = now.checked_sub(STALL) {
            assert!(!waits_for_room(long_ago, &open), "stalled");
        }
        let closing = AtomicBool::new(true);
        assert!(!waits_for_room(now, &closing));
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

    /// `secs` seconds after 1970 began, or before, and 123456700 ns.
    fn at(secs: i64) -> SystemTime {
        let whole = Duration::from_secs(secs.unsigned_abs());
        let t = if secs < 0 {
            UNIX_EPOCH - whole
        } else {
            UNIX_EPOCH + whole
        };
        t + Duration::from_nanos(123_456_700)
    }

    /// Under `src`: folders, empty files and others, each with a time of its
    /// own (one before 1970, one in 2100). Each path with its time.
    fn dated(src: &Path) -> Vec<(&'static str, SystemTime)> {
        fs::create_dir_all(src.join("d/hollow")).unwrap();
        let files = ["old", "far", "empty", "d/run.sh", "d/plain", "d/fixed"];
        for (i, f) in files.iter().enumerate() {
            fs::write(src.join(f), vec![b'x'; i % 3 * 70_000]).unwrap();
        }
        let all = [
            ("old", at(-1_000_000_000)),
            ("far", at(4_102_444_800)),
            ("empty", at(1)),
            ("d/run.sh", at(1_000_000_000)),
            ("d/plain", at(1_000_000_001)),
            ("d/fixed", at(1_000_000_002)),
            ("d/hollow", at(1_000_000_003)),
            ("d", at(1_000_000_004)),
        ];
        for (p, t) in &all {
            open_to_touch(&src.join(p))
                .unwrap()
                .set_modified(*t)
                .unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for (p, mode) in [("d/run.sh", 0o4755), ("d/fixed", 0o444), ("old", 0o1666)] {
                fs::set_permissions(src.join(p), fs::Permissions::from_mode(mode)).unwrap();
            }
        }
        all.to_vec()
    }

    #[test]
    fn what_is_received_has_the_time_and_runs_as_at_its_source() {
        let t = TempDir::new("metas");
        let src = t.path().join("src");
        let all = dated(&src);
        let (a, _a_rx, b, b_rx) = pair(&t);
        // At once, before the peer can have said that it takes them.
        let id = a
            .send(["old", "far", "empty", "d"].map(|p| src.join(p)).to_vec())
            .unwrap();
        b_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let dir = b.dir_of(id);
        for (p, time) in &all {
            let got = fs::metadata(dir.join(p)).unwrap().modified().unwrap();
            assert_eq!(got, *time, "{p}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &str| fs::metadata(dir.join(p)).unwrap().permissions().mode();
            let new = t.path().join("new");
            fs::write(&new, b"").unwrap();
            let made = fs::metadata(&new).unwrap().permissions().mode() & 0o7777;
            for p in ["old", "far", "empty", "d/plain", "d/fixed"] {
                assert_eq!(mode(p) & 0o7777, made, "{p}: as any new file");
            }
            assert_eq!(mode("d/run.sh") & 0o7777, meta::runnable(made));
            assert_eq!(mode("d/run.sh") & 0o7100, 0o100);
        }
    }

    /// The messages of a copy of the files at `src` until its end, from a
    /// `Files` whose peer said `says` first.
    fn told_to(t: &TempDir, says: Option<Msg>, src: &Path) -> Vec<Msg> {
        let (f, _says, mut far) = hostile(t);
        if let Some(m) = says {
            far.send(&m).unwrap();
        }
        f.send(vec![src.join("d"), src.join("old")]).unwrap();
        far.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut got = Vec::new();
        loop {
            got.push(far.recv().unwrap());
            if matches!(got.last(), Some(Msg::FileDone { .. })) {
                return got;
            }
        }
    }

    #[test]
    fn a_peer_that_does_not_say_it_takes_metas_gets_none() {
        let t = TempDir::new("metas-old");
        let src = t.path().join("src");
        dated(&src);
        let metas = |got: &[Msg]| {
            let known = |m: &&Msg| matches!(m, Msg::FileMetas { .. });
            got.iter().filter(known).count()
        };
        // Up to 0.4.4: nothing said.
        let got = told_to(&t, None, &src);
        assert_eq!(metas(&got), 0, "{:?}", &got[..2]);
        // One that says something else.
        assert_eq!(metas(&told_to(&t, Some(Msg::ClipAck { len: 2 }), &src)), 0);
        let got = told_to(&t, Some(TAKES_METAS), &src);
        assert_eq!(metas(&got), 1);
        let (
            Msg::FileMetas { transfer_id, metas },
            Msg::FileOffer {
                transfer_id: id,
                files,
                ..
            },
        ) = (&got[0], &got[1])
        else {
            panic!("{:?}", &got[..2]);
        };
        assert_eq!((transfer_id, metas.len()), (id, files.len()));
    }

    #[test]
    fn metas_that_do_not_fit_the_offer_leave_the_copy_as_it_is() {
        let t = TempDir::new("metas-odd");
        let (f, _says, mut far) = hostile(&t);
        let got = watched(&f, true);
        let meta = meta::FileMeta {
            modified: Some((5, 0)),
            exec: Some(true),
        };
        for (id, n) in [(1, 1), (2, 3), (3, 0), (4, MAX_ENTRIES + 1), (5, 2)] {
            let metas = vec![meta; n];
            far.send(&Msg::FileMetas {
                transfer_id: id,
                metas,
            })
            .unwrap();
            far.send(&Msg::FileOffer {
                transfer_id: id,
                drag: true,
                seq: 0,
                files: vec![("a".into(), 0), ("b".into(), 0)],
            })
            .unwrap();
            far.send(&Msg::FileDone {
                transfer_id: id,
                sha256: sha(b"").try_into().unwrap(),
            })
            .unwrap();
            let end = got.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(matches!(end, Finished::Received { .. }), "{id}: {end:?}");
            for name in ["a", "b"] {
                let m = fs::metadata(f.dir_of(id).join(name)).unwrap();
                let dated = m.modified().unwrap() == UNIX_EPOCH + Duration::from_secs(5);
                assert_eq!(dated, n == 2, "{id} {name}");
            }
        }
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
        let deadline = Instant::now() + Duration::from_secs(5);
        while dir.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!dir.exists(), "the copy before is removed");

        // Numbered after the two copies a made.
        assert_eq!(
            a.route(vec![(crate::MIME_TEXT.to_owned(), b"t".to_vec())]),
            Some((2, vec![(crate::MIME_TEXT.to_owned(), b"t".to_vec())]))
        );
    }

    /// Waits until the copies queued in `f` are listed, each on a thread of
    /// its own, for a test in which the next one is to be offered after them.
    fn until_listed(f: &Files) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let listing = |q: &Queued| matches!(q.what, Source::Listing { .. });
        while lock(&f.shared.out).queue.iter().any(listing) {
            assert!(Instant::now() < deadline, "never listed");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// What is on the clipboard of a computer that a copy came to.
    fn on_clipboard(rx: &mpsc::Receiver<Formats>) -> PathBuf {
        let got = files_of(&rx.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        placed(&got);
        got[0].clone()
    }

    fn goes(p: &Path) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while p.exists() {
            assert!(Instant::now() < deadline, "{} is still there", p.display());
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_files_on_the_clipboard_stay_until_others_are_there() {
        let t = TempDir::new("kept");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        for (name, len) in [("one", 5), ("drag", 5), ("big", 100_000), ("two", 5)] {
            fs::write(src.join(name), vec![1u8; len]).unwrap();
        }
        let (a, _a_rx, b, b_rx) = pair(&t);
        a.send(vec![src.join("one")]).unwrap();
        let one = on_clipboard(&b_rx);
        assert!(one.exists());

        // Not for a drag, nor for a copy refused.
        let heard = watched(&b, true);
        let ended = |id: u64| loop {
            match heard.recv_timeout(Duration::from_secs(10)).unwrap() {
                Finished::Received { id: i, .. } if i == id => return true,
                Finished::ReceiveFailed { id: i, .. } if i == id => return false,
                _ => {}
            }
        };
        let drag = copy_id();
        assert!(a.send_as(drag, vec![src.join("drag")]));
        until_listed(&a);
        assert!(ended(drag));
        thread::sleep(Duration::from_millis(100));
        assert!(one.exists(), "a drag took them away");
        b.set_room(fixed(1 << 40), Some(50_000));
        assert!(!ended(a.send(vec![src.join("big")]).unwrap()));
        thread::sleep(Duration::from_millis(100));
        assert!(one.exists(), "a refused copy took them away");
        b.unwatch();

        // Another is in, but not on the clipboard yet.
        a.send(vec![src.join("two")]).unwrap();
        let got = files_of(&b_rx.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(one.exists(), "before another was there");
        placed(&got);
        goes(one.parent().unwrap());
        assert!(got[0].exists());
    }

    #[test]
    fn received_files_as_old_as_at_their_source_are_not_cleaned_as_old() {
        let t = TempDir::new("metas-stale");
        let src = t.path().join("src");
        let all = dated(&src);
        let (a, _a_rx, b, b_rx) = pair(&t);
        let send = |names: &[&str]| {
            let id = a.send(names.iter().map(|p| src.join(p)).collect()).unwrap();
            (b.dir_of(id), on_clipboard(&b_rx))
        };
        // Its files from 2100, as if newer than what comes after it.
        let (first, _) = send(&["far"]);
        let (dir, _) = send(&["old", "empty", "d"]);
        goes(&first);
        let root = dir.parent().unwrap();
        // As the program starts again, on this computer.
        clean(root, STALE_AFTER, this_computer());
        for (p, time) in all.iter().filter(|(p, _)| *p != "far") {
            let m = fs::metadata(dir.join(p)).unwrap();
            assert_eq!(m.modified().unwrap(), *time, "{p}");
        }
        // Received long ago itself, whatever the times in it.
        let old = STALE_AFTER + Duration::from_secs(600);
        open_to_touch(&dir.join("d"))
            .unwrap()
            .set_modified(at(4_102_444_800))
            .unwrap();
        changed_ago(old, std::slice::from_ref(&dir));
        clean(root, STALE_AFTER, None);
        assert!(!dir.exists());
    }

    #[test]
    fn the_files_on_the_clipboard_go_once_a_copy_coming_in_is_there() {
        let t = TempDir::new("kept-paste");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("one"), "one").unwrap();
        fs::write(src.join("two"), "two").unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        a.send(vec![src.join("one")]).unwrap();
        let one = on_clipboard(&b_rx);
        b.paste_to(Some(Arc::new(FakePaste::default())));
        a.send(vec![src.join("two")]).unwrap();
        goes(one.parent().unwrap());
    }

    #[test]
    fn the_files_on_the_clipboard_go_first_when_there_is_no_room_for_both() {
        let t = TempDir::new("no-room-for-both");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("one"), vec![1u8; 300_000]).unwrap();
        fs::write(src.join("two"), vec![2u8; 400_000]).unwrap();
        fs::write(src.join("large"), vec![3u8; 600_000]).unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        // A volume of 500 kB besides the margin.
        let used = t.path().join("b-in");
        let free: FreeSpace = Arc::new(move |_| {
            let mut n = 0;
            for d in fs::read_dir(&used)?.flatten() {
                for f in fs::read_dir(d.path()).into_iter().flatten().flatten() {
                    n += f.metadata().map_or(0, |m| m.len());
                }
            }
            Ok((1 << 30) + 500_000 - n.min(500_000))
        });
        b.set_room(free, None);
        a.send(vec![src.join("one")]).unwrap();
        let one = on_clipboard(&b_rx);

        // Would not fit without them either: they stay.
        a.send(vec![src.join("large")]).unwrap();
        assert!(b_rx.recv_timeout(Duration::from_millis(500)).is_err());
        assert!(one.exists());

        a.send(vec![src.join("two")]).unwrap();
        let two = on_clipboard(&b_rx);
        assert!(!one.exists());
        assert_eq!(fs::read(two).unwrap(), vec![2u8; 400_000]);
    }

    /// Holds the listing of the copies of `f` until the sender goes; says
    /// which as it begins.
    fn slow_disk(f: &Files) -> (mpsc::Receiver<u64>, mpsc::Sender<()>) {
        let (began, at) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        *lock(&f.shared.before_list) = Some(Box::new(move |id| {
            let _ = began.send(id);
            let _ = wait.recv();
        }));
        (at, go)
    }

    #[test]
    fn a_folder_long_to_list_holds_up_no_other_copy() {
        let t = TempDir::new("slow-list");
        let src = t.path().join("src");
        fs::create_dir_all(src.join("folder")).unwrap();
        fs::write(src.join("folder/in.txt"), b"in").unwrap();
        fs::write(src.join("two.txt"), b"two").unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        let heard = watched(&b, true);
        let (at, go) = slow_disk(&a);
        let drag = copy_id();
        assert!(a.send_as(drag, vec![src.join("folder")]));
        assert_eq!(at.recv_timeout(Duration::from_secs(10)).unwrap(), drag);
        assert_eq!(a.sending(drag), Some(0));
        // The hook is taken by the one it holds.
        let two = a.send(vec![src.join("two.txt")]).unwrap();
        let got = |id: u64| loop {
            match heard.recv_timeout(Duration::from_secs(10)).unwrap() {
                Finished::Received { id: i, paths } if i == id => return paths,
                Finished::ReceiveFailed { id: i, why } if i == id => panic!("{why}"),
                _ => {}
            }
        };
        assert_eq!(fs::read(&got(two)[0]).unwrap(), b"two");
        drop(go);
        assert_eq!(fs::read(got(drag)[0].join("in.txt")).unwrap(), b"in");
        drop(b_rx);
    }

    #[test]
    fn a_copy_still_listed_gives_way_to_a_newer_one_and_the_peer_hears_nothing_of_it() {
        let t = TempDir::new("list-replaced");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        for name in ["one.txt", "two.txt", "three.txt"] {
            fs::write(src.join(name), name).unwrap();
        }
        let (a, _a_rx, b, b_rx) = pair(&t);
        let (a_heard, b_heard) = (watched(&a, false), watched(&b, false));
        let failed = |id: u64| loop {
            match a_heard.recv_timeout(Duration::from_secs(10)).unwrap() {
                Finished::SendFailed { id: i, why } if i == id => return why,
                _ => {}
            }
        };
        // For another copy of files, and for a change of anything else.
        let (at, go) = slow_disk(&a);
        let one = a.send(vec![src.join("one.txt")]).unwrap();
        at.recv_timeout(Duration::from_secs(10)).unwrap();
        a.send(vec![src.join("two.txt")]).unwrap();
        assert_eq!(failed(one), notice::WHY_REPLACED);
        comes(&b_rx, "two.txt");
        drop(go);
        let (at, go) = slow_disk(&a);
        let three = a.send(vec![src.join("three.txt")]).unwrap();
        at.recv_timeout(Duration::from_secs(10)).unwrap();
        let text = vec![(crate::MIME_TEXT.to_owned(), b"t".to_vec())];
        assert!(a.route(text).is_some());
        assert_eq!(failed(three), WHY_CALLED_OFF);
        drop(go);
        assert!(b_rx.recv_timeout(Duration::from_millis(300)).is_err());
        for f in b_heard.try_iter() {
            assert!(
                !matches!(f, Finished::ReceiveFailed { id, .. } if id == one || id == three),
                "{f:?}"
            );
        }
        assert_eq!(going_in(&a.shared), 0);
    }

    #[test]
    fn listings_that_hang_at_one_place_have_copies_from_there_given_up() {
        let t = TempDir::new("list-hangs");
        let [slow, fast] = ["slow", "fast"].map(|d| t.path().join(d));
        for d in [&slow, &fast] {
            fs::create_dir_all(d).unwrap();
            fs::write(d.join("a.txt"), "a").unwrap();
        }
        let (a, _a_rx, _b, b_rx) = pair(&t);
        let mut held = Vec::new();
        for _ in 0..LEFT_MAX {
            let (at, go) = slow_disk(&a);
            a.send(vec![slow.join("a.txt")]).unwrap();
            at.recv_timeout(Duration::from_secs(10)).unwrap();
            held.push(go);
        }
        // Told to stop just now, they may end any moment.
        for _ in 0..2 {
            a.send(vec![slow.join("a.txt")]).unwrap();
            comes(&b_rx, "a.txt");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while !a.shared.hangs_at(&[slow.join("a.txt")]) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(a.send(vec![slow.join("a.txt")]), None);
        a.send(vec![fast.join("a.txt")]).unwrap();
        comes(&b_rx, "a.txt");
        held.clear();
        let deadline = Instant::now() + Duration::from_secs(10);
        while a.shared.hangs_at(&[slow.join("a.txt")]) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        a.send(vec![slow.join("a.txt")]).unwrap();
        comes(&b_rx, "a.txt");
    }

    #[test]
    fn the_copies_going_are_those_queued_sent_and_coming_in() {
        let t = TempDir::new("going");
        let f = Files::new(t.path().join("in"), Box::new(|_| {}));
        assert_eq!(going_in(&f.shared), 0);
        lock(&f.shared.out).queue.push_back(Queued {
            id: 1,
            drag: false,
            seq: 0,
            from: Vec::new(),
            what: Source::Listed(Vec::new()),
        });
        lock(&f.shared.out).active.push(Active {
            id: 2,
            drag: true,
            stop: None,
            moved: 0,
            from: Vec::new(),
        });
        lock(&f.shared.incoming)
            .copies
            .push(Taking::starting(3, 0, 0, &[("a.txt".into(), 1)]));
        assert_eq!(going_in(&f.shared), 3);
        assert!(
            copies_going() >= 3,
            "this one is among those of the process"
        );
        lock(&f.shared.out).queue.clear();
        lock(&f.shared.out).active.clear();
        lock(&f.shared.incoming).copies.clear();
        assert_eq!(going_in(&f.shared), 0);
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
        while lock(&b.shared.incoming).copies.is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!lock(&b.shared.incoming).copies.is_empty());
        a.send(vec![src.join("small.txt")]);
        let got = files_of(&b_rx.recv_timeout(Duration::from_secs(20)).unwrap()).unwrap();
        assert_eq!(got.len(), 1);
        assert!(got[0].ends_with("small.txt"));
        assert!(b_rx.recv_timeout(Duration::from_millis(300)).is_err());
        let left: Vec<_> = fs::read_dir(t.path().join("b-in")).unwrap().collect();
        assert_eq!(left.len(), 1, "only the finished copy is kept");

        a.send(vec![src.join("big.bin")]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock(&b.shared.incoming).copies.is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            a.route(vec![(crate::MIME_TEXT.to_owned(), b"newer".to_vec())]),
            Some((3, vec![(crate::MIME_TEXT.to_owned(), b"newer".to_vec())]))
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while !lock(&b.shared.incoming).copies.is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(lock(&b.shared.incoming).copies.is_empty());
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
        let s = TcpStream::connect(addr).unwrap();
        let far = s.try_clone().unwrap();
        let mut client = Conn::client_for(s, "pw", None, Channel::Files).unwrap();
        // As `Files::attach` does: a copy sent does not wait for it.
        client.send(&TAKES_METAS).unwrap();
        (server.join().unwrap(), far)
    }

    /// The far end takes nothing: what a paced copy, whose speed is not known
    /// yet, puts on its way stays short of what the socket would take.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_paced_copy_keeps_little_on_its_way() {
        let t = TempDir::new("paced-way");
        let big = t.path().join("big.bin");
        fs::File::create(&big).unwrap().set_len(64 << 20).unwrap();
        let on_the_way = |paced: bool| {
            let ((conn, socket), _far) = channel();
            let sees = socket.try_clone().unwrap();
            let f = Files::new(t.path().join("in"), Box::new(|_| {}));
            f.set_paced(paced);
            f.attach(conn, socket).unwrap();
            f.send(vec![big.clone()]).unwrap();
            let mut most = 0;
            for _ in 0..30 {
                thread::sleep(Duration::from_millis(10));
                most = most.max(proto::sock::backlog(&sees).unwrap().bytes);
            }
            most
        };
        let (paced, free) = (on_the_way(true), on_the_way(false));
        assert!(paced < 768 * 1024, "{paced} against {free}");
        assert!(free > 2 * paced, "{paced} against {free}");
    }

    /// A paced copy that waits for the far end to take what is on its way
    /// ends with the channel.
    #[test]
    fn a_paced_copy_held_up_ends_with_its_channel() {
        let t = TempDir::new("paced-end");
        let big = t.path().join("big.bin");
        fs::File::create(&big).unwrap().set_len(64 << 20).unwrap();
        let ((conn, socket), far) = channel();
        let f = Files::new(t.path().join("in"), Box::new(|_| {}));
        f.set_paced(true);
        f.attach(conn, socket).unwrap();
        let id = f.send(vec![big]).unwrap();
        thread::sleep(Duration::from_millis(500));
        assert!(f.sending(id).is_some());
        far.shutdown(Shutdown::Both).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while f.sending(id).is_some() {
            assert!(Instant::now() < until, "still sending");
            thread::sleep(Duration::from_millis(5));
        }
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
    fn detaching_from_a_peer_gone_silent_returns_at_once() {
        let t = TempDir::new("silent-peer");
        let f = Files::new(t.path().join("in"), Box::new(|_| {}));
        // The far end stays open and says nothing, as a peer behind a
        // network that went away: no FIN ever comes.
        let ((conn, socket), _far) = channel();
        f.attach(conn, socket).unwrap();
        thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        f.detach();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "detach took {:?}",
            started.elapsed()
        );
        assert!(!f.attached());
    }

    /// Holds the read thread of `f`, writing the next piece, until what is
    /// returned second goes; the first tells once it is held.
    fn stuck(f: &Files) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (hook, held, go) = holding();
        *lock(&f.shared.after_write) = Some(hook);
        (held, go)
    }

    /// [`stuck`] of the write thread, reading the next piece.
    fn stuck_sending(f: &Files) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (hook, held, go) = holding();
        *lock(&f.shared.before_read) = Some(hook);
        (held, go)
    }

    #[allow(clippy::type_complexity)]
    fn holding() -> (
        Box<dyn FnMut(u64) + Send>,
        mpsc::Receiver<()>,
        mpsc::Sender<()>,
    ) {
        let (held_tx, held_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let mut once = Some((held_tx, go_rx));
        let hook = Box::new(move |_| {
            if let Some((held, go)) = once.take() {
                let _ = held.send(());
                let _ = go.recv_timeout(Duration::from_secs(120));
            }
        });
        (hook, held_rx, go_tx)
    }

    /// A new peer, receiving into `root`, attached to `b` anew.
    fn joined(b: &Files, root: PathBuf) -> (Files, mpsc::Receiver<Formats>) {
        let ((far, far_socket), (near, near_socket)) = ends();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let c = Files::new(
            root,
            Box::new(move |formats| {
                let _ = lock(&tx).send(formats);
            }),
        );
        c.attach(far, far_socket).unwrap();
        b.attach(near, near_socket).unwrap();
        (c, rx)
    }

    /// Waits for the copy of `name`.
    fn comes(rx: &mpsc::Receiver<Formats>, name: &str) {
        let got = rx.recv_timeout(Duration::from_secs(10)).expect(name);
        let got = files_of(&got).unwrap();
        assert!(got[0].ends_with(name), "{got:?} for {name}");
    }

    #[test]
    fn detaching_leaves_a_stuck_thread_behind_which_touches_nothing_after() {
        let t = TempDir::new("detach-stuck");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        for name in ["old.txt", "new.txt", "back.txt"] {
            fs::write(src.join(name), name).unwrap();
        }
        let (a, _a_rx, b, b_rx) = pair(&t);
        let (held, go) = stuck(&b);
        let old = a.send(vec![src.join("old.txt")]).unwrap();
        held.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(b.peer_change(9));

        let started = Instant::now();
        b.detach();
        let took = started.elapsed();
        assert!(took < CLOSE_WAIT + Duration::from_secs(2), "took {took:?}");
        assert!(!b.attached());
        assert_eq!(going_in(&b.shared), 0);
        // Waited for once only.
        let started = Instant::now();
        b.detach();
        b.quit();
        let took = started.elapsed();
        assert!(took < Duration::from_secs(1), "again: {took:?}");
        b.shared.quitting.store(false, Ordering::Release);

        // The next connection, whose peer numbers its changes anew.
        let heard = watched(&b, false);
        b.expect();
        assert!(b.peer_change(3));
        let back = b.send(vec![src.join("back.txt")]).unwrap();
        let ((far, far_socket), (near, near_socket)) = ends();
        let (c_tx, c_rx) = mpsc::channel();
        let c_tx = Mutex::new(c_tx);
        let c = Files::with_changes(
            t.path().join("c-in"),
            Box::new(move |formats| {
                let _ = lock(&c_tx).send(formats);
            }),
            Arc::new(AtomicU32::new(4)),
        );
        c.attach(far, far_socket).unwrap();
        b.attach(near, near_socket).unwrap();
        assert!(b.expected().is_empty());
        let new = c.send(vec![src.join("new.txt")]).unwrap();
        drop(go);
        let got = files_of(&b_rx.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        assert!(got[0].ends_with("new.txt"), "{got:?}");
        let got = files_of(&c_rx.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        assert!(got[0].ends_with("back.txt"), "{got:?}");
        assert!(b.attached());
        let failed: Vec<Finished> = heard
            .try_iter()
            .filter(|f| match f {
                Finished::ReceiveFailed { id, .. } | Finished::SendFailed { id, .. } => {
                    *id == new || *id == back
                }
                _ => false,
            })
            .collect();
        assert!(failed.is_empty(), "{failed:?}");
        assert!(gone(&b.dir_of(old)), "the thread let go of removes it");
    }

    #[test]
    fn a_thread_stuck_in_a_copy_leaves_the_same_copy_come_again_alone() {
        let t = TempDir::new("same-again");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("d.txt"), "drag").unwrap();
        let (a, _a_rx, b, _b_rx) = pair(&t);
        let heard = watched(&b, true);
        let (held, go) = stuck(&b);
        assert!(a.send_as(42, vec![src.join("d.txt")]));
        until_listed(&a);
        held.recv_timeout(Duration::from_secs(10)).unwrap();
        b.detach();
        let (c, _c_rx) = joined(&b, t.path().join("c"));
        assert!(c.send_as(42, vec![src.join("d.txt")]));
        until_listed(&c);
        let paths = loop {
            let f = heard.recv_timeout(Duration::from_secs(10)).unwrap();
            if let Finished::Received { paths, .. } = f {
                break paths;
            }
        };
        drop(go);
        // The thread wakes, and has nothing to say of it.
        thread::sleep(Duration::from_millis(500));
        assert_eq!(fs::read(&paths[0]).unwrap(), b"drag");
    }

    #[test]
    fn a_new_session_copies_both_ways_past_threads_stuck_in_the_ones_before() {
        for sending in [false, true] {
            let t = TempDir::new("past-stuck");
            let src = t.path().join("src");
            fs::create_dir_all(&src).unwrap();
            for name in ["old.txt", "new.txt", "back.txt"] {
                fs::write(src.join(name), name).unwrap();
            }
            let (a, _a_rx, b, b_rx) = pair(&t);
            let heard = watched(&b, false);
            let mut held = Vec::new();
            let mut olds = Vec::new();
            let mut hang = |b: &Files, far: &Files| {
                let (at, go) = if sending { stuck_sending(b) } else { stuck(b) };
                let from = if sending { b } else { far };
                olds.push(from.send(vec![src.join("old.txt")]).unwrap());
                at.recv_timeout(Duration::from_secs(10)).unwrap();
                held.push(go);
            };
            let mut far = a;
            for i in 0..LEFT_MAX - 1 {
                hang(&b, &far);
                let started = Instant::now();
                b.detach();
                assert_eq!(going_in(&b.shared), 0);
                let (c, c_rx) = joined(&b, t.path().join(format!("in{i}")));
                b.send(vec![src.join("back.txt")]).unwrap();
                comes(&c_rx, "back.txt");
                c.send(vec![src.join("new.txt")]).unwrap();
                comes(&b_rx, "new.txt");
                let took = started.elapsed();
                assert!(took < CLOSE_WAIT + Duration::from_secs(3), "{i}: {took:?}");
                // Those left behind are not waited for again.
                let started = Instant::now();
                b.detach();
                let took = started.elapsed();
                assert!(took < Duration::from_secs(1), "{i}: again {took:?}");
                (far, _) = joined(&b, t.path().join(format!("again{i}")));
            }
            assert_eq!(lock(&b.shared.left).len(), LEFT_MAX - 1);

            // They get on, all at once, beside copies of the session now.
            let told = |f: &Finished, id: u64| match f {
                Finished::ReceiveFailed { id: i, .. } | Finished::SendFailed { id: i, .. } => {
                    *i == id
                }
                _ => false,
            };
            let before: Vec<Finished> = heard.try_iter().collect();
            for &id in &olds {
                assert_eq!(before.iter().filter(|f| told(f, id)).count(), 1);
            }
            let (c, c_rx) = joined(&b, t.path().join("last"));
            let (at, go) = stuck(&b);
            let new = c.send(vec![src.join("new.txt")]).unwrap();
            at.recv_timeout(Duration::from_secs(10)).unwrap();
            b.shared.refuse(77);
            held.clear();
            let deadline = Instant::now() + Duration::from_secs(10);
            while b.shared.hangs(|_| true) || !lock(&b.shared.left).is_empty() {
                assert!(Instant::now() < deadline, "still there");
                thread::sleep(Duration::from_millis(1));
            }
            assert!(lock(&b.shared.incoming).find(new).is_some());
            assert!(b.attached());
            drop(go);
            comes(&b_rx, "new.txt");
            b.send(vec![src.join("back.txt")]).unwrap();
            comes(&c_rx, "back.txt");
            assert!(b_rx.try_recv().is_err());
            for f in heard.try_iter() {
                assert!(olds.iter().all(|&id| !told(&f, id)), "told twice: {f:?}");
            }
            for id in olds {
                assert!(sending || !b.dir_of(id).exists());
            }
        }
    }

    #[test]
    fn copies_at_a_place_too_many_threads_hang_at_are_given_up_and_no_others() {
        for sending in [false, true] {
            let t = TempDir::new("hung-place");
            let [slow, fast] = ["slow", "fast"].map(|d| t.path().join(d));
            for dir in [&slow, &fast] {
                fs::create_dir_all(dir).unwrap();
                fs::write(dir.join("one.txt"), "one").unwrap();
                fs::write(dir.join("two.txt"), "two").unwrap();
            }
            let (mut far, _a_rx, b, b_rx) = pair(&t);
            let mut far_rx = mpsc::channel().1;
            let mut held = Vec::new();
            for i in 0..LEFT_MAX {
                assert!(!b.shared.hangs_at(&[slow.join("two.txt")]));
                let (at, go) = if sending {
                    stuck_sending(&b)
                } else {
                    stuck(&b)
                };
                let from = if sending { &b } else { &far };
                from.send(vec![slow.join("one.txt")]).unwrap();
                at.recv_timeout(Duration::from_secs(10)).unwrap();
                held.push(go);
                b.detach();
                (far, far_rx) = joined(&b, t.path().join(format!("in{i}")));
            }
            let heard = watched(&b, false);
            if sending {
                assert_eq!(b.send(vec![slow.join("two.txt")]), None);
                assert_eq!(b.send(vec![slow.clone()]), None);
                assert!(b.send(vec![fast.join("two.txt")]).is_some());
                comes(&far_rx, "two.txt");
                far.send(vec![slow.join("two.txt")]).unwrap();
                comes(&b_rx, "two.txt");
            } else {
                // Into the folder copies land in.
                let id = far.send(vec![fast.join("one.txt")]).unwrap();
                loop {
                    match heard.recv_timeout(Duration::from_secs(10)).unwrap() {
                        Finished::ReceiveFailed { id: f, .. } if f == id => break,
                        _ => {}
                    }
                }
                b.send(vec![slow.join("two.txt")]).unwrap();
                comes(&far_rx, "two.txt");
            }
            // One gets on: they go again.
            held.pop();
            let deadline = Instant::now() + Duration::from_secs(10);
            while b.shared.hangs(|_| true) {
                assert!(Instant::now() < deadline, "still there");
                thread::sleep(Duration::from_millis(1));
            }
            if sending {
                b.send(vec![slow.join("one.txt")]).unwrap();
                comes(&far_rx, "one.txt");
            } else {
                far.send(vec![fast.join("one.txt")]).unwrap();
                comes(&b_rx, "one.txt");
            }
        }
    }

    #[test]
    fn copies_made_while_the_channel_opens_wait_for_it() {
        let t = TempDir::new("expected");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        for name in ["one.txt", "drag.txt"] {
            fs::write(src.join(name), name).unwrap();
        }
        let one = || vec![src.join("one.txt")];
        let f = Files::new(t.path().join("in"), Box::new(|_| {}));
        let heard = watched(&f, false);
        assert_eq!(f.send(one()), None, "no channel expected");

        // It does not come.
        f.expect();
        let id = f.send(one()).unwrap();
        until_listed(&f);
        assert!(f.send_as(77, vec![src.join("drag.txt")]));
        until_listed(&f);
        assert!(heard.try_recv().is_err());
        assert_eq!(f.expected(), [77]);
        let failed: Vec<u64> = heard
            .try_iter()
            .map(|e| match e {
                Finished::SendFailed { id, .. } => id,
                e => panic!("{e:?}"),
            })
            .collect();
        assert_eq!(failed, [id, 77]);
        assert_eq!(f.send(one()), None);

        // The connection ends first.
        f.expect();
        let id = f.send(one()).unwrap();
        f.detach();
        assert!(matches!(heard.try_recv(), Ok(Finished::SendFailed { id: i, .. }) if i == id));
        assert!(f.expected().is_empty());

        // It comes: both go over it.
        f.expect();
        f.send(one()).unwrap();
        until_listed(&f);
        assert!(f.send_as(78, vec![src.join("drag.txt")]));
        until_listed(&f);
        let ((far, far_socket), (near, near_socket)) = ends();
        let c = Files::new(t.path().join("c-in"), Box::new(|_| {}));
        let got = watched(&c, false);
        c.attach(far, far_socket).unwrap();
        f.attach(near, near_socket).unwrap();
        assert!(f.expected().is_empty());
        for name in ["one.txt", "drag.txt"] {
            match got.recv_timeout(Duration::from_secs(10)).unwrap() {
                Finished::Received { paths, .. } => assert!(paths[0].ends_with(name)),
                e => panic!("{name}: {e:?}"),
            }
        }
    }

    #[test]
    fn a_new_channel_is_attached_at_once_and_starts_after_the_one_before_is_over() {
        let t = TempDir::new("attach-aside");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        for name in ["old.txt", "back.txt", "new.txt"] {
            fs::write(src.join(name), name).unwrap();
        }
        let (a, _a_rx, b, b_rx) = pair(&t);
        // The read thread of the first channel is held in its copy.
        let (held_tx, held_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let mut once = Some((held_tx, go_rx));
        *lock(&b.shared.after_write) = Some(Box::new(move |_| {
            if let Some((held, go)) = once.take() {
                let _ = held.send(());
                let _ = go.recv_timeout(Duration::from_secs(3));
            }
        }));
        a.send(vec![src.join("old.txt")]).unwrap();
        held_rx.recv_timeout(Duration::from_secs(10)).unwrap();

        let ((far, far_socket), (near, near_socket)) = ends();
        let (c_tx, c_rx) = mpsc::channel();
        let c_tx = Mutex::new(c_tx);
        let c = Files::new(
            t.path().join("c-in"),
            Box::new(move |formats| {
                let _ = lock(&c_tx).send(formats);
            }),
        );
        c.attach(far, far_socket).unwrap();
        let started = Instant::now();
        b.attach(near, near_socket).unwrap();
        let took = started.elapsed();
        assert!(took < Duration::from_secs(1), "attach took {took:?}");
        assert!(b.attached());

        // Both ways wait for the channel before to be over.
        b.send(vec![src.join("back.txt")]).unwrap();
        let new = c.send(vec![src.join("new.txt")]).unwrap();
        assert!(c_rx.recv_timeout(Duration::from_millis(500)).is_err());
        assert!(lock(&b.shared.incoming).find(new).is_none());
        assert_eq!(lock(&b.shared.out).queue.len(), 1);

        // Its end leaves the new channel and what waits for it alone.
        go_tx.send(()).unwrap();
        let back = files_of(&c_rx.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        assert!(back[0].ends_with("back.txt"));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let got = files_of(&b_rx.recv_timeout(left).unwrap()).unwrap();
            if got[0].ends_with("new.txt") {
                break;
            }
        }
        assert!(b.attached());
    }

    #[test]
    fn a_channel_that_does_not_start_leaves_the_one_before_to_wait_for() {
        for name in ["files-in", "files-out"] {
            let t = TempDir::new("unstarted");
            let src = t.path().join("old.txt");
            fs::write(&src, "old").unwrap();
            let (a, _a_rx, b, b_rx) = pair(&t);
            let (held_tx, held_rx) = mpsc::channel();
            let (go_tx, go_rx) = mpsc::channel::<()>();
            let mut once = Some((held_tx, go_rx));
            *lock(&b.shared.after_write) = Some(Box::new(move |_| {
                if let Some((held, go)) = once.take() {
                    let _ = held.send(());
                    let _ = go.recv_timeout(Duration::from_secs(10));
                }
            }));
            a.send(vec![src.clone()]).unwrap();
            held_rx.recv_timeout(Duration::from_secs(10)).unwrap();

            *lock(&b.shared.unstarted) = Some(name);
            // Each thread left would hold it.
            let holding = Arc::strong_count(&b.shared);
            for _ in 0..10 {
                let (_far, (near, near_socket)) = ends();
                assert!(b.attach(near, near_socket).is_err());
                assert!(!b.attached(), "{name}");
            }
            // The write thread of the first ended with it.
            assert!(Arc::strong_count(&b.shared) <= holding, "{name}");
            assert_eq!(b.send(vec![src.clone()]), None, "{name}");
            *lock(&b.shared.unstarted) = None;

            // The next one still waits for the first, held in its copy.
            let ((far, far_socket), (near, near_socket)) = ends();
            let c = Files::new(t.path().join("c-in"), Box::new(|_| {}));
            c.attach(far, far_socket).unwrap();
            b.attach(near, near_socket).unwrap();
            let new = t.path().join("new.txt");
            fs::write(&new, "new").unwrap();
            let id = c.send(vec![new]).unwrap();
            thread::sleep(Duration::from_millis(300));
            assert!(lock(&b.shared.incoming).find(id).is_none(), "{name}");
            go_tx.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let got = files_of(&b_rx.recv_timeout(left).unwrap()).unwrap();
                if got[0].ends_with("new.txt") {
                    break;
                }
            }
            assert!(b.attached(), "{name}");
        }
    }

    #[test]
    fn channels_that_replace_live_ones_are_all_taken() {
        let t = TempDir::new("replaced");
        let (_a, _a_rx, b, _b_rx) = pair(&t);
        let mut fars = Vec::new();
        for i in 0..12 {
            let (far, (near, near_socket)) = ends();
            fars.push(far);
            assert!(b.attach(near, near_socket).is_ok(), "{i}");
            let deadline = Instant::now() + Duration::from_secs(10);
            while !b.attached() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            thread::sleep(Duration::from_millis(30));
        }
        assert!(b.attached());
    }

    #[test]
    fn channels_replaced_while_waiting_for_one_that_does_not_end_do_not_pile_up() {
        let t = TempDir::new("waiting-max");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        for name in ["old.txt", "back.txt"] {
            fs::write(src.join(name), name).unwrap();
        }
        let (a, _a_rx, b, _b_rx) = pair(&t);
        let (held, go) = stuck(&b);
        a.send(vec![src.join("old.txt")]).unwrap();
        held.recv_timeout(Duration::from_secs(10)).unwrap();
        let holding = Arc::strong_count(&b.shared);
        let started = Instant::now();
        let mut fars = Vec::new();
        for i in 0..12 {
            let (far, (near, near_socket)) = ends();
            assert!(b.attach(near, near_socket).is_ok(), "{i}");
            fars.push(far);
        }
        let (_c, c_rx) = joined(&b, t.path().join("c-in"));
        b.send(vec![src.join("back.txt")]).unwrap();
        comes(&c_rx, "back.txt");
        let took = started.elapsed();
        // Twelve times as long, had each waited for the one before; a computer
        // busy with other tests took 4 s more than one wait.
        assert!(took < CLOSE_WAIT * 4, "{took:?}");
        // The one held, and the two of the last channel.
        assert!(Arc::strong_count(&b.shared) <= holding + 2);
        assert_eq!(lock(&b.shared.left).len(), 1);
        drop(go);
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
        let (a, _a_rx, b, b_rx) = pair(&t);
        // A received copy of many files, removed when the next one is in.
        let big = t.path().join("b-in").join(dir_name(7));
        fs::create_dir_all(&big).unwrap();
        for i in 0..20_000 {
            fs::write(big.join(format!("f{i:05}")), b"x").unwrap();
        }
        lock(&b.shared.incoming).keep(7, 20_000);

        let mut longest = Duration::ZERO;
        let mut calls = 0u32;
        let started = Instant::now();
        a.send(vec![src.join("small.txt")]);
        // Called off before it is in, it would leave the copy before alone.
        comes(&b_rx, "small.txt");
        // Waited for while files of it go: a loaded disk takes long.
        let left = || fs::read_dir(&big).map(|d| d.count()).unwrap_or(0);
        let (mut was, mut moved, mut looked) = (left(), Instant::now(), Instant::now());
        while big.exists() {
            let t0 = Instant::now();
            b.cancel_incoming();
            longest = longest.max(t0.elapsed());
            calls += 1;
            thread::sleep(Duration::from_micros(200));
            if looked.elapsed() >= Duration::from_secs(1) {
                looked = Instant::now();
                let now = left();
                if now < was {
                    (was, moved) = (now, Instant::now());
                }
                assert!(
                    moved.elapsed() < Duration::from_secs(10),
                    "the copy before is not being removed: {now} left"
                );
            }
        }
        let removing = started.elapsed();
        eprintln!("cancel_incoming took {longest:?} at most over {calls} calls, in {removing:?}");
        assert!(
            longest * 10 < removing,
            "cancel_incoming took {longest:?} at most over {calls} calls, in {removing:?}"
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
        *lock(&b.shared.after_write) = Some(Box::new(move |_| {
            if let Some((written, go)) = once.take() {
                let _ = written.send(());
                let _ = go.recv();
            }
        }));

        a.send(vec![src.join("big.bin")]);
        written_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        {
            let st = lock(&b.shared.incoming);
            assert_eq!(st.copies.len(), 1);
            assert!(
                st.copies[0].inc.is_none(),
                "the read thread has the copy out"
            );
        }
        b.cancel_incoming();
        assert!(lock(&b.shared.incoming).copies.is_empty());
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
        assert!(lock(&b.shared.incoming).copies.is_empty());
    }

    #[test]
    fn without_a_channel_nothing_is_sent() {
        let t = TempDir::new("nochan");
        let f = Files::new(t.path().join("in"), Box::new(|_| panic!("delivered")));
        assert!(!f.attached());
        assert_eq!(f.send(vec![t.path().to_path_buf()]), None);
        assert!(lock(&f.shared.out).queue.is_empty());
    }

    /// Calls `f`'s watcher into a channel; takes received copies when `take`.
    fn watched(f: &Files, take: bool) -> mpsc::Receiver<Finished> {
        watched_as(f, take, false)
    }

    /// [`watched`] of a receiver that knows every copy coming in as a
    /// drag's, for copies sent with [`Files::send_as`].
    fn watched_drags(f: &Files, take: bool) -> mpsc::Receiver<Finished> {
        watched_as(f, take, true)
    }

    fn watched_as(f: &Files, take: bool, drags: bool) -> mpsc::Receiver<Finished> {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        f.watch(Box::new(move |e| {
            if matches!(e, Finished::Receiving { .. }) {
                return drags;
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
        while lock(&b.shared.incoming).find(id).is_none() {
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
        match sent.recv_timeout(wait).unwrap() {
            Finished::SendFailed { id: i, .. } if i == id => {}
            // It may have gone out whole before the call.
            Finished::Sent { id: i } if i == id => {}
            other => panic!("{other:?}"),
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
        while lock(&b.shared.incoming).find(id).is_none() {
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

    /// The end of copy `id`, coming in whole at `to`, that `ends` tells.
    /// However slow a busy computer is, it is waited for while bytes of it
    /// come: 10 s without any, or two minutes in all, are too long.
    fn end_once_in(ends: &mpsc::Receiver<Finished>, to: &Files, id: u64) -> Finished {
        let got = || lock(&to.shared.incoming).find(id).map_or(0, |t| t.got);
        let since = Instant::now();
        let (mut had, mut grew) = (got(), since);
        loop {
            match ends.recv_timeout(Duration::from_millis(100)) {
                Ok(
                    e @ (Finished::Sent { id: i }
                    | Finished::SendFailed { id: i, .. }
                    | Finished::Received { id: i, .. }
                    | Finished::ReceiveFailed { id: i, .. }),
                ) if i == id => return e,
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("nobody tells its end"),
                _ => {}
            }
            let now = got();
            if now > had {
                (had, grew) = (now, Instant::now());
            }
            let (still, all) = (grew.elapsed(), since.elapsed());
            assert!(
                still < Duration::from_secs(10) && all < Duration::from_secs(120),
                "no end after {all:?}: {had} bytes came, none for {still:?}"
            );
        }
    }

    thread_local! {
        /// Called with each note of this thread.
        pub(super) static NOTED: std::cell::RefCell<Option<Box<dyn Fn(&str)>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// The notes this thread makes from now on, each with whether a lock of
    /// `f` was held that a drag crossing, or the server's hub, waits for.
    /// Other threads hold those for a moment only.
    fn noted(f: &Files) -> std::rc::Rc<std::cell::RefCell<Vec<(String, bool)>>> {
        let s = f.shared.clone();
        let notes = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let to = notes.clone();
        NOTED.set(Some(Box::new(move |msg| {
            let held = || {
                s.out.try_lock().is_err()
                    || s.incoming.try_lock().is_err()
                    || s.pasting.try_lock().is_err()
            };
            let until = Instant::now() + Duration::from_secs(1);
            while held() && Instant::now() < until {
                thread::sleep(Duration::from_millis(1));
            }
            to.borrow_mut().push((msg.to_owned(), held()));
        })));
        notes
    }

    #[test]
    fn nothing_is_noted_with_a_lock_held_that_the_input_waits_for() {
        let t = TempDir::new("noted");
        let f = Files::new(t.path().join("in"), Box::new(|_| {}));
        let s = &f.shared;
        let notes = noted(&f);
        let noted = || {
            let notes = notes.take();
            let held: Vec<&String> = notes.iter().filter(|n| n.1).map(|n| &n.0).collect();
            assert!(held.is_empty(), "with a lock held: {held:?}");
            notes.len()
        };
        let queued = |id, drag| Queued {
            id,
            drag,
            seq: 0,
            from: Vec::new(),
            what: Source::Listed(Vec::new()),
        };
        // Refused by the peer: being sent, queued and sent.
        {
            let mut out = lock(&s.out);
            out.active.push(Active {
                id: 1,
                drag: false,
                stop: None,
                moved: 0,
                from: Vec::new(),
            });
            out.queue.extend([queued(2, false), queued(4, true)]);
            out.sent.push_back(3);
        }
        for id in 1..=3 {
            assert!(s.refused_by_peer(id));
            assert_eq!(noted(), 1, "{id}");
        }
        // A newer clipboard change leaves the drag queued.
        f.cancel_outgoing(1);
        assert_eq!(noted(), 1);
        // Offers coming in; the newer one replaces the one before, and a
        // clipboard change leaves the drag's.
        let stop = AtomicBool::new(false);
        let files = [("a.bin".to_owned(), 100)];
        offered(s, 5, true, 0, (&files, &[]), None, &stop);
        offered(s, 6, false, 1, (&files, &[]), None, &stop);
        offered(s, 7, false, 2, (&files, &[]), None, &stop);
        assert!(noted() >= 4);
        f.cancel_incoming();
        assert!(noted() >= 2);
        // Called off before it went on the clipboard.
        f.paste_to(Some(Arc::new(FakePaste::default())));
        s.coming(8, &Arc::from(Vec::new()), false, &stop);
        assert_eq!(noted(), 1);
        NOTED.set(None);
    }

    #[test]
    fn a_copy_going_out_gets_on_by_its_own_bytes_or_those_it_waits_for() {
        let t = TempDir::new("moved");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let (a, _a_rx, b, _b_rx) = pair(&t);
        lock(&a.shared.out).fixed_slots = Some(1);
        let big = |name: &str| {
            let p = src.join(name);
            let f = fs::File::create(&p).unwrap();
            f.set_len(1 << 30).unwrap();
            p
        };
        assert_eq!(a.sending(1), None);
        assert!(a.send_as(1, vec![big("one.bin")]));
        until_listed(&a);
        receiving_other_than(&b, None);
        assert!(a.send_as(2, vec![big("two.bin")]));
        until_listed(&a);
        let two = |more: u64| {
            let until = Instant::now() + Duration::from_secs(10);
            while a.sending(2).is_none_or(|n| n <= more) {
                assert!(Instant::now() < until, "{:?}", a.sending(2));
                thread::sleep(Duration::from_millis(5));
            }
            a.sending(2).unwrap()
        };
        // It has no slot: the first one's bytes count.
        let n = two(0);
        assert!(two(n) > n);
        assert!(a.sending(1) > a.sending(2));
        // With its slot, its own do.
        a.cancel_sending(1);
        let until = Instant::now() + Duration::from_secs(10);
        while a.sending(1).is_some() {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(5));
        }
        let n = two(n);
        assert!(two(n) > n);
        a.cancel_sending(2);
        while a.sending(2).is_some() {
            assert!(Instant::now() < until + Duration::from_secs(10));
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits until `f` receives a copy other than `not`; returns its id.
    fn receiving_other_than(f: &Files, not: Option<u64>) -> u64 {
        let started = Instant::now();
        loop {
            let now = lock(&f.shared.incoming)
                .copies
                .iter()
                .map(|t| t.id)
                .find(|id| Some(*id) != not);
            if let Some(id) = now {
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
    fn files_copied_here_call_off_the_peers_copy_coming_in_but_a_drags() {
        for drag in [false, true] {
            let t = TempDir::new("files-over-files");
            let src = t.path().join("src");
            fs::create_dir_all(&src).unwrap();
            fs::write(src.join("big.bin"), vec![2u8; 16 << 20]).unwrap();
            fs::write(src.join("mine.txt"), b"mine").unwrap();
            let (a, a_rx, b, b_rx) = pair(&t);
            slowed(&b);
            let sent = watched(&a, false);
            let id = copy_id();
            let _got = watched_drag(&b, if drag { id } else { 0 });
            let id = if drag {
                assert!(a.send_as(id, vec![src.join("big.bin")]));
                until_listed(&a);
                id
            } else {
                a.send(vec![src.join("big.bin")]).unwrap()
            };
            assert_eq!(receiving_other_than(&b, None), id);
            let copied = vec![(MIME_FILES.to_owned(), uri_list(&[src.join("mine.txt")]))];
            assert_eq!(b.route(copied), None);
            let there = files_of(&a_rx.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
            assert_eq!(fs::read(&there[0]).unwrap(), b"mine");
            let deadline = Instant::now() + Duration::from_secs(20);
            while lock(&b.shared.incoming).find(id).is_some() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let over = b_rx.recv_timeout(Duration::from_millis(200));
            if drag {
                assert_eq!(end_of(&sent, id), Finished::Sent { id });
            } else {
                assert!(
                    over.is_err(),
                    "the older one goes over the files copied here"
                );
                assert!(matches!(end_of(&sent, id), Finished::SendFailed { .. }));
            }
        }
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
            true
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
        let copied_at = Instant::now();
        assert_eq!(copy(), crate::Delivery::Sent);
        let fourth = receiving_other_than(&b, Some(third));
        assert_eq!(
            end_once_in(&sent, &b, fourth),
            Finished::Sent { id: fourth }
        );
        // Whole on the other side now: taken again right after, it is not
        // sent again. On a loaded computer it may have taken too long.
        let again = copy();
        assert!(
            again == crate::Delivery::Echo || copied_at.elapsed() >= crate::gate::SAME_COPY,
            "{again:?}"
        );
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
        let end = end_once_in(&a_ends, &a, y);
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
                until_listed(&f);
                id
            };
            let started = Instant::now();
            while !lock(&f.shared.out).active.iter().any(|a| a.id == id) {
                assert!(started.elapsed() < wait, "{case}: the copy never started");
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(f.route(text()).map(|(_, t)| t), Some(text()), "{case}");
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
            // One for the clipboard, offered, is left to the peer, told of
            // the change after it: this far end does not call it off.
            if case == "drag" || case == "clipboard" {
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
            // The writer is held in the big copy, as in a socket nobody
            // reads, until the channel goes.
            f.shared.hold.store(true, Ordering::Release);
            let (conn, _far) = channel();
            f.attach(conn.0, conn.1).unwrap();
            let big = f.send(vec![src.join("big.bin")]).unwrap();
            let started = Instant::now();
            while !f.shared.holding.load(Ordering::Acquire) {
                assert!(started.elapsed() < wait, "the big copy never started");
                thread::sleep(Duration::from_millis(5));
            }
            let small = f.send(vec![src.join("small.txt")]).unwrap();
            assert!(
                lock(&f.shared.out).queue.iter().any(|q| q.id == small),
                "the small copy waits for the writer, stuck in the big one"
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
        let deadline = Instant::now() + Duration::from_secs(5);
        while !listing(&t.path().join("b-in")).is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            listing(&t.path().join("b-in")),
            Vec::<String>::new(),
            "the received one went with the next offer"
        );
    }

    #[test]
    fn a_side_without_a_clipboard_refuses_a_copy_for_it_but_takes_a_drags() {
        let t = TempDir::new("noclip");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.bin"), vec![3u8; 300_000]).unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        let (a_says, b_says) = (a.notices(), b.notices());
        let sent = watched(&a, false);
        let wait = Duration::from_secs(10);
        b.set_clipboard(false);

        let id = a.send(vec![src.join("a.bin")]).unwrap();
        assert_eq!(
            next_notice(&b_says),
            Notice::NotReceived {
                id,
                why: Reason::NoClipboard
            }
        );
        // The sender stops, or had sent it all already; only the receiver
        // tells its user.
        loop {
            match sent.recv_timeout(wait).unwrap() {
                Finished::SendFailed { id: i, why } if i == id => {
                    assert_eq!(why, WHY_REFUSED);
                    break;
                }
                Finished::Sent { id: i } if i == id => break,
                _ => {}
            }
        }
        quiet(&a_says);
        assert!(b_rx.recv_timeout(Duration::from_millis(200)).is_err());
        let deadline = Instant::now() + Duration::from_secs(5);
        while b.dir_of(id).exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!b.dir_of(id).exists(), "its folder is gone");

        // A drag's still comes in.
        let drag = copy_id();
        let (tx, took) = mpsc::channel();
        let tx = Mutex::new(tx);
        b.watch(Box::new(move |e| match e {
            Finished::Receiving { id, .. } => *id == drag,
            Finished::Received { id, paths } if *id == drag => {
                let _ = lock(&tx).send(paths.clone());
                true
            }
            _ => false,
        }));
        assert!(a.send_as(drag, vec![src.join("a.bin")]));
        until_listed(&a);
        let paths = took.recv_timeout(wait).unwrap();
        assert_eq!(fs::read(&paths[0]).unwrap(), vec![3u8; 300_000]);
        assert!(b_rx.recv_timeout(Duration::from_millis(200)).is_err());

        // With a clipboard again, a copy for it comes in.
        b.set_clipboard(true);
        a.send(vec![src.join("a.bin")]).unwrap();
        assert!(files_of(&b_rx.recv_timeout(wait).unwrap()).is_some());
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
        let mut sender = Conn::client_for(
            TcpStream::connect(addr).unwrap(),
            "pw",
            None,
            Channel::Files,
        )
        .unwrap();
        let (conn, socket) = server.join().unwrap();
        let f = Files::new(t.path().join("in"), Box::new(|_| panic!("delivered")));
        let says = f.notices();
        f.set_room(fixed(u64::MAX), None);
        // Its copies are drags': one does not replace those before it.
        f.watch(Box::new(|e| matches!(e, Finished::Receiving { .. })));
        f.attach(conn, socket).unwrap();
        // One up to 0.4.4 knows this kind of message, and leaves it alone.
        let len = proto::FILES_TAKE_METAS | proto::FILES_SAY_IN;
        assert_eq!(sender.recv().unwrap(), Msg::ClipAck { len });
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
            drag: false,
            seq: next_seq(),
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
                matches!(&got, Notice::NotReceived { id: i, why: Reason::Failed(_) } if *i == id),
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
                    drag: false,
                    seq: 0,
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
    fn copies_offered_at_once_all_wait_and_go_with_the_channel() {
        let t = TempDir::new("pileup");
        let (f, says, mut sender) = hostile(&t);
        let inbox = t.path().join("in");
        let n = 40u64;
        for id in 1..=n {
            sender
                .send(&Msg::FileOffer {
                    transfer_id: id,
                    drag: false,
                    seq: next_seq(),
                    files: vec![("f".into(), 1 << 20)],
                })
                .unwrap();
        }
        sender.send(&chunk(1, 0, 0, &[1u8; 1000])).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // The first piece is written once every offer before it was taken.
        while lock(&f.shared.incoming)
            .copies
            .first()
            .is_none_or(|t| t.got == 0)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        // None refused: each waits for its pieces, a folder and a mark each.
        assert_eq!(lock(&f.shared.incoming).copies.len(), n as usize);
        assert_eq!(listing(&inbox).len(), 2 * n as usize);
        // The channel going removes every unfinished copy.
        drop(sender);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !listing(&inbox).is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(listing(&inbox), Vec::<String>::new());
        let mut lost: Vec<u64> = (0..n)
            .map(|_| match next_notice(&says) {
                Notice::NotReceived {
                    id,
                    why: Reason::ConnectionLost,
                } => id,
                other => panic!("{other:?}"),
            })
            .collect();
        lost.sort();
        assert_eq!(lost, (1..=n).collect::<Vec<_>>());
        drop(f);
    }

    #[test]
    fn copies_offered_past_the_most_coming_in_at_once_are_refused() {
        let t = TempDir::new("flood");
        let (f, says, mut sender) = hostile(&t);
        let most = COMING_MAX as u64;
        let n = most + 10;
        // Empty files that never end: nothing in them counts against room.
        for id in 1..=n {
            sender
                .send(&Msg::FileOffer {
                    transfer_id: id,
                    drag: false,
                    seq: next_seq(),
                    files: vec![("f".into(), 0)],
                })
                .unwrap();
        }
        sender
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let refused: Vec<u64> = (0..n - most)
            .map(|_| match sender.recv().unwrap() {
                Msg::FileOffer {
                    transfer_id, files, ..
                } if files.is_empty() => transfer_id,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(refused, (most + 1..=n).collect::<Vec<_>>());
        assert_eq!(lock(&f.shared.incoming).copies.len(), most as usize);
        let told: Vec<u64> = (0..n - most)
            .map(|_| match next_notice(&says) {
                Notice::NotReceived {
                    id,
                    why: Reason::CopiesAtOnce,
                } => id,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(told, refused);
        drop(sender);
        drop(f);
    }

    #[test]
    fn the_copies_coming_in_hold_so_many_entries_and_names_at_most() {
        let mut st = In::default();
        let mut held = Taking::starting(1, 1, 0, &[]);
        held.listed = (COMING_ENTRIES_MAX - 2, COMING_NAMES_MAX - 13);
        st.copies.push(held);
        let file = |n: &str| (n.to_owned(), 0u64);
        // "a" takes 13 bytes in an offer: exactly what is left.
        assert_eq!(st.crowded(&[file("a")]), None);
        assert!(st.crowded(&[file("ab")]).is_some(), "a byte past");
        st.copies[0].listed.1 = 0;
        assert_eq!(st.crowded(&[file("a"), file("b")]), None);
        assert!(
            st.crowded(&[file("a"), file("b"), file("c")]).is_some(),
            "an entry past"
        );
    }

    #[test]
    fn copies_this_side_quits_are_told_apart_from_a_lost_connection() {
        let t = TempDir::new("quit");
        let (f, says, mut sender) = hostile(&t);
        sender
            .send(&Msg::FileOffer {
                transfer_id: 1,
                drag: false,
                seq: next_seq(),
                files: vec![("f".into(), 1 << 20)],
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&f.shared.incoming).copies.is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        f.quit();
        assert_eq!(
            next_notice(&says),
            Notice::NotReceived {
                id: 1,
                why: Reason::Quit
            }
        );
        assert!(!f.attached());
    }

    /// Sets the last change of `paths` to `ago` before now.
    fn changed_ago(ago: Duration, paths: &[PathBuf]) {
        let t = SystemTime::now() - ago;
        for p in paths {
            open_to_touch(p).unwrap().set_modified(t).unwrap();
        }
    }

    /// `p`, a file or a folder, opened so its times can be set: on Windows
    /// that takes the right to write its attributes, and a folder opens
    /// only with backup semantics.
    fn open_to_touch(p: &Path) -> std::io::Result<fs::File> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            fs::OpenOptions::new()
                .access_mode(FILE_WRITE_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(p)
        }
        #[cfg(not(windows))]
        {
            fs::File::open(p)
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
    fn copies_of_a_run_before_are_cleaned_while_the_next_one_runs() {
        let t = TempDir::new("before");
        let root = t.path();
        let copy = |id| {
            fs::create_dir_all(root.join(dir_name(id)).join("folder")).unwrap();
            root.join(dir_name(id))
        };
        changed_ago(Duration::from_secs(600), &[copy(1)]);
        unfinished(root, 2);
        changed_ago(Duration::from_secs(600), &[root.join(dir_name(2))]);
        // Too new at the start of the program.
        clean_stale(root, STALE_AFTER);
        assert!(root.join(dir_name(1)).exists());
        let began = SystemTime::now() - Duration::from_secs(60);
        // Received by this run, and perhaps still on the clipboard.
        copy(3);
        clean_before(root, began);
        let mark = format!("{}.part", dir_name(2));
        let mut left = vec![dir_name(2), mark, dir_name(3)];
        left.sort();
        assert_eq!(listing(root), left);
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
        // Files from 2100 and 1980 in one left alone say nothing.
        let [dir, sub, file, mark] = unfinished(root, 9);
        let other = sub.join("other");
        fs::write(&other, b"").unwrap();
        for (p, t) in [(&file, at(4_102_444_800)), (&other, at(315_532_800))] {
            open_to_touch(p).unwrap().set_modified(t).unwrap();
        }
        changed_ago(old, &[sub, dir, mark]);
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

    #[test]
    fn copies_never_completed_here_go_at_once_when_receiving_alone() {
        let t = TempDir::new("unfinished-alone");
        let root = t.path();
        let old = UNFINISHED_AFTER + Duration::from_secs(600);
        let recent = UNFINISHED_AFTER - Duration::from_secs(600);
        // Coming in when the program was killed, a moment ago and earlier.
        unfinished(root, 11);
        let [dir, sub, file, mark] = unfinished(root, 12);
        changed_ago(recent, &[dir, sub, mark]);
        changed_ago(old, &[file]);
        for id in [11, 12] {
            fs::write(transfer::part_mark(&root.join(dir_name(id))), b"pc-a\n").unwrap();
        }
        // Coming in on another computer sharing the folder.
        let [.., mark] = unfinished(root, 15);
        fs::write(&mark, b"pc-b").unwrap();
        // A mark made before marks held a name: 16 stays.
        unfinished(root, 16);
        // Received, and old received.
        fs::create_dir_all(root.join(dir_name(13))).unwrap();
        let old_done = root.join(dir_name(14));
        fs::create_dir_all(&old_done).unwrap();
        changed_ago(STALE_AFTER + Duration::from_secs(600), &[old_done]);
        let mut want = Vec::new();
        for id in [11, 12, 13, 15, 16] {
            want.push(dir_name(id));
            if id != 13 {
                want.push(format!("{}.part", dir_name(id)));
            }
        }
        clean(root, STALE_AFTER, None);
        assert_eq!(listing(root), want, "another may receive");
        clean(root, STALE_AFTER, Some("pc-a"));
        want.retain(|n| !n.starts_with(&dir_name(11)) && !n.starts_with(&dir_name(12)));
        assert_eq!(listing(root), want);
        assert_eq!(want.len(), 5);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_computer_is_the_kernels_host_name() {
        let kernel = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
        assert_eq!(this_computer(), Some(kernel.trim()));
    }

    #[test]
    fn copies_never_completed_keep_their_mark_while_they_stay() {
        let t = TempDir::new("unfinished-held");
        let root = t.path();
        let old = UNFINISHED_AFTER + Duration::from_secs(600);
        // Something reads from it where it is: removing it waits.
        let made = unfinished(root, 9);
        changed_ago(old, &made);
        let held = transfer::keep(&made[0]);
        clean_stale(root, Duration::from_secs(3600));
        assert_eq!(
            listing(root),
            vec![dir_name(9), format!("{}.part", dir_name(9))]
        );
        drop(held);
        let mut gone = false;
        for _ in 0..200 {
            if listing(root).is_empty() {
                gone = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(gone, "left {:?}", listing(root));
    }

    #[cfg(unix)]
    #[test]
    fn copies_never_completed_that_fail_to_go_keep_their_mark() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new("unfinished-stuck");
        let root = t.path();
        let old = UNFINISHED_AFTER + Duration::from_secs(600);
        let made = unfinished(root, 10);
        changed_ago(old, &made);
        let sub = &made[1];
        // Nothing in `sub` can be removed.
        fs::set_permissions(sub, fs::Permissions::from_mode(0o555)).unwrap();
        clean_stale(root, Duration::from_secs(3600));
        let left = listing(root);
        fs::set_permissions(sub, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(left, vec![dir_name(10), format!("{}.part", dir_name(10))]);
        assert!(sub.join("f").exists());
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
        let stream = TcpStream::connect(relay_addr).unwrap();
        let far = stream.try_clone().unwrap();
        let sender = Conn::client_for(stream, "pw", None, Channel::Files).unwrap();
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
                    drag: false,
                    seq: next_seq(),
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
    fn a_copy_changed_on_the_way_is_told_as_damaged() {
        use std::io::{Read, Write};
        let t = TempDir::new("damaged");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("one.bin"), vec![7u8; 4 << 20]).unwrap();
        // The server end, and in front of it a link that changes one byte
        // of what the client sends past its first megabyte.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let front = TcpListener::bind("127.0.0.1:0").unwrap();
        let front_addr = front.local_addr().unwrap();
        thread::spawn(move || {
            let (mut near, _) = front.accept().unwrap();
            let mut far = TcpStream::connect(addr).unwrap();
            let (mut near2, mut far2) = (near.try_clone().unwrap(), far.try_clone().unwrap());
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = far2.read(&mut buf) {
                    if n == 0 || near2.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                let _ = near2.shutdown(std::net::Shutdown::Both);
            });
            let mut buf = [0u8; 4096];
            let mut passed = 0usize;
            let mut changed = false;
            while let Ok(n) = near.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if !changed && passed + n > 1 << 20 {
                    buf[n / 2] ^= 0x01;
                    changed = true;
                }
                passed += n;
                if far.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            let _ = far.shutdown(std::net::Shutdown::Both);
        });
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            s.set_read_timeout(None).unwrap();
            let socket = s.try_clone().unwrap();
            let conn = Conn::server_for(
                s,
                "pw",
                &proto::Identity::generate().unwrap(),
                Channel::Files,
            )
            .unwrap();
            (conn, socket)
        });
        let s = TcpStream::connect(front_addr).unwrap();
        let socket = s.try_clone().unwrap();
        let client = Conn::client_for(s, "pw", None, Channel::Files).unwrap();
        let (server_conn, server_socket) = server.join().unwrap();
        let a = Files::new(t.path().join("a-in"), Box::new(|_| {}));
        let b = Files::new(t.path().join("b-in"), Box::new(|_| {}));
        a.attach(client, socket).unwrap();
        b.attach(server_conn, server_socket).unwrap();
        let says = b.notices();
        a.send(vec![src.join("one.bin")]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let why = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match says.recv_timeout(left) {
                Ok(Notice::NotReceived { why, .. }) => break why,
                Ok(_) => {}
                Err(e) => panic!("no notice of the copy: {e}"),
            }
        };
        assert_eq!(why, Reason::Damaged);
        assert!(!b.attached());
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
        // Told of once it is on the clipboard: maybe not yet.
        let end = Instant::now() + Duration::from_secs(20);
        let mut last = None;
        while !matches!(last, Some(Notice::Received { .. })) {
            let left = end.saturating_duration_since(Instant::now());
            match says.recv_timeout(left) {
                Ok(n) => last = Some(n),
                Err(_) => break,
            }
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
            self.offer_as(id, size, false);
        }

        /// Offers copy `id`, saying it is a drag's when `drag`.
        fn offer_as(&mut self, id: u64, size: u64, drag: bool) {
            self.offer_numbered(id, size, drag, next_seq());
        }

        /// Offers copy `id` as clipboard change `seq` of the sender.
        fn offer_numbered(&mut self, id: u64, size: u64, drag: bool, seq: u32) {
            self.sender
                .send(&Msg::FileOffer {
                    transfer_id: id,
                    drag,
                    seq,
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

        /// The copy that started coming in last, if any is.
        fn receiving(&self) -> Option<u64> {
            lock(&self.f.shared.incoming).copies.last().map(|t| t.id)
        }

        /// Waits until the read thread dealt with every message sent so
        /// far: it comes to a `Ping` sent after them.
        fn dealt_with(&mut self) {
            let pings = &self.f.shared.pings;
            let before = pings.load(Ordering::Acquire);
            self.sender.send(&Msg::Ping { t_us: 0 }).unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while pings.load(Ordering::Acquire) == before && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            assert!(
                pings.load(Ordering::Acquire) > before,
                "the read thread is held"
            );
        }

        /// Waits until copy `id` is coming in and the clipboard heard of it.
        fn wait_coming(&mut self, id: u64) {
            self.dealt_with();
            assert_eq!(self.receiving(), Some(id));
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
        let sender = Conn::client_for(
            TcpStream::connect(addr).unwrap(),
            "pw",
            None,
            Channel::Files,
        )
        .unwrap();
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
    fn a_copy_goes_on_the_clipboard_as_it_starts_and_is_read_as_it_comes() {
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
        let deadline = Instant::now() + Duration::from_secs(5);
        while feed.state() == stream::State::Coming && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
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

        // One that fails before its file is in: its reader fails after what
        // came, and it goes off.
        p.offer(2, 10);
        p.sender.send(&chunk(2, 0, 0, &[7u8; 6])).unwrap();
        p.wait_coming(2);
        let feed = p.feed(2);
        let mut r = feed.reader(0).unwrap();
        p.sender.send(&done(2, b"something else")).unwrap();
        let mut got = Vec::new();
        assert!(std::io::Read::read_to_end(&mut r, &mut got).is_err());
        assert!(got.len() <= 6, "nothing past what came");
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
    fn a_newer_copy_from_the_peer_leaves_one_a_paste_reads_to_come_in_whole() {
        let t = TempDir::new("paste-newer");
        let mut p = pasting(&t);
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        p.offer(1, body.len() as u64);
        p.part(1, 0, &body[..100_000]);
        p.wait_coming(1);
        let reader = {
            let mut r = p.feed(1).reader(0).unwrap();
            thread::spawn(move || {
                let mut got = Vec::new();
                std::io::Read::read_to_end(&mut r, &mut got).map(|_| got)
            })
        };

        // A newer copy takes the clipboard; the one a paste reads goes on.
        p.offer(2, 4);
        p.wait_coming(2);
        assert_eq!(lock(&p.f.shared.incoming).copies.len(), 2, "both come");
        p.part(1, 100_000, &body[100_000..]);
        p.sender.send(&done(1, &body)).unwrap();
        assert_eq!(
            sha(&reader.join().unwrap().unwrap()),
            sha(&body),
            "read whole"
        );
        // The paste has every byte before their digest is looked at.
        let deadline = Instant::now() + Duration::from_secs(10);
        while p.feed(1).state() == stream::State::Coming && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(p.feed(1).state(), stream::State::Done);
        assert!(matches!(
            next_notice(&p.says),
            Notice::Received {
                id: 1,
                pasted: true,
                ..
            }
        ));
        assert!(
            p.delivered
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "the one before does not go over the newer one"
        );
        assert!(lock(&p.paste.withdrawn).is_empty());

        // Nobody reads copy 2: copy 3 replaces it, and the peer stops it.
        p.offer(3, 4);
        p.wait_coming(3);
        assert!(matches!(
            next_notice(&p.says),
            Notice::NotReceived {
                id: 2,
                why: Reason::CalledOff
            }
        ));
        assert!(matches!(p.feed(2).state(), stream::State::Failed(_)));
        // The first copy the peer is told to stop: copy 1 never was.
        p.sender
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let stopped = loop {
            match p.sender.recv().unwrap() {
                Msg::FileOffer {
                    transfer_id, files, ..
                } if files.is_empty() => break transfer_id,
                _ => continue,
            }
        };
        assert_eq!(stopped, 2);
        assert_eq!(lock(&p.f.shared.incoming).copies.len(), 1);
        assert_eq!(p.receiving(), Some(3));
        assert!(
            lock(&p.paste.withdrawn).is_empty(),
            "off the clipboard already"
        );

        // A drag's coming is left by a newer copy, read or not.
        *lock(&p.drag) = Some(4);
        p.offer(4, 4);
        p.wait_coming(4);
        *lock(&p.drag) = None;
        p.offer(5, 4);
        p.wait_coming(5);
        let left: Vec<u64> = lock(&p.f.shared.incoming)
            .copies
            .iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(left, [4, 5], "copy 3 replaced, the drag's goes on");
    }

    /// Waits up to 10 s for `dir` to be gone.
    fn gone(dir: &Path) -> bool {
        let until = Instant::now() + Duration::from_secs(10);
        while dir.exists() && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        !dir.exists()
    }

    #[test]
    fn a_drags_copy_is_left_by_a_change_here_from_its_offer_on() {
        let t = TempDir::new("drag-starting");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"abc").unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        // Asked before the folder of the copy is made.
        let shared = Arc::downgrade(&b.shared);
        *lock(&b.shared.room) = Some((
            Arc::new(move |_: &Path| {
                clip_changed(&shared.upgrade().unwrap(), None, "a change here");
                Ok(u64::MAX)
            }),
            None,
        ));
        let wait = Duration::from_secs(10);
        assert!(a.send_as(copy_id(), vec![src.join("a.txt")]));
        until_listed(&a);
        assert!(b_rx.recv_timeout(wait).is_ok(), "the drag's came in");
        // One for the clipboard is called off.
        a.send(vec![src.join("a.txt")]).unwrap();
        assert!(b_rx.recv_timeout(Duration::from_secs(1)).is_err());
    }

    #[test]
    fn a_pasted_copy_goes_once_neither_the_clipboard_nor_a_paste_holds_it() {
        let t = TempDir::new("paste-gone");
        let mut p = pasting(&t);
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        p.offer(1, body.len() as u64);
        p.part(1, 0, &body[..100_000]);
        p.wait_coming(1);
        let reader = {
            let mut r = p.feed(1).reader(0).unwrap();
            thread::spawn(move || {
                let mut got = Vec::new();
                std::io::Read::read_to_end(&mut r, &mut got).map(|_| (got, r))
            })
        };
        // A newer copy takes the clipboard; the one a paste reads comes in
        // whole, and the newer one too.
        p.offer(2, 4);
        p.wait_coming(2);
        p.part(1, 100_000, &body[100_000..]);
        p.sender.send(&done(1, &body)).unwrap();
        let (got, still_open) = reader.join().unwrap().unwrap();
        assert_eq!(sha(&got), sha(&body), "read whole");
        p.part(2, 0, b"abcd");
        p.sender.send(&done(2, b"abcd")).unwrap();
        let mut ended = [next_notice(&p.says), next_notice(&p.says)].map(|n| match n {
            Notice::Received {
                id, pasted: true, ..
            } => Some(id),
            Notice::Received { id, .. } => Some(id | 0x100),
            _ => None,
        });
        ended.sort();
        assert_eq!(
            ended,
            [Some(1), Some(0x102)],
            "1 pasted, 2 on the clipboard"
        );
        let (one, two) = (p.f.dir_of(1), p.f.dir_of(2));
        assert!(one.is_dir(), "its paste still has a file open");
        assert!(two.is_dir());

        // The paste lets go of copy 1, which the clipboard no longer holds.
        drop(still_open);
        lock(&p.paste.offered).retain(|f| f.id() != 1);
        assert!(gone(&one), "copy 1 stays after its paste");
        assert!(two.is_dir(), "the clipboard still holds copy 2");
        assert_eq!(
            std::fs::read(two.join("a.bin")).unwrap(),
            b"abcd",
            "pasted again"
        );

        // The clipboard takes something else.
        lock(&p.paste.offered).clear();
        assert!(gone(&two), "copy 2 stays off the clipboard");
        // Its mark goes after it.
        assert!(gone(&transfer::part_mark(&two)), "no mark left");
    }

    #[test]
    fn a_clipboard_change_on_the_peer_calls_off_its_copies_before_it_no_paste_reads() {
        let t = TempDir::new("peer-change");
        let mut p = pasting(&t);
        p.offer(1, 4);
        p.wait_coming(1);
        let mut r = p.feed(1).reader(0).unwrap();
        p.offer(2, 100);
        p.wait_coming(2);
        p.offer_as(3, 100, true);
        p.wait_coming(3);
        p.sender
            .send(&Msg::FileClipChange { seq: next_seq() })
            .unwrap();
        p.offer(4, 100);
        p.wait_coming(4);
        let left: Vec<u64> = lock(&p.f.shared.incoming)
            .copies
            .iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(left, [1, 3, 4], "copy 2 called off");
        assert!(matches!(
            next_notice(&p.says),
            Notice::NotReceived {
                id: 2,
                why: Reason::CalledOff
            }
        ));
        assert!(matches!(p.feed(2).state(), stream::State::Failed(_)));
        assert_eq!(*lock(&p.paste.withdrawn), [2], "taken off the clipboard");
        p.sender
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let stopped = loop {
            match p.sender.recv().unwrap() {
                Msg::FileOffer {
                    transfer_id, files, ..
                } if files.is_empty() => break transfer_id,
                _ => continue,
            }
        };
        assert_eq!(stopped, 2, "the peer stops it");

        // The one a paste reads comes in whole, and stays off the clipboard.
        p.sender.send(&chunk(1, 0, 0, b"abcd")).unwrap();
        p.sender.send(&done(1, b"abcd")).unwrap();
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut r, &mut got).unwrap();
        assert_eq!(got, b"abcd");
        assert!(matches!(
            next_notice(&p.says),
            Notice::Received {
                id: 1,
                pasted: true,
                ..
            }
        ));
        assert!(
            p.delivered
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "not over the newer change"
        );
        assert_eq!(*lock(&p.paste.withdrawn), [2]);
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
        p.dealt_with();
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
        assert_eq!(
            p.receiving(),
            Some(1),
            "a clipboard copy is called off, the drag's coming with it goes on"
        );
        assert_eq!(lock(&p.f.shared.incoming).copies.len(), 1);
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

    /// The ends of copies `ids` that `rx` tells, sent or not, received or
    /// not, in the order of `ids`.
    fn ends_of(rx: &mpsc::Receiver<Finished>, ids: &[u64]) -> Vec<Finished> {
        let mut ends: Vec<Option<Finished>> = vec![None; ids.len()];
        while ends.iter().any(Option::is_none) {
            let e = rx.recv_timeout(Duration::from_secs(30)).unwrap();
            let id = match &e {
                Finished::Sent { id }
                | Finished::SendFailed { id, .. }
                | Finished::Received { id, .. }
                | Finished::ReceiveFailed { id, .. } => *id,
                Finished::Receiving { .. } => continue,
            };
            if let Some(i) = ids.iter().position(|x| *x == id)
                && ends[i].is_none()
            {
                ends[i] = Some(e);
            }
        }
        ends.into_iter().flatten().collect()
    }

    /// Waits until `f` receives every copy of `ids` and `ready` says so of
    /// what it knows of them.
    fn coming_in(f: &Files, ids: &[u64], ready: impl Fn(&Taking) -> bool) {
        let started = Instant::now();
        loop {
            {
                let st = lock(&f.shared.incoming);
                if ids.iter().all(|id| st.find(*id).is_some_and(&ready)) {
                    return;
                }
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the copies never came"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn two_copies_sent_at_once_take_turns_and_both_arrive_whole() {
        let t = TempDir::new("two-at-once");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let one: Vec<u8> = (0..16u32 << 20).map(|i| (i % 251) as u8).collect();
        let two: Vec<u8> = (0..3u32 << 20).map(|i| (i % 241) as u8).collect();
        fs::write(src.join("one.bin"), &one).unwrap();
        fs::write(src.join("two.bin"), &two).unwrap();
        let (a, _a_rx, b, _b_rx) = pair(&t);
        let sent = watched(&a, false);
        let got = watched_drags(&b, true);
        let order = Arc::new(Mutex::new(Vec::new()));
        let o = order.clone();
        *lock(&b.shared.after_write) = Some(Box::new(move |id| lock(&o).push(id)));
        let (x, y) = (copy_id(), copy_id());
        assert!(a.send_as(x, vec![src.join("one.bin")]));
        until_listed(&a);
        assert!(a.send_as(y, vec![src.join("two.bin")]));
        until_listed(&a);
        assert_eq!(
            ends_of(&sent, &[x, y]),
            [Finished::Sent { id: x }, Finished::Sent { id: y }]
        );
        let ends = ends_of(&got, &[x, y]);
        for (end, (id, name, body)) in ends
            .iter()
            .zip([(x, "one.bin", &one), (y, "two.bin", &two)])
        {
            let path = b.dir_of(id).join(name);
            assert_eq!(
                *end,
                Finished::Received {
                    id,
                    paths: vec![path.clone()]
                }
            );
            assert_eq!(sha(&fs::read(&path).unwrap()), sha(body), "{name}");
        }
        // Their pieces took turns: the small one did not wait for the large
        // one to end, nor went whole before it went on.
        let order = lock(&order).clone();
        let turns = order.windows(2).filter(|w| w[0] != w[1]).count();
        let pieces = two.len() / proto::FILE_CHUNK_MAX;
        println!("{} pieces written, {turns} turns", order.len());
        assert!(turns >= pieces, "{turns} turns in {} pieces", order.len());
    }

    #[test]
    fn a_copy_called_off_on_either_side_leaves_the_one_going_with_it() {
        let t = TempDir::new("one-of-two");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![8u8; 64 << 20]).unwrap();
        let small: Vec<u8> = (0..4u32 << 20).map(|i| (i % 239) as u8).collect();
        fs::write(src.join("small.bin"), &small).unwrap();
        for side in ["sender", "receiver"] {
            let u = TempDir::new(&format!("one-of-two-{side}"));
            let (a, _a_rx, b, _b_rx) = pair(&u);
            let sent = watched(&a, false);
            let got = watched_drags(&b, true);
            let (x, y) = (copy_id(), copy_id());
            // The read thread is held at the first piece of each: of the big
            // one until both are queued, of the small one until the big one
            // is called off.
            let (queued_tx, queued_rx) = mpsc::channel::<()>();
            let (both_tx, both_rx) = mpsc::channel::<()>();
            let (go_tx, go_rx) = mpsc::channel::<()>();
            let mut gates = vec![(x, queued_rx, None), (y, go_rx, Some(both_tx))];
            *lock(&b.shared.after_write) = Some(Box::new(move |id| {
                if let Some(i) = gates.iter().position(|g| g.0 == id) {
                    let (_, go, tell) = gates.remove(i);
                    if let Some(tell) = tell {
                        let _ = tell.send(());
                    }
                    let _ = go.recv();
                }
            }));
            assert!(a.send_as(x, vec![src.join("big.bin")]));
            until_listed(&a);
            assert!(a.send_as(y, vec![src.join("small.bin")]));
            until_listed(&a);
            queued_tx.send(()).unwrap();
            both_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the small copy never came");
            {
                let st = lock(&b.shared.incoming);
                assert!(
                    st.find(x).is_some() && st.find(y).is_some(),
                    "{side}: both are coming in"
                );
            }
            match side {
                "sender" => a.cancel_sending(x),
                _ => b.cancel_copy(x),
            }
            go_tx.send(()).unwrap();
            let why = if side == "sender" {
                WHY_CALLED_OFF
            } else {
                WHY_REFUSED
            };
            assert_eq!(
                ends_of(&sent, &[x, y]),
                [
                    Finished::SendFailed {
                        id: x,
                        why: why.into()
                    },
                    Finished::Sent { id: y }
                ],
                "{side}"
            );
            let ends = ends_of(&got, &[x, y]);
            assert!(
                matches!(&ends[0], Finished::ReceiveFailed { id, .. } if *id == x),
                "{side}: {:?}",
                ends[0]
            );
            let path = b.dir_of(y).join("small.bin");
            assert_eq!(
                ends[1],
                Finished::Received {
                    id: y,
                    paths: vec![path.clone()]
                },
                "{side}"
            );
            assert_eq!(sha(&fs::read(&path).unwrap()), sha(&small), "{side}");
            let deadline = Instant::now() + Duration::from_secs(5);
            while b.dir_of(x).exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(!b.dir_of(x).exists(), "{side}: what came of it is removed");
        }
    }

    #[test]
    fn a_newer_clipboard_copy_replaces_one_still_coming_but_not_a_drag() {
        let t = TempDir::new("clip-replaces");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let big: Vec<u8> = (0..32u32 << 20).map(|i| (i % 233) as u8).collect();
        fs::write(src.join("big.bin"), &big).unwrap();
        fs::write(src.join("small.txt"), b"small").unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        let sent = watched(&a, false);
        let drag = copy_id();
        let got = watched_drag(&b, drag);
        // The read thread is held at the first piece of each: of the drag's
        // until both are queued, of the other until the newer one is.
        let (queued_tx, queued_rx) = mpsc::channel::<()>();
        let (both_tx, both_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let mut at_drag = Some(queued_rx);
        let mut at_other = Some((both_tx, go_rx));
        *lock(&b.shared.after_write) = Some(Box::new(move |id| {
            if id == drag {
                if let Some(queued) = at_drag.take() {
                    let _ = queued.recv();
                }
            } else if let Some((both, go)) = at_other.take() {
                let _ = both.send(());
                let _ = go.recv();
            }
        }));
        assert!(a.send_as(drag, vec![src.join("big.bin")]));
        until_listed(&a);
        let first = a.send(vec![src.join("big.bin")]).unwrap();
        queued_tx.send(()).unwrap();
        both_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the copies never came");
        {
            let st = lock(&b.shared.incoming);
            assert!(st.find(drag).is_some() && st.find(first).is_some());
        }
        let second = a.send(vec![src.join("small.txt")]).unwrap();
        go_tx.send(()).unwrap();
        // The receiver calls it off as the newer one starts there.
        assert_eq!(
            ends_of(&sent, &[drag, first, second]),
            [
                Finished::Sent { id: drag },
                Finished::SendFailed {
                    id: first,
                    why: WHY_REFUSED.into()
                },
                Finished::Sent { id: second }
            ]
        );
        let ends = ends_of(&got, &[drag, first, second]);
        assert!(matches!(&ends[0], Finished::Received { id, .. } if *id == drag));
        assert!(matches!(&ends[1], Finished::ReceiveFailed { id, .. } if *id == first));
        assert!(matches!(&ends[2], Finished::Received { id, .. } if *id == second));
        assert_eq!(
            sha(&fs::read(b.dir_of(drag).join("big.bin")).unwrap()),
            sha(&big)
        );
        // Not taken by the watcher: both that came in went to the clipboard.
        let mut delivered: Vec<PathBuf> = (0..2)
            .flat_map(|_| files_of(&b_rx.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap())
            .collect();
        delivered.sort();
        let mut want = vec![
            b.dir_of(drag).join("big.bin"),
            b.dir_of(second).join("small.txt"),
        ];
        want.sort();
        assert_eq!(delivered, want);
    }

    /// [`watched`] of a receiver that knows copy `drag` as a drag's, and
    /// takes no copy that came in.
    fn watched_drag(f: &Files, drag: u64) -> mpsc::Receiver<Finished> {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        f.watch(Box::new(move |e| {
            if let Finished::Receiving { id, .. } = e {
                return *id == drag;
            }
            let _ = lock(&tx).send(e.clone());
            false
        }));
        rx
    }

    /// Has `f` write the pieces it receives slowly, as a slow disk does, so
    /// that a large copy is still coming when the test acts.
    fn slowed(f: &Files) {
        *lock(&f.shared.after_write) = Some(Box::new(|_| {
            thread::sleep(Duration::from_millis(2));
        }));
    }

    #[test]
    fn a_newer_clipboard_copy_leaves_one_a_paste_reads_to_arrive_whole() {
        let t = TempDir::new("clip-replaces-read");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let big: Vec<u8> = (0..16u32 << 20).map(|i| (i % 227) as u8).collect();
        fs::write(src.join("big.bin"), &big).unwrap();
        fs::write(src.join("small.txt"), b"small").unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        let sent = watched(&a, false);
        let got = watched(&b, false);
        let paste = Arc::new(FakePaste::default());
        b.paste_to(Some(paste.clone()));
        // The read thread notes the copy of each piece it writes, and is held
        // at the first one until the newer copy is sent.
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let mut held = Some(go_rx);
        let order = Arc::new(Mutex::new(Vec::new()));
        let o = order.clone();
        *lock(&b.shared.after_write) = Some(Box::new(move |id| {
            lock(&o).push(id);
            if let Some(go) = held.take() {
                let _ = go.recv();
            }
        }));
        let first = a.send(vec![src.join("big.bin")]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let feed = loop {
            if let Some(f) = lock(&paste.offered).iter().find(|f| f.id() == first) {
                break f.clone();
            }
            assert!(Instant::now() < deadline, "never on the clipboard");
            thread::sleep(Duration::from_millis(2));
        };
        // A paste reads it as it comes.
        let reader = {
            let mut r = feed.reader(0).unwrap();
            thread::spawn(move || {
                let mut got = Vec::new();
                std::io::Read::read_to_end(&mut r, &mut got).map(|_| got)
            })
        };
        let second = a.send(vec![src.join("small.txt")]).unwrap();
        go_tx.send(()).unwrap();
        assert_eq!(
            ends_of(&sent, &[first, second]),
            [Finished::Sent { id: first }, Finished::Sent { id: second }]
        );
        let ends = ends_of(&got, &[first, second]);
        assert!(matches!(&ends[0], Finished::Received { id, .. } if *id == first));
        assert!(matches!(&ends[1], Finished::Received { id, .. } if *id == second));
        // The newer one came in while the one read was still coming.
        let order = lock(&order).clone();
        let newer_at = order.iter().position(|&id| id == second);
        let read_last = order.iter().rposition(|&id| id == first);
        assert!(
            newer_at.is_some() && newer_at < read_last,
            "{newer_at:?} {read_last:?}"
        );
        assert_eq!(sha(&reader.join().unwrap().unwrap()), sha(&big));
        assert_eq!(
            sha(&fs::read(b.dir_of(first).join("big.bin")).unwrap()),
            sha(&big)
        );
        let on: Vec<u64> = lock(&paste.offered).iter().map(|f| f.id()).collect();
        assert_eq!(on, [first, second], "the newer one took the clipboard");
        assert!(
            b_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the one read does not go over the newer one"
        );
        assert!(lock(&paste.withdrawn).is_empty());
    }

    #[test]
    fn a_drags_copy_is_known_by_its_offer_before_the_watcher_knows_it() {
        let t = TempDir::new("offer-says-drag");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let big: Vec<u8> = (0..4u32 << 20).map(|i| (i % 229) as u8).collect();
        fs::write(src.join("big.bin"), &big).unwrap();
        fs::write(src.join("small.txt"), b"small").unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        let sent = watched(&a, false);
        let drag = copy_id();
        // The receiver's watcher does not know the drag as it comes (its
        // `DragFiles` is late), and takes it once in, as a drop does.
        let (tx, got) = mpsc::channel();
        let tx = Mutex::new(tx);
        b.watch(Box::new(move |e| {
            let _ = lock(&tx).send(e.clone());
            matches!(e, Finished::Received { id, .. } if *id == drag)
        }));
        let paste = Arc::new(FakePaste::default());
        b.paste_to(Some(paste.clone()));
        slowed(&b);
        // The sender is held at the drag's first piece until the copy for
        // the clipboard is listed behind it, so its offer goes before the
        // rest of the drag's however long this thread takes: the folder of
        // a drag's copy that is in goes when the next copy starts.
        let (held, go) = stuck_sending(&a);
        assert!(a.send_as(drag, vec![src.join("big.bin")]));
        until_listed(&a);
        held.recv_timeout(Duration::from_secs(10)).unwrap();
        coming_in(&b, &[drag], |t| !t.entries.is_empty());
        let clip = a.send(vec![src.join("small.txt")]).unwrap();
        until_listed(&a);
        go.send(()).unwrap();
        assert_eq!(
            ends_of(&sent, &[drag, clip]),
            [Finished::Sent { id: drag }, Finished::Sent { id: clip }]
        );
        let ends = ends_of(&got, &[drag, clip]);
        assert!(
            matches!(&ends[0], Finished::Received { id, .. } if *id == drag),
            "the newer copy for the clipboard leaves the drag's: {:?}",
            ends[0]
        );
        assert!(matches!(&ends[1], Finished::Received { id, .. } if *id == clip));
        assert_eq!(
            sha(&fs::read(b.dir_of(drag).join("big.bin")).unwrap()),
            sha(&big)
        );
        let on: Vec<u64> = lock(&paste.offered).iter().map(|f| f.id()).collect();
        assert_eq!(on, [clip], "the drag's never went on the clipboard");
        assert!(lock(&paste.withdrawn).is_empty());
        assert!(
            b_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "nothing goes over the copy on the clipboard"
        );
    }

    #[test]
    fn a_newer_clipboard_change_on_the_sender_leaves_one_a_paste_reads_to_arrive_whole() {
        let t = TempDir::new("text-leaves-read");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let big: Vec<u8> = (0..16u32 << 20).map(|i| (i % 233) as u8).collect();
        fs::write(src.join("big.bin"), &big).unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        let sent = watched(&a, false);
        let got = watched(&b, false);
        let paste = Arc::new(FakePaste::default());
        b.paste_to(Some(paste.clone()));
        slowed(&b);
        let first = a.send(vec![src.join("big.bin")]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let feed = loop {
            if let Some(f) = lock(&paste.offered).iter().find(|f| f.id() == first) {
                break f.clone();
            }
            assert!(Instant::now() < deadline, "never on the clipboard");
            thread::sleep(Duration::from_millis(2));
        };
        let reader = {
            let mut r = feed.reader(0).unwrap();
            thread::spawn(move || {
                let mut got = Vec::new();
                std::io::Read::read_to_end(&mut r, &mut got).map(|_| got)
            })
        };
        // Text copied on the sender: what `route` does there, and what its
        // `ClipOffer` does here.
        let change = a.shared.changes.fetch_add(1, Ordering::Relaxed);
        a.cancel_outgoing(change);
        assert!(b.peer_change(change));
        assert_eq!(ends_of(&sent, &[first]), [Finished::Sent { id: first }]);
        assert!(matches!(
            &ends_of(&got, &[first])[0],
            Finished::Received { id, .. } if *id == first
        ));
        assert_eq!(sha(&reader.join().unwrap().unwrap()), sha(&big));
        assert!(
            b_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the one read does not go over the newer change"
        );
        assert!(lock(&paste.withdrawn).is_empty());
    }

    #[test]
    fn a_newer_clipboard_change_on_the_sender_calls_off_what_no_paste_reads_in_channel_order() {
        let t = TempDir::new("text-calls-off");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![3u8; 16 << 20]).unwrap();
        fs::write(src.join("small.txt"), b"small").unwrap();
        let (a, _a_rx, b, b_rx) = pair(&t);
        let sent = watched(&a, false);
        let got = watched(&b, false);
        slowed(&b);
        let first = a.send(vec![src.join("big.bin")]).unwrap();
        coming_in(&b, &[first], |t| !t.entries.is_empty());
        // The change's `ClipOffer` is not here yet: the file channel tells
        // the receiver, before the copy after it.
        a.cancel_outgoing(a.shared.changes.fetch_add(1, Ordering::Relaxed));
        let second = a.send(vec![src.join("small.txt")]).unwrap();
        assert_eq!(
            ends_of(&sent, &[first, second]),
            [
                Finished::SendFailed {
                    id: first,
                    why: WHY_REFUSED.into()
                },
                Finished::Sent { id: second }
            ]
        );
        let ends = ends_of(&got, &[first, second]);
        assert!(matches!(&ends[0], Finished::ReceiveFailed { id, .. } if *id == first));
        assert!(matches!(&ends[1], Finished::Received { id, .. } if *id == second));
        let delivered = files_of(&b_rx.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        assert_eq!(delivered, [b.dir_of(second).join("small.txt")]);
    }

    #[test]
    fn the_sender_tells_a_newer_clipboard_change_between_the_offers_before_and_after_it() {
        let t = TempDir::new("text-marker");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![5u8; 4 << 20]).unwrap();
        fs::write(src.join("small.txt"), b"small").unwrap();
        let (f, _says, mut far) = hostile(&t);
        // The writer is held in the first copy's pieces, its offer out.
        f.shared.hold.store(true, Ordering::Release);
        let first = f.send(vec![src.join("big.bin")]).unwrap();
        let started = Instant::now();
        while !f.shared.holding.load(Ordering::Acquire) {
            assert!(started.elapsed() < Duration::from_secs(10), "never sent");
            thread::sleep(Duration::from_millis(2));
        }
        let drag = copy_id();
        assert!(f.send_as(drag, vec![src.join("small.txt")]));
        until_listed(&f);
        f.cancel_outgoing(f.shared.changes.fetch_add(1, Ordering::Relaxed));
        let second = f.send(vec![src.join("small.txt")]).unwrap();
        f.shared.hold.store(false, Ordering::Release);
        far.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut seen = Vec::new();
        while !seen.contains(&format!("offer {second:x}")) {
            match far.recv().unwrap() {
                Msg::FileOffer {
                    transfer_id, files, ..
                } if files.is_empty() => seen.push(format!("off {transfer_id:x}")),
                Msg::FileOffer { transfer_id, .. } => seen.push(format!("offer {transfer_id:x}")),
                Msg::FileClipChange { .. } => seen.push("change".into()),
                _ => {}
            }
        }
        assert_eq!(
            seen,
            [
                format!("offer {first:x}"),
                "change".into(),
                format!("offer {drag:x}"),
                format!("offer {second:x}")
            ],
            "the copy before goes on, told out of date; the drag's and the one after are newer"
        );
    }

    #[test]
    fn a_newer_clipboard_change_on_the_receiver_leaves_a_drag_coming_with_a_clipboard_copy() {
        let t = TempDir::new("change-leaves-drag");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let big: Vec<u8> = (0..32u32 << 20).map(|i| (i % 229) as u8).collect();
        fs::write(src.join("big.bin"), &big).unwrap();
        let (a, _a_rx, b, _b_rx) = pair(&t);
        let sent = watched(&a, false);
        let drag = copy_id();
        let (tx, got) = mpsc::channel();
        let tx = Mutex::new(tx);
        b.watch(Box::new(move |e| {
            if let Finished::Receiving { id, .. } = e {
                return *id == drag;
            }
            let _ = lock(&tx).send(e.clone());
            true
        }));
        assert!(a.send_as(drag, vec![src.join("big.bin")]));
        until_listed(&a);
        let clip = a.send(vec![src.join("big.bin")]).unwrap();
        coming_in(&b, &[drag], |t| t.drag);
        coming_in(&b, &[clip], |t| t.inc.is_some() || t.total > 0);
        b.cancel_incoming();
        assert_eq!(
            ends_of(&sent, &[drag, clip]),
            [
                Finished::Sent { id: drag },
                Finished::SendFailed {
                    id: clip,
                    why: WHY_REFUSED.into()
                }
            ]
        );
        let ends = ends_of(&got, &[drag, clip]);
        assert!(matches!(&ends[0], Finished::Received { id, .. } if *id == drag));
        assert!(matches!(&ends[1], Finished::ReceiveFailed { id, .. } if *id == clip));
        assert_eq!(
            sha(&fs::read(b.dir_of(drag).join("big.bin")).unwrap()),
            sha(&big)
        );
    }

    #[test]
    fn a_late_empty_offer_calls_off_only_its_copy() {
        let t = TempDir::new("late-empty");
        let mut p = pasting(&t);
        p.offer(1, 100);
        p.wait_coming(1);
        // Read by a paste: the newer copy leaves it.
        let _r = p.feed(1).reader(0).unwrap();
        p.offer(2, 4);
        p.wait_coming(2);
        // One of a copy not coming in leaves the others: it is told, as a
        // drop may wait for it.
        p.sender.send(&empty_offer(3)).unwrap();
        assert_eq!(
            next_notice(&p.says),
            Notice::NotReceived {
                id: 3,
                why: Reason::CalledOff
            }
        );
        assert_eq!(lock(&p.f.shared.incoming).copies.len(), 2);
        p.sender.send(&empty_offer(1)).unwrap();
        assert_eq!(
            next_notice(&p.says),
            Notice::NotReceived {
                id: 1,
                why: Reason::CalledOff
            }
        );
        assert_eq!(lock(&p.f.shared.incoming).copies.len(), 1);
        assert_eq!(p.receiving(), Some(2));
        assert!(matches!(p.feed(1).state(), stream::State::Failed(_)));
        p.sender.send(&chunk(2, 0, 0, b"abcd")).unwrap();
        p.sender.send(&done(2, b"abcd")).unwrap();
        assert!(matches!(
            next_notice(&p.says),
            Notice::Received { id: 2, .. }
        ));
        assert_eq!(p.feed(2).state(), stream::State::Done);
        assert!(
            lock(&p.paste.withdrawn).is_empty(),
            "the clipboard holds the second, offered after the first"
        );
        assert!(
            p.delivered
                .recv_timeout(Duration::from_millis(200))
                .is_err(),
            "on the clipboard since it began"
        );
    }

    #[test]
    fn an_older_clipboard_offer_after_a_newer_copy_is_dropped_and_leaves_it() {
        let t = TempDir::new("older-offer");
        let mut p = pasting(&t);
        // Text copied on the peer, then files: the files' offer comes first.
        let text = next_seq();
        p.offer(1, 100);
        p.wait_coming(1);
        assert!(!p.f.peer_change(text), "older than the copy");
        assert_eq!(p.receiving(), Some(1), "the copy goes on");
        // The text's word on the file channel comes late too.
        p.sender.send(&Msg::FileClipChange { seq: text }).unwrap();
        p.dealt_with();
        assert_eq!(p.receiving(), Some(1), "the copy goes on");

        // A change newer than the copy calls it off.
        assert!(p.f.peer_change(next_seq()));
        assert_eq!(
            next_notice(&p.says),
            Notice::NotReceived {
                id: 1,
                why: Reason::CalledOff
            }
        );
        assert_eq!(p.receiving(), None);
    }

    #[test]
    fn an_older_copy_after_a_newer_clipboard_change_is_refused() {
        let t = TempDir::new("older-copy");
        let mut p = pasting(&t);
        // Files copied on the peer, then text: the text comes first.
        let files = next_seq();
        assert!(p.f.peer_change(next_seq()));
        p.offer_numbered(1, 100, false, files);
        assert_eq!(
            next_notice(&p.says),
            Notice::NotReceived {
                id: 1,
                why: Reason::CalledOff
            }
        );
        assert_eq!(p.receiving(), None);
        assert!(lock(&p.paste.offered).is_empty(), "never on the clipboard");
        p.sender
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let stopped = loop {
            match p.sender.recv().unwrap() {
                Msg::FileOffer {
                    transfer_id, files, ..
                } if files.is_empty() => break transfer_id,
                _ => continue,
            }
        };
        assert_eq!(stopped, 1, "the peer stops it");

        // A drag's is no clipboard change: it comes in.
        *lock(&p.drag) = Some(2);
        p.offer_numbered(2, 100, true, files);
        p.wait_coming(2);
        // A copy newer than the change comes in, and on the clipboard.
        p.offer(3, 100);
        p.wait_coming(3);
        let left: Vec<u64> = lock(&p.f.shared.incoming)
            .copies
            .iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(left, [2, 3]);
        let on: Vec<u64> = lock(&p.paste.offered).iter().map(|f| f.id()).collect();
        assert_eq!(on, [3], "the drag's never went on the clipboard");
    }

    #[test]
    fn the_peers_changes_are_numbered_anew_once_its_channel_goes() {
        let t = TempDir::new("seq-reset");
        let f = Files::new(t.path().join("in"), Box::new(|_| {}));
        assert!(f.peer_change(5));
        assert!(f.peer_change(5), "the same change again");
        assert!(!f.peer_change(4));
        f.detach();
        assert!(f.peer_change(0), "another run of the peer");
    }

    #[test]
    fn a_copy_a_paste_reads_past_a_clipboard_change_is_not_taken_off_what_came_after() {
        let t = TempDir::new("read-past");
        let mut p = pasting(&t);
        for (id, change) in [(1, "here"), (2, "on the peer"), (3, "files here")] {
            p.offer(id, 100);
            p.wait_coming(id);
            let _r = p.feed(id).reader(0).unwrap();
            match change {
                "here" => p.f.cancel_incoming(),
                "files here" => {
                    let list = uri_list(&[t.path().to_path_buf()]);
                    assert_eq!(p.f.route(vec![(MIME_FILES.to_owned(), list)]), None);
                }
                _ => assert!(p.f.peer_change(next_seq())),
            }
            assert_eq!(p.receiving(), Some(id), "{change}: the paste reads it");
            p.f.cancel_copy(id);
            assert_eq!(
                next_notice(&p.says),
                Notice::NotReceived {
                    id,
                    why: Reason::CalledOff
                }
            );
            assert!(
                lock(&p.paste.withdrawn).is_empty(),
                "{change}: the clipboard holds what came after it"
            );
        }
    }

    #[test]
    fn a_clipboard_copy_called_off_before_its_offer_is_not_told_to_the_peer() {
        let t = TempDir::new("never-offered");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![5u8; 4 << 20]).unwrap();
        fs::write(src.join("small.txt"), b"small").unwrap();
        let (f, _says, mut far) = hostile(&t);
        let sent = watched(&f, false);
        // The writer is held in the first copy's pieces, its offer out.
        f.shared.hold.store(true, Ordering::Release);
        let first = f.send(vec![src.join("big.bin")]).unwrap();
        let started = Instant::now();
        while !f.shared.holding.load(Ordering::Acquire) {
            assert!(started.elapsed() < Duration::from_secs(10), "never sent");
            thread::sleep(Duration::from_millis(2));
        }
        let queued = f.send(vec![src.join("small.txt")]).unwrap();
        let change = f.shared.changes.fetch_add(1, Ordering::Relaxed);
        f.cancel_outgoing(change);
        assert_eq!(
            ends_of(&sent, &[queued]),
            [Finished::SendFailed {
                id: queued,
                why: WHY_CALLED_OFF.into()
            }]
        );
        let after = f.send(vec![src.join("small.txt")]).unwrap();
        f.shared.hold.store(false, Ordering::Release);
        far.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut seen = Vec::new();
        while !seen
            .iter()
            .any(|s: &String| s.starts_with(&format!("offer {after:x}")))
        {
            match far.recv().unwrap() {
                Msg::FileOffer {
                    transfer_id, files, ..
                } if files.is_empty() => seen.push(format!("off {transfer_id:x}")),
                Msg::FileOffer {
                    transfer_id, seq, ..
                } => seen.push(format!("offer {transfer_id:x} {seq}")),
                Msg::FileClipChange { seq } => seen.push(format!("change {seq}")),
                _ => {}
            }
        }
        assert_eq!(
            seen,
            [
                format!("offer {first:x} 0"),
                "change 2".into(),
                format!("offer {after:x} 3")
            ],
            "the copy never offered is not told; each says its number"
        );
    }

    #[test]
    fn the_room_for_a_copy_counts_what_is_left_of_the_others_coming_in() {
        let t = TempDir::new("room-sum");
        let mut p = pasting(&t);
        let mib = 1u64 << 20;
        // Room for a copy of 1 MiB and the margin, not for two.
        let free = space::MARGIN_MIN + mib + mib / 2;
        p.f.set_room(fixed(free), None);
        p.offer(1, mib);
        p.wait_coming(1);
        p.offer(2, mib);
        assert_eq!(
            next_notice(&p.says),
            Notice::NotReceived {
                id: 2,
                why: Reason::NoSpace {
                    needs: space::MARGIN_MIN + 2 * mib,
                    free
                }
            }
        );
        assert_eq!(p.receiving(), Some(1), "the first goes on");
        // Once the first is in, another fits.
        let body = vec![3u8; mib as usize];
        p.part(1, 0, &body);
        p.sender.send(&done(1, &body)).unwrap();
        assert!(matches!(
            next_notice(&p.says),
            Notice::Received { id: 1, .. }
        ));
        p.offer(3, mib);
        p.wait_coming(3);
    }

    #[test]
    fn copies_past_the_slots_are_offered_at_once_and_wait_their_turn() {
        let t = TempDir::new("most-at-once");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![9u8; 2 << 20]).unwrap();
        let f = Files::new(t.path().join("in"), Box::new(|_| {}));
        let sent = watched(&f, false);
        lock(&f.shared.out).fixed_slots = Some(3);
        // Nobody reads the far end yet, so the writer is stuck with the
        // copies it took: all of them, listed before it starts.
        let (conn, far) = channel();
        f.expect();
        let ids: Vec<u64> = (0..10).map(|_| copy_id()).collect();
        for &id in &ids {
            assert!(f.send_as(id, vec![src.join("big.bin")]));
            until_listed(&f);
        }
        f.attach(conn.0, conn.1).unwrap();
        f.expected();
        let deadline = Instant::now() + Duration::from_secs(10);
        let taken = || {
            let out = lock(&f.shared.out);
            (out.active.len(), out.running)
        };
        while taken() != (10, 3) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(300));
        assert_eq!(taken(), (10, 3), "all taken and offered, three going");
        // One called off while it waits: the peer is told.
        let last = ids[9];
        f.cancel_sending(last);
        let drain = thread::spawn(move || {
            use std::io::Read;
            let mut b = vec![0u8; 1 << 16];
            while matches!((&far).read(&mut b), Ok(n) if n > 0) {}
        });
        let ends = ends_of(&sent, &ids);
        let mut want: Vec<Finished> = ids.iter().map(|&id| Finished::Sent { id }).collect();
        want[9] = Finished::SendFailed {
            id: last,
            why: WHY_CALLED_OFF.into(),
        };
        assert_eq!(ends, want);
        assert_eq!(lock(&f.shared.out).peak.0, 3, "never more than the slots");
        f.detach();
        drain.join().unwrap();
    }

    #[test]
    fn many_small_copies_and_a_few_large_ones_at_once_all_arrive_whole() {
        let t = TempDir::new("many");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let mut copies = Vec::new();
        let mut make = |name: String, len: usize, seed: u32| {
            let body: Vec<u8> = (0..len as u32)
                .map(|i| (i.wrapping_mul(seed) >> 3) as u8)
                .collect();
            fs::write(src.join(&name), &body).unwrap();
            copies.push((copy_id(), name, sha(&body)));
        };
        for i in 0..200u32 {
            make(format!("small{i:03}.bin"), 1000 + 97 * i as usize, i + 7);
        }
        for i in 0..20u32 {
            make(format!("mid{i:02}.bin"), (2 << 20) + i as usize, i + 301);
        }
        for i in 0..3u32 {
            make(format!("large{i}.bin"), 24 << 20, i + 503);
        }
        let (a, _a_rx, b, _b_rx) = pair(&t);
        let sent = watched(&a, false);
        let read = Arc::new(Mutex::new(Vec::new()));
        let got = {
            let (tx, rx) = mpsc::channel();
            let tx = Mutex::new(tx);
            let read = read.clone();
            b.watch(Box::new(move |e| {
                match e {
                    Finished::Receiving { .. } => return true,
                    Finished::Received { paths, .. } => lock(&read).extend(
                        paths
                            .iter()
                            .map(|p| (p.clone(), fs::read(p).map(|b| sha(&b)).ok())),
                    ),
                    _ => {}
                }
                let _ = lock(&tx).send(e.clone());
                true
            }));
            rx
        };
        let started = Instant::now();
        for (id, name, _) in &copies {
            assert!(a.send_as(*id, vec![src.join(name)]));
        }
        let ids: Vec<u64> = copies.iter().map(|c| c.0).collect();
        let ends = ends_of(&sent, &ids);
        assert!(
            ends.iter().all(|e| matches!(e, Finished::Sent { .. })),
            "{ends:?}"
        );
        for ((id, name, digest), end) in copies.iter().zip(ends_of(&got, &ids)) {
            let path = b.dir_of(*id).join(name);
            assert_eq!(
                end,
                Finished::Received {
                    id: *id,
                    paths: vec![path.clone()]
                }
            );
            let whole = lock(&read)
                .iter()
                .find(|(p, _)| *p == path)
                .and_then(|(_, d)| d.clone());
            assert_eq!(whole.as_ref(), Some(digest), "{name}");
        }
        let (big, small, slots) = lock(&a.shared.out).peak;
        println!(
            "{} copies in {:.1} s; at once at most {big} (slots up to {slots}) and {small} small",
            copies.len(),
            started.elapsed().as_secs_f64()
        );
        assert!(
            big <= slots && slots <= COPIES_MAX,
            "{big} going, {slots} slots"
        );
        assert!(small <= SMALL_AT_ONCE, "{small} small going");
        assert!(small > 1, "small copies went at once beside the others");
    }

    #[test]
    fn a_copy_waiting_its_turn_longer_than_the_stall_is_not_given_up() {
        // A copy is given up when nothing came for it for the stall; it is
        // told while the other one's pieces come. A run in which the test or
        // the read thread was held up that long (a loaded machine) sent
        // nothing in that time, says nothing of that, and goes again.
        for _ in 0..3 {
            match waits_its_turn() {
                Ok(()) => return,
                Err(gap) => eprintln!("nothing came for {gap:?}: again"),
            }
        }
        panic!("nothing came for the stall in every run");
    }

    /// [`a_copy_waiting_its_turn_longer_than_the_stall_is_not_given_up`]
    /// once: `Err` with the longest time copy 2 was told nothing, when that
    /// was the stall or more.
    fn waits_its_turn() -> Result<(), Duration> {
        let t = TempDir::new("wait-turn");
        let mut p = pasting(&t);
        let stall = Duration::from_secs(3);
        *lock(&p.f.shared.stall) = Some(stall);
        let body: Vec<u8> = (0..700_000u32).map(|i| (i % 211) as u8).collect();
        // A drag's, which the copy after it does not replace.
        *lock(&p.drag) = Some(1);
        // As the watcher of `pasting`, noting when copy 2 is told.
        let told = Arc::new(Mutex::new(Vec::new()));
        {
            let (drag, told) = (p.drag.clone(), told.clone());
            p.f.watch(Box::new(move |e| match e {
                Finished::Receiving { id, .. } | Finished::Received { id, .. } => {
                    if *id == 2 {
                        lock(&told).push(Instant::now());
                    }
                    *lock(&drag) == Some(*id)
                }
                _ => false,
            }));
        }
        p.offer(1, body.len() as u64);
        p.wait_coming(1);
        // Offered while the first goes, on the clipboard, and read at once.
        let offered = Instant::now();
        p.offer(2, 4);
        p.wait_coming(2);
        let reader = {
            let mut r = p.feed(2).reader(0).unwrap();
            thread::spawn(move || {
                let mut got = Vec::new();
                let r = std::io::Read::read_to_end(&mut r, &mut got).map(|_| got);
                (r, Instant::now())
            })
        };
        // The longest copy 2 was told nothing until `end`.
        let untold = |end: Instant| {
            let mut at = vec![offered];
            at.extend(lock(&told).iter().copied().filter(|t| *t <= end));
            at.push(end);
            at.windows(2).map(|w| w[1] - w[0]).max().unwrap()
        };
        // Nothing of it comes for over twice the stall while the first does.
        let waited = Instant::now();
        for (i, c) in body.chunks(10_000).enumerate() {
            p.sender.send(&chunk(1, 0, i as u64 * 10_000, c)).unwrap();
            thread::sleep(Duration::from_millis(100));
        }
        p.sender.send(&done(1, &body)).unwrap();
        assert!(waited.elapsed() > 2 * stall);
        if !reader.is_finished() {
            p.sender.send(&chunk(2, 0, 0, b"abcd")).unwrap();
            p.sender.send(&done(2, b"abcd")).unwrap();
        }
        let (got, ended) = reader.join().unwrap();
        if got.is_err() && untold(ended) >= stall {
            return Err(untold(ended));
        }
        assert_eq!(
            got.expect("given up before nothing came for the stall"),
            b"abcd"
        );
        Ok(())
    }

    #[test]
    fn the_copies_at_once_follow_what_makes_them_go_faster() {
        // A link on which `n` copies at once go `speed(n)` bytes a second
        // and the channel is full (`full`) or not.
        let run = |speed: &dyn Fn(usize) -> f64, full: bool, windows: u32| {
            let t0 = Instant::now();
            let mut s = Slots::new(t0);
            let mut seen = Vec::new();
            for w in 1..=windows {
                let n = s.now;
                let secs = PACE_EVERY.as_secs_f64();
                let blocked = if full { PACE_EVERY } else { Duration::ZERO };
                s.sent((speed(n) * secs) as u64, blocked);
                if let Some(c) = s.look(t0 + PACE_EVERY * w, true) {
                    println!(
                        "{} -> {}: {} -> {}",
                        c.from,
                        c.to,
                        mib(c.before as u64),
                        mib(c.after as u64)
                    );
                }
                seen.push(s.now);
            }
            seen
        };
        let mb = 1e6;
        // Each copy goes 10 MB/s up to 7 at once, no faster past that.
        let fast = run(&|n| n.min(7) as f64 * 10.0 * mb, false, 40);
        println!("fast: {fast:?}");
        assert_eq!(fast.iter().max(), Some(&8), "tried one past what pays");
        assert!(fast[10..].iter().all(|n| (7..=8).contains(n)), "{fast:?}");
        // A link that is full whatever the number: none is tried.
        let slow = run(&|_| 2.0 * mb, true, 20);
        assert!(slow.iter().all(|n| *n == COPIES_START), "{slow:?}");
        // One more at once going no faster is taken back.
        let flat = run(&|_| 50.0 * mb, false, 20);
        println!("flat: {flat:?}");
        assert!(
            flat.iter()
                .all(|n| (COPIES_START..=COPIES_START + 1).contains(n))
        );
        assert_eq!(*flat.last().unwrap(), COPIES_START, "{flat:?}");
        // Too many files open: never more than one less than were going.
        let mut s = Slots::new(Instant::now());
        s.starved(3);
        assert_eq!((s.now, s.ceiling), (2, 2));
        s.starved(1);
        assert_eq!((s.now, s.ceiling), (COPIES_MIN, COPIES_MIN));
    }

    #[test]
    fn closing_does_not_wait_for_a_clipboard_that_does_not_answer() {
        /// Takes every ask and never answers.
        struct Silent;
        impl Paste for Silent {
            fn offer(&self, _: Arc<Feed>) -> Answer {
                Answer::new()
            }
            fn withdraw(&self, _: u64) {}
        }
        let t = TempDir::new("silent-paste");
        let (f, _says, mut sender) = hostile(&t);
        // A copy for the clipboard, not a drag's.
        f.watch(Box::new(|_| false));
        f.paste_to(Some(Arc::new(Silent)));
        sender
            .send(&Msg::FileOffer {
                transfer_id: 1,
                drag: false,
                seq: next_seq(),
                files: vec![("a.bin".into(), 100)],
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while lock(&f.shared.asking).is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(lock(&f.shared.asking).is_some(), "waits for the clipboard");
        let t0 = Instant::now();
        f.detach();
        let took = t0.elapsed();
        println!("detach took {took:?}");
        assert!(took < OFFER_WAIT / 2, "detach took {took:?}");
    }

    #[test]
    fn a_channel_that_fails_takes_its_queue_with_it_and_takes_no_more() {
        let t = TempDir::new("chan-fails");
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("big.bin"), vec![5u8; 64 << 20]).unwrap();
        let big = || vec![src.join("big.bin")];
        let f = Files::new(t.path().join("in"), Box::new(|_| {}));
        let sent = watched(&f, false);
        // Nobody reads the far end: the writer gets stuck in the first copy.
        let (conn, far) = channel();
        f.attach(conn.0, conn.1).unwrap();
        let first = copy_id();
        assert!(f.send_as(first, big()));
        until_listed(&f);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !lock(&f.shared.out).active.iter().any(|a| a.id == first) && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        // Stuck once no more of it goes, not a while after it began: the
        // second would go beside it before that.
        let moved = || lock(&f.shared.out).active.first().map(|a| a.moved);
        let (mut last, mut since) = (moved(), Instant::now());
        while since.elapsed() < Duration::from_millis(500) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
            let now = moved();
            if now != last {
                (last, since) = (now, Instant::now());
            }
        }
        let second = copy_id();
        assert!(f.send_as(second, big()));
        until_listed(&f);
        assert!(lock(&f.shared.out).queue.iter().any(|q| q.id == second));
        // The peer goes.
        far.shutdown(Shutdown::Both).unwrap();
        drop(far);
        let ends = ends_of(&sent, &[first, second]);
        assert!(
            ends.iter()
                .all(|e| matches!(e, Finished::SendFailed { .. })),
            "{ends:?}"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while f.attached() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!f.attached(), "the channel is gone");
        assert!(!f.send_as(copy_id(), big()), "nothing is queued for it");
        assert!(lock(&f.shared.out).queue.is_empty());
        // Attached again, copies go on the new channel.
        let (conn, _far) = channel();
        f.attach(conn.0, conn.1).unwrap();
        assert!(f.attached());
        assert!(f.send_as(copy_id(), big()));
        until_listed(&f);
    }

    #[test]
    fn a_message_that_does_not_belong_here_is_logged_by_its_kind_alone() {
        let m = Msg::ClipOffer {
            seq: 1,
            formats: vec![("text/plain".into(), b"hunter2".to_vec())],
        };
        assert_eq!(ignored(&m), "ignoring ClipOffer on the file channel");
    }
}
