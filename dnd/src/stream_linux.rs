//! A drop of files still coming in, on Linux: the copy of a [`Feed`]
//! mounted as files of their full size ([`crate::stream_fs`]) for the drag
//! (or the clipboard, for a paste) to carry, and kept mounted until the
//! target is done reading it.
//!
//! The drag carries `<root>/<id>/<name>`, `<root>` being
//! `$XDG_RUNTIME_DIR/floe/stream` (else `$XDG_CACHE_HOME/floe/stream` or
//! `~/.cache/floe/stream`); the clipboard `<root>/paste/<id>/<name>`
//! ([`PASTE`]). A read there reads the file of the copy as far as
//! it came and waits for the rest ([`crate::stream::Reader`]), so a file
//! manager copying it out shows the copy coming in, and fails when it stops
//! coming or does not check out.
//!
//! Once the copy is in or failed, the mount goes when nothing was read of
//! it for [`QUIET`] after every file was read to its end or the copy failed,
//! or for [`UNREAD`] when some file was not (the target took the paths
//! only, or waits for the user), and no file of it is open: the unmount is
//! a plain one, which the kernel refuses while one is. A file held open and
//! unread for [`HOLD_MAX`] is let go of anyway. A mount whose drag was
//! called off ([`CalledOff`]) goes as one of a copy that failed. The
//! [`Feed`], and with it the copy's folder, lives as long as the mount.
//!
//! A copy the target gives up on while it still comes in is called off
//! ([`stop_copies_with`]): a file manager whose copy the user cancels says
//! nothing of it here, it only closes the file it was copying. So when
//! every file of the copy is closed, in each of its mounts (a copy can be
//! mounted for a drag and for a paste at once), the one closed last of
//! those read [`LOOK`] bytes at least was not read to its end, no file was
//! ever read to its end, and none is opened again for [`GIVEN_UP`], the
//! copy is called off. A file read to its end once means a copy that went
//! through a file, so the gap before the next one calls nothing off. A
//! file closed with less than [`LOOK`] read does not count: that is a look
//! at its start (its type, a thumbnail, a file manager showing the folder
//! or asking whether to replace a file with it), or a copy that opens the
//! file, closes it unread and asks the user whether to replace one.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
use rustix::io::Errno;

use crate::Log;
use crate::stream::{Feed, Reader, State};
use crate::stream_fs::{self, Entry, Mounted, Stream, StreamError};

/// How long nothing is read before a mount whose files were all read goes.
pub const QUIET: Duration = Duration::from_secs(2);
/// How long nothing is read before a mount with files nobody read goes.
pub const UNREAD: Duration = Duration::from_secs(600);
/// How long nothing is read before a mount goes though a file of it is open.
pub const HOLD_MAX: Duration = Duration::from_secs(3600);
/// How often a mount looks whether it can go.
const CHECK: Duration = Duration::from_millis(500);
/// How long a mount waits before trying again when a file of it was open.
const BUSY_RETRY: Duration = Duration::from_secs(5);
/// How long no file of a copy coming in may be open, after the last was
/// closed read in part, before the copy is called off as given up on.
pub const GIVEN_UP: Duration = Duration::from_secs(3);
/// How far a file must have been read when it is closed to count as a
/// copy of it given up on. A look at its start reads less: a file manager
/// showing the file, or asking whether to replace a file with it, reads
/// 32 KiB of it with the kernel's read-ahead, which goes to 128 KiB on a
/// FUSE mount by default; a copy reads on at once.
pub const LOOK: u64 = 1 << 20;
/// Readers kept per file between reads.
const POOL: usize = 2;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Calls off the copy of the id it is given.
type Stop = Arc<dyn Fn(u64) + Send + Sync>;

/// Calls off copies given up on, and where that is logged
/// ([`stop_copies_with`]).
static STOP_COPY: Mutex<Option<(Stop, Log)>> = Mutex::new(None);

/// Has a copy coming in that the target gave up on (see the module
/// comment) called off by `stop`, which calls off the copy of the id it is
/// given, logging to `log`. Without it, such a copy goes on coming in for
/// nothing.
pub fn stop_copies_with(log: Log, stop: impl Fn(u64) + Send + Sync + 'static) {
    *lock(&STOP_COPY) = Some((Arc::new(stop), log));
}

/// When a copy coming in counts as given up on, and what calls it off.
#[derive(Clone)]
struct GiveUp {
    /// [`GIVEN_UP`].
    after: Duration,
    /// In place of what [`stop_copies_with`] set.
    stop: Option<(Stop, Log)>,
}

const GIVE_UP: GiveUp = GiveUp {
    after: GIVEN_UP,
    stop: None,
};

/// Where mounts go: `$XDG_RUNTIME_DIR/floe/stream`, else
/// `$XDG_CACHE_HOME/floe/stream` or `~/.cache/floe/stream`.
pub fn root() -> Option<PathBuf> {
    let abs = |v: &str| {
        std::env::var_os(v)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    abs("XDG_RUNTIME_DIR")
        .or_else(|| abs("XDG_CACHE_HOME"))
        .or_else(|| abs("HOME").map(|h| h.join(".cache")))
        .map(|b| b.join("floe").join("stream"))
}

/// The folder in [`root`] where copies on the clipboard are mounted, apart
/// from those of drags: one copy can be both, and two mounts cannot share a
/// folder.
pub const PASTE: &str = "paste";

/// The FUSE mount helper (`fusermount3`, else `fusermount`), as `fuser`
/// looks for it.
fn helper() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("FUSERMOUNT_PATH") {
        return Some(PathBuf::from(p));
    }
    let path = std::env::var_os("PATH")?;
    ["fusermount3", "fusermount"].iter().find_map(|name| {
        std::env::split_paths(&path)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    })
}

/// Whether drops can go before their files are in here (FUSE and its
/// mount helper are there). The first call clears what an earlier run left
/// in [`root`].
pub fn ready(log: Log) -> bool {
    static CLEARED: Once = Once::new();
    let root = root();
    if let Some(r) = &root {
        CLEARED.call_once(|| clear_stale(r, log));
    }
    root.is_some() && Path::new("/dev/fuse").exists() && helper().is_some()
}

/// Whether `name` is that of a mount ([`stream_fs::mount`]).
fn mount_name(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// How long [`clear_stale`] waits for a mount to list its files.
const LIST_WAIT: Duration = Duration::from_secs(1);

/// Unmounts the mounts in `root` and in its [`PASTE`] whose program is gone
/// (listing them fails with `ENOTCONN`) and removes their folders, and the
/// empty folders of mounts gone already. Those of a program still running
/// stay.
pub fn clear_stale(root: &Path, log: Log) {
    clear_stale_in(root, log);
    clear_stale_in(&root.join(PASTE), log);
}

fn clear_stale_in(root: &Path, log: Log) {
    let Ok(dir) = fs::read_dir(root) else {
        return;
    };
    for e in dir.flatten() {
        if !e.file_name().to_str().is_some_and(mount_name) {
            continue;
        }
        let path = e.path();
        match listed(&path, LIST_WAIT) {
            Some(Err(err)) if err.kind() == io::ErrorKind::NotConnected => {
                log(format_args!(
                    "unmounting {}, left by a run gone",
                    path.display()
                ));
                if let Err(e) = unmount(&path, true) {
                    log(format_args!("cannot unmount {}: {e}", path.display()));
                }
                let _ = fs::remove_dir(&path);
            }
            // Empty when nothing is mounted there; a live mount refuses.
            Some(Ok(())) => {
                let _ = fs::remove_dir(&path);
            }
            Some(Err(_)) => {}
            None => log(format_args!(
                "{} does not answer within {} s; left",
                path.display(),
                LIST_WAIT.as_secs()
            )),
        }
    }
}

/// Lists the first entry of `dir`, waiting `wait` at most; `None` when it
/// did not answer by then. A mount whose program is gone fails with
/// `ENOTCONN`. Asking for its attributes may not: the kernel keeps them for
/// the time the program said, and answers from there.
fn listed(dir: &Path, wait: Duration) -> Option<io::Result<()>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let dir = dir.to_owned();
    // A mount whose program hangs keeps the thread; it ends with the process.
    thread::Builder::new()
        .name("stream-list".into())
        .spawn(move || {
            let r = fs::read_dir(&dir).and_then(|mut d| d.next().transpose().map(|_| ()));
            let _ = tx.send(r);
        })
        .ok()?;
    rx.recv_timeout(wait).ok()
}

/// The folders mounted by this program, to unmount at its exit.
static LIVE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

unsafe extern "C" {
    fn atexit(f: extern "C" fn()) -> std::ffi::c_int;
}

/// Unmounts what is still mounted when the program exits normally, lazily:
/// a file still open there fails from then on, as it would once the
/// program is gone. Runs from `exit`, the mounts still answering on their
/// threads.
extern "C" fn unmount_live() {
    // Another thread may hold the lock while the program exits: not for long.
    let mut live = None;
    for _ in 0..50 {
        if let Ok(mut l) = LIVE.try_lock() {
            live = Some(std::mem::take(&mut *l));
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    for dir in live.unwrap_or_default() {
        let _ = unmount(&dir, true);
        let _ = fs::remove_dir(&dir);
    }
}

/// `dir` is mounted: to be unmounted at the exit if still mounted then.
fn mounted_now(dir: &Path) {
    static HOOK: Once = Once::new();
    // SAFETY: registers a function with no arguments for `exit` to call.
    HOOK.call_once(|| unsafe {
        atexit(unmount_live);
    });
    lock(&LIVE).push(dir.to_owned());
}

/// `dir` is not mounted any more by one mount: a newer one may be there.
fn unmounted_now(dir: &Path) {
    let mut live = lock(&LIVE);
    if let Some(i) = live.iter().position(|d| d == dir) {
        live.swap_remove(i);
    }
}

/// Why an unmount did not happen.
#[derive(Debug)]
enum NotUnmounted {
    /// The helper refused, as it does while a file is open: its words.
    Refused(String),
    /// No helper to run.
    NoHelper(String),
}

impl std::fmt::Display for NotUnmounted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotUnmounted::Refused(s) | NotUnmounted::NoHelper(s) => f.write_str(s),
        }
    }
}

/// Longest the mount helper may take to unmount.
const RUN_LIMIT: Duration = Duration::from_secs(20);
/// How long the mount helper is waited for once the mount is off: it ends
/// within milliseconds of that, unless the kernel holds it.
const OFF_WAIT: Duration = Duration::from_secs(1);

/// Whether something is mounted on `dir`: it is on another device than the
/// folder it is in. What is mounted there is not asked, as it may not
/// answer. Yes when that cannot be told.
fn is_mounted(dir: &Path) -> bool {
    let device = |p: &Path| {
        let flags = AtFlags::STATX_DONT_SYNC | AtFlags::SYMLINK_NOFOLLOW;
        statx(CWD, p, flags, StatxFlags::empty()).map(|s| (s.stx_dev_major, s.stx_dev_minor))
    };
    match (device(dir), dir.parent().map(device)) {
        (Ok(d), Some(Ok(parent))) => d != parent,
        (Err(e), _) => e != Errno::NOENT,
        _ => true,
    }
}

/// Unmounts `dir` through the mount helper: lazily when `lazy`, else only
/// when nothing in it is open. What counts is that the mount is off, not
/// how the helper ended: under load the kernel can hold it for long after
/// it took the mount off, and it refuses to take off one already gone.
fn unmount(dir: &Path, lazy: bool) -> Result<(), NotUnmounted> {
    let bin = helper().ok_or_else(|| NotUnmounted::NoHelper("no fusermount3".into()))?;
    let mut cmd = Command::new(&bin);
    cmd.arg("-u");
    if lazy {
        cmd.arg("-z");
    }
    cmd.arg("--").arg(dir);
    match run_helper(cmd, RUN_LIMIT, || !is_mounted(dir)) {
        Err(NotUnmounted::Refused(_)) if !is_mounted(dir) => Ok(()),
        r => r,
    }
}

/// Runs the mount helper `cmd`, for up to `limit`, or [`OFF_WAIT`] once
/// `off` says that the mount is off.
fn run_helper(
    mut cmd: Command,
    limit: Duration,
    off: impl Fn() -> bool,
) -> Result<(), NotUnmounted> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let failed = |e| NotUnmounted::NoHelper(format!("cannot run {name}: {e}"));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = proto::child::spawn(&mut cmd).map_err(failed)?;
    // One stuck in the kernel does not end at once, killed or not: waited
    // for on a thread of its own.
    let leave = |mut child: Child| {
        let _ = thread::Builder::new()
            .name("stream-helper".into())
            .spawn(move || child.wait());
    };
    let deadline = Instant::now() + limit;
    let mut off_since = None;
    let status = loop {
        match child.try_wait().map_err(failed)? {
            Some(s) => break s,
            None if off() && off_since.get_or_insert_with(Instant::now).elapsed() >= OFF_WAIT => {
                leave(child);
                return Ok(());
            }
            None if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            None => {
                let _ = child.kill();
                leave(child);
                return Err(NotUnmounted::Refused(format!(
                    "{name} did not end in {} s",
                    limit.as_secs()
                )));
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    let mut err = Vec::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_end(&mut err);
    }
    Err(NotUnmounted::Refused(
        String::from_utf8_lossy(&err).trim().to_owned(),
    ))
}

/// What the target did with a mount.
#[derive(Debug, Clone)]
struct Seen {
    /// When a read ended last (or the mount was made).
    last: Instant,
    /// Reads going on.
    reading: usize,
    /// Per entry: read to its end once (folders and empty files from the
    /// start: nothing reads them).
    ended: Vec<bool>,
}

impl Seen {
    fn new(ended: Vec<bool>) -> Seen {
        Seen {
            last: Instant::now(),
            reading: 0,
            ended,
        }
    }
}

/// What the targets did with the files of one copy, through every mount of
/// it: whether they gave it up (see the module comment).
#[derive(Debug, Default)]
struct Use {
    /// Files open.
    open: usize,
    /// Files opened so far: a check after the last close sees whether one
    /// was opened since.
    opens: u64,
    /// Of the files closed with [`LOOK`] bytes read at least, the one
    /// closed last was not read to its end.
    left: bool,
    /// A file not empty was read to its end.
    whole: bool,
    /// The copy was called off as given up on.
    stopped: bool,
}

impl Use {
    /// Whether the copy was given up on, `opens` files having been opened
    /// when the last was closed.
    fn given_up(&self, opens: u64) -> bool {
        self.open == 0 && self.opens == opens && self.left && !self.whole && !self.stopped
    }
}

/// The [`Use`] of each copy mounted, by its folder ([`Feed::dir`]).
static USES: Mutex<Vec<(PathBuf, Weak<Mutex<Use>>)>> = Mutex::new(Vec::new());

/// The [`Use`] of the copy in `dir`, shared by its mounts.
fn use_of(dir: &Path) -> Arc<Mutex<Use>> {
    let mut all = lock(&USES);
    all.retain(|(_, u)| u.strong_count() > 0);
    if let Some(u) = all
        .iter()
        .find(|(d, _)| d == dir)
        .and_then(|(_, u)| u.upgrade())
    {
        return u;
    }
    let u = Arc::new(Mutex::new(Use::default()));
    all.push((dir.to_path_buf(), Arc::downgrade(&u)));
    u
}

/// Readers between reads, per entry: the next read at the offset where
/// one ended goes on with its open file. Kept while a handle of the entry
/// is open, at most [`POOL`] of them: each holds a file open, and a copy of
/// a folder of many files would run out of them.
#[derive(Default)]
struct Idle {
    readers: HashMap<usize, Vec<Reader>>,
    /// Handles open, per entry.
    open: HashMap<usize, usize>,
}

impl Idle {
    fn opened(&mut self, index: usize) {
        *self.open.entry(index).or_default() += 1;
    }

    /// A handle of entry `index` was closed: with the last, its readers go.
    fn released(&mut self, index: usize) {
        let Some(n) = self.open.get_mut(&index) else {
            return;
        };
        *n -= 1;
        if *n == 0 {
            self.open.remove(&index);
            self.readers.remove(&index);
        }
    }

    /// Keeps `r`, a reader of entry `index` that read, for the next read.
    fn put(&mut self, index: usize, r: Reader) {
        if !self.open.contains_key(&index) {
            return;
        }
        let kept = self.readers.entry(index).or_default();
        if kept.len() < POOL {
            kept.push(r);
        }
    }

    /// Readers kept, for all entries.
    #[cfg(test)]
    fn kept(&self) -> usize {
        self.readers.values().map(Vec::len).sum()
    }
}

/// The files of a [`Feed`] as a [`Stream`].
struct FeedStream {
    feed: Arc<Feed>,
    entries: Vec<Entry>,
    /// Readers between reads of the files open.
    idle: Mutex<Idle>,
    seen: Mutex<Seen>,
    /// Shared with the other mounts of the copy.
    uses: Arc<Mutex<Use>>,
    give_up: GiveUp,
}

impl FeedStream {
    fn new(feed: Arc<Feed>, give_up: GiveUp) -> FeedStream {
        let entries: Vec<Entry> = feed
            .entries()
            .iter()
            .map(|e| Entry {
                name: e.name.clone(),
                size: e.size,
                dir: e.dir,
                meta: e.meta,
            })
            .collect();
        let ended = entries.iter().map(|e| e.dir || e.size == 0).collect();
        FeedStream {
            uses: use_of(feed.dir()),
            feed,
            entries,
            idle: Mutex::new(Idle::default()),
            seen: Mutex::new(Seen::new(ended)),
            give_up,
        }
    }

    /// A reader of entry `index`, kept or new.
    fn reader(&self, index: usize) -> Result<Reader, StreamError> {
        if let Some(r) = lock(&self.idle).readers.get_mut(&index).and_then(Vec::pop) {
            return Ok(r);
        }
        self.feed
            .reader(index)
            .map_err(|e| StreamError(e.to_string()))
    }
}

impl Stream for FeedStream {
    fn entries(&self) -> Vec<Entry> {
        self.entries.clone()
    }

    fn read_at(&self, index: usize, offset: u64, buf: &mut [u8]) -> Result<usize, StreamError> {
        self.read_at_while(index, offset, buf, &|| true)
    }

    fn read_at_while(
        &self,
        index: usize,
        offset: u64,
        buf: &mut [u8],
        wanted: &dyn Fn() -> bool,
    ) -> Result<usize, StreamError> {
        let size = self
            .entries
            .get(index)
            .map(|e| e.size)
            .ok_or_else(|| StreamError(format!("no entry {index}")))?;
        let mut r = self.reader(index)?;
        lock(&self.seen).reading += 1;
        let got = r
            .seek(SeekFrom::Start(offset))
            .and_then(|_| r.read_while(buf, wanted));
        let mut seen = lock(&self.seen);
        seen.reading -= 1;
        seen.last = Instant::now();
        let end = matches!(got, Ok(n) if offset + n as u64 >= size);
        if end {
            seen.ended[index] = true;
        }
        drop(seen);
        if end && size > 0 {
            lock(&self.uses).whole = true;
        }
        match got {
            Ok(n) => {
                lock(&self.idle).put(index, r);
                Ok(n)
            }
            Err(e) => Err(StreamError(e.to_string())),
        }
    }

    fn checked(&self) -> bool {
        self.feed.state() == State::Done
    }

    fn opened(&self, index: usize) {
        lock(&self.idle).opened(index);
        let mut uses = lock(&self.uses);
        uses.open += 1;
        uses.opens += 1;
    }

    fn released(&self, index: usize, reach: u64) {
        lock(&self.idle).released(index);
        let size = self.entries.get(index).map_or(0, |e| e.size);
        let mut uses = lock(&self.uses);
        uses.open = uses.open.saturating_sub(1);
        if reach >= LOOK {
            uses.left = reach < size;
        }
        if !uses.given_up(uses.opens) {
            return;
        }
        let opens = uses.opens;
        drop(uses);
        self.stop_unless_opened(opens);
    }
}

impl FeedStream {
    /// Calls the copy off unless a file of it is opened in the next
    /// [`GiveUp::after`] (`opens` were opened so far) or it ends first.
    fn stop_unless_opened(&self, opens: u64) {
        let Some((stop, log)) = self
            .give_up
            .stop
            .clone()
            .or_else(|| lock(&STOP_COPY).clone())
        else {
            return;
        };
        let uses = self.uses.clone();
        let feed = Arc::downgrade(&self.feed);
        let after = self.give_up.after;
        let id = self.feed.id();
        let spawned = thread::Builder::new()
            .name("stream-give-up".into())
            .spawn(move || {
                thread::sleep(after);
                let Some(feed) = feed.upgrade() else {
                    return;
                };
                {
                    let mut u = lock(&uses);
                    if !u.given_up(opens) || feed.state() != State::Coming {
                        return;
                    }
                    u.stopped = true;
                }
                log(format_args!(
                    "copy {id:016x}: its files were closed half read and none opened again for {} s; calling it off",
                    after.as_secs()
                ));
                stop(id);
            });
        if let Err(e) = spawned {
            log(format_args!(
                "copy {id:016x}: cannot watch whether its files are opened again: {e}"
            ));
        }
    }
}

/// How long a mount waits for what: [`QUIET`] and the rest, shorter in
/// tests.
#[derive(Debug, Clone, Copy)]
struct Times {
    check: Duration,
    quiet: Duration,
    unread: Duration,
    hold_max: Duration,
    busy_retry: Duration,
}

const TIMES: Times = Times {
    check: CHECK,
    quiet: QUIET,
    unread: UNREAD,
    hold_max: HOLD_MAX,
    busy_retry: BUSY_RETRY,
};

/// What a mount whose copy ended (at `ended`, failed when `failed`) does
/// next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    Wait,
    /// Unmounts, unless a file of it is open.
    Unmount,
    /// Unmounts whatever is open.
    LetGo,
}

fn next(failed: bool, seen: &Seen, ended: Instant, now: Instant, t: &Times) -> Next {
    if seen.reading > 0 {
        return Next::Wait;
    }
    let idle = now.saturating_duration_since(seen.last.max(ended));
    if idle >= t.hold_max {
        Next::LetGo
    } else if idle < t.quiet {
        Next::Wait
    } else if failed || idle >= t.unread || seen.ended.iter().all(|&e| e) {
        Next::Unmount
    } else {
        Next::Wait
    }
}

/// The files of a [`Feed`] mounted for a drag: see the module comment.
/// Dropping it unmounts them at once.
pub struct Mount {
    stream: Arc<FeedStream>,
    feed: Arc<Feed>,
    paths: Vec<PathBuf>,
    mounted: Mounted,
    off: Arc<AtomicBool>,
}

/// Tells a mount kept by [`Mount::keep`] that its drag ended without a
/// drop: nothing is to read it any more, so it goes as soon as nothing
/// does, as one of a copy that failed, rather than after [`UNREAD`].
#[derive(Clone)]
pub struct CalledOff(Arc<AtomicBool>);

impl CalledOff {
    pub fn call_off(&self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        unmounted_now(self.mounted.path());
    }
}

/// Whether `feed`, which stopped coming before, comes in again.
fn comes_again(feed: &Feed) -> bool {
    matches!(feed.checked(), Ok(false))
}

/// The names of `paths`, the top-level entries of `feed` in its folder.
fn top_names(paths: &[PathBuf], feed: &Feed) -> Result<Vec<OsString>, String> {
    let known: HashSet<&OsStr> = feed
        .entries()
        .iter()
        .map(|e| OsStr::new(e.name.as_str()))
        .collect();
    let names = paths
        .iter()
        .map(|p| {
            let name = p
                .file_name()
                .filter(|_| p.parent() == Some(feed.dir()))
                .ok_or_else(|| format!("{} is not in {}", p.display(), feed.dir().display()))?;
            if known.contains(name) {
                Ok(name.to_owned())
            } else {
                Err(format!("{} is not in the copy", p.display()))
            }
        })
        .collect::<Result<Vec<OsString>, String>>()?;
    if names.is_empty() {
        return Err("no files".into());
    }
    Ok(names)
}

/// Where [`Mount::new`] mounts the copy `id` of a drag.
pub fn drag_dir(id: u64) -> Option<PathBuf> {
    root().map(|r| r.join(format!("{id:016x}")))
}

impl Mount {
    /// Mounts the copy of `feed` under [`root`]; `paths` are the top-level
    /// entries the drag carries, in `feed.dir()`.
    pub fn new(paths: &[PathBuf], feed: Arc<Feed>) -> Result<Mount, String> {
        let root = root().ok_or("no folder to mount in: XDG_RUNTIME_DIR and HOME are not set")?;
        Mount::at(&root, paths, feed)
    }

    /// [`Mount::new`] under `root` in place of [`root`].
    pub fn at(root: &Path, paths: &[PathBuf], feed: Arc<Feed>) -> Result<Mount, String> {
        Mount::with(root, paths, feed, GIVE_UP)
    }

    /// [`Mount::at`], the copy given up on as `give_up` says.
    fn with(
        root: &Path,
        paths: &[PathBuf],
        feed: Arc<Feed>,
        give_up: GiveUp,
    ) -> Result<Mount, String> {
        let names = top_names(paths, &feed)?;
        let stream = Arc::new(FeedStream::new(feed.clone(), give_up));
        let mounted = stream_fs::mount(root, feed.id(), stream.clone())?;
        mounted_now(mounted.path());
        let paths = names.iter().map(|n| mounted.path().join(n)).collect();
        Ok(Mount {
            stream,
            feed,
            paths,
            mounted,
            off: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Where the drag's entries are in the mount.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Keeps the mount until the target is done with it, on a thread of
    /// its own; the drag ending without a drop tells it through what this
    /// returns.
    pub fn keep(self, log: Log) -> CalledOff {
        let dir = self.mounted.path().to_owned();
        let off = CalledOff(self.off.clone());
        if let Err(e) = self.spawn(TIMES, log) {
            log(format_args!(
                "cannot watch {}: {e}; unmounted",
                dir.display()
            ));
        }
        off
    }

    fn spawn(self, t: Times, log: Log) -> io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name("stream-mount".into())
            .spawn(move || self.watch(t, log))
    }

    fn watch(self, t: Times, log: Log) {
        let dir = self.mounted.path().to_owned();
        log(format_args!(
            "files of copy {:016x} at {} until they are read",
            self.feed.id(),
            dir.display()
        ));
        let _ = self.feed.wait();
        let mut ended = Instant::now();
        let mut retry = ended;
        let mut refused = false;
        loop {
            if comes_again(&self.feed) {
                let _ = self.feed.wait();
                ended = Instant::now();
            }
            let now = Instant::now();
            // One that only stopped coming may come again: not failed.
            let failed = matches!(self.feed.state(), State::Failed(_));
            let failed = failed || self.off.load(Ordering::Acquire);
            let what = next(failed, &lock(&self.stream.seen), ended, now, &t);
            match what {
                Next::Wait => {}
                Next::Unmount if now < retry => {}
                Next::Unmount => match unmount(&dir, false) {
                    Ok(()) => break,
                    Err(NotUnmounted::Refused(e)) => {
                        if !refused {
                            log(format_args!("{} still in use, kept: {e}", dir.display()));
                            refused = true;
                        }
                        retry = now + t.busy_retry;
                    }
                    Err(e @ NotUnmounted::NoHelper(_)) => {
                        log(format_args!("cannot unmount {}: {e}", dir.display()));
                        break;
                    }
                },
                Next::LetGo => {
                    log(format_args!(
                        "{} open but unread for {} s; let go",
                        dir.display(),
                        t.hold_max.as_secs()
                    ));
                    break;
                }
            }
            thread::sleep(t.check);
        }
        // Unmounts lazily when not unmounted yet, and removes the folder.
        drop(self);
        log(format_args!("{} unmounted", dir.display()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt;
    use std::fs::OpenOptions;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    /// A folder removed again when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            static N: AtomicU64 = AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "floe-dnd-test-{tag}-{}-{}",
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

    fn file(name: &str, size: u64) -> clip::files::Entry {
        clip::files::Entry {
            name: name.into(),
            size,
            dir: false,
            src: None,
            meta: Default::default(),
        }
    }

    fn folder(name: &str) -> clip::files::Entry {
        clip::files::Entry {
            name: name.into(),
            size: 0,
            dir: true,
            src: None,
            meta: Default::default(),
        }
    }

    fn quiet(_: fmt::Arguments<'_>) {}

    fn data(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| ((i % 251) as u8).wrapping_add(seed))
            .collect()
    }

    /// A copy folder `<t>/000000000000002a` and a feed of `entries` into it.
    fn copy(t: &TempDir, entries: Vec<clip::files::Entry>) -> Arc<Feed> {
        let dir = t.0.join("000000000000002a");
        fs::create_dir_all(&dir).unwrap();
        Feed::new(42, dir, Arc::from(entries))
    }

    fn mounted(dir: &Path) -> bool {
        let mounts = fs::read_to_string("/proc/self/mounts").unwrap();
        let dir = dir.to_str().unwrap();
        mounts.lines().any(|l| l.split(' ').nth(1) == Some(dir))
    }

    fn can_mount() -> bool {
        if Path::new("/dev/fuse").exists() && helper().is_some() {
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

    const SHORT: Times = Times {
        check: Duration::from_millis(20),
        quiet: Duration::from_millis(300),
        unread: Duration::from_secs(30),
        hold_max: Duration::from_secs(60),
        busy_retry: Duration::from_millis(100),
    };

    #[test]
    fn a_mounted_file_has_its_time_and_runs_once_the_copy_is_checked() {
        if !can_mount() {
            return;
        }
        let t = TempDir::new("mount-meta");
        let dated = |mut e: clip::files::Entry, secs, exec| {
            e.meta.modified = Some((secs, 123_456_789));
            e.meta.exec = exec;
            e
        };
        let feed = copy(
            &t,
            vec![
                dated(folder("d"), 1_000_000_000, None),
                dated(file("d/run.sh", 3), -1_000_000_000, Some(true)),
                dated(file("d/far", 0), 4_102_444_800, Some(false)),
            ],
        );
        fs::create_dir_all(feed.dir().join("d")).unwrap();
        fs::write(feed.dir().join("d/run.sh"), b"abc").unwrap();
        let root = t.0.join("stream");
        let m = Mount::at(&root, &[feed.dir().join("d")], feed.clone()).unwrap();
        let d = m.paths()[0].clone();
        let mode = |p: &str| fs::metadata(d.join(p)).unwrap().permissions().mode() & 0o7777;
        for (p, e) in ["", "run.sh", "far"].iter().zip(feed.entries()) {
            let at = fs::metadata(d.join(p)).unwrap().modified().unwrap();
            assert_eq!(Some(at), clip::files::meta::modified(&e.meta), "{p}");
        }
        assert_eq!((mode("run.sh"), mode("far")), (0o644, 0o644));
        feed.done();
        let runs = clip::files::meta::runnable(0o644);
        assert_eq!((mode("run.sh"), mode("far")), (runs, 0o644));
        let out = t.0.join("out");
        let cp = Command::new("cp").arg("-a").args([&d, &out]).status();
        assert!(cp.unwrap().success());
        for (p, e) in ["", "run.sh", "far"].iter().zip(feed.entries()) {
            let at = fs::metadata(out.join(p)).unwrap().modified().unwrap();
            assert_eq!(Some(at), clip::files::meta::modified(&e.meta), "copied {p}");
        }
        let got = fs::metadata(out.join("run.sh")).unwrap().permissions();
        assert_eq!(got.mode() & 0o7777, runs);
    }

    #[test]
    fn reads_give_what_came_and_end_with_an_error_when_the_copy_fails() {
        let t = TempDir::new("feed-stream");
        let feed = copy(
            &t,
            vec![folder("d"), file("d/a.bin", 200_000), file("e", 0)],
        );
        let body = data(200_000, 3);
        fs::create_dir_all(feed.dir().join("d")).unwrap();
        fs::write(feed.dir().join("d/a.bin"), &body[..1000]).unwrap();
        let s = FeedStream::new(feed.clone(), GIVE_UP);
        assert_eq!(
            s.entries(),
            vec![
                Entry {
                    name: "d".into(),
                    size: 0,
                    dir: true,
                    meta: Default::default(),
                },
                Entry {
                    name: "d/a.bin".into(),
                    size: 200_000,
                    dir: false,
                    meta: Default::default(),
                },
                Entry {
                    name: "e".into(),
                    size: 0,
                    dir: false,
                    meta: Default::default(),
                },
            ]
        );
        assert_eq!(lock(&s.seen).ended, vec![true, false, true]);

        let mut buf = vec![0u8; 5000];
        assert_eq!(s.read_at(1, 0, &mut buf).unwrap(), 1000, "what is in");
        assert_eq!(buf[..1000], body[..1000]);
        assert_eq!(s.read_at(1, 10, &mut buf[..20]).unwrap(), 20, "back again");
        assert_eq!(buf[..20], body[10..30]);
        assert!(s.read_at(0, 0, &mut buf).is_err(), "a folder");
        assert!(s.read_at(9, 0, &mut buf).is_err(), "no such entry");

        let failing = {
            let feed = feed.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(150));
                feed.fail("called off");
            })
        };
        let started = Instant::now();
        let e = s.read_at(1, 1000, &mut buf).unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(100), "waited");
        failing.join().unwrap();
        assert_eq!(e, StreamError("called off".into()));
        let seen = lock(&s.seen).clone();
        assert_eq!(seen.reading, 0);
        assert_eq!(seen.ended, vec![true, false, true]);
    }

    #[test]
    fn a_file_read_to_its_end_counts_before_the_copy_is_checked() {
        let t = TempDir::new("feed-stream-end");
        let feed = copy(&t, vec![file("a.bin", 300_000), file("b.bin", 10)]);
        let body = data(300_000, 0);
        fs::write(feed.dir().join("a.bin"), &body).unwrap();
        let s = FeedStream::new(feed.clone(), GIVE_UP);
        s.opened(0);
        let mut got = vec![0u8; body.len()];
        let mut at = 0;
        // All of the file comes out as soon as it is in, before the check.
        while at < body.len() {
            assert!(!lock(&s.seen).ended[0]);
            at += s.read_at(0, at as u64, &mut got[at..]).unwrap();
        }
        assert_eq!(feed.state(), crate::stream::State::Coming);
        assert!(got == body, "same bytes");
        assert_eq!(s.read_at(0, at as u64, &mut got[..1]).unwrap(), 0, "end");
        assert_eq!(lock(&s.seen).ended, vec![true, false]);
        assert_eq!(lock(&s.idle).kept(), 1, "kept");
        // Opened twice: the readers go with the last close only.
        s.opened(0);
        s.released(0, 0);
        assert_eq!(lock(&s.idle).kept(), 1, "still open once");
        s.released(0, body.len() as u64);
        assert_eq!(lock(&s.idle).kept(), 0, "closed: its file goes");
        // A read that ends after the close keeps nothing.
        s.read_at(0, 0, &mut got[..10]).unwrap();
        assert_eq!(lock(&s.idle).kept(), 0);
    }

    /// Run by `a_folder_of_more_files_than_the_open_file_limit_copies_through`
    /// in a process of its own, with a limit of 1024 open files: mounts a
    /// folder of 3000 files, copies it out with `cp -r` and says how many
    /// files the process holds open before and after.
    #[test]
    #[ignore]
    fn copy_many_files_out() {
        let Some(out) = std::env::var_os("FLOE_STREAM_TEST_MANY") else {
            return;
        };
        let out = PathBuf::from(out);
        const N: usize = 3000;
        let t = TempDir::new("many");
        let mut entries = vec![folder("d")];
        for i in 0..N {
            entries.push(file(&format!("d/f{i:04}"), 100));
        }
        let feed = copy(&t, entries);
        fs::create_dir_all(feed.dir().join("d")).unwrap();
        for i in 0..N {
            fs::write(feed.dir().join(format!("d/f{i:04}")), data(100, i as u8)).unwrap();
        }
        feed.done();
        let fds = || fs::read_dir("/proc/self/fd").unwrap().count();
        let m = Mount::at(&t.0.join("stream"), &[feed.dir().join("d")], feed.clone()).unwrap();
        let before = fds();
        let cp = Command::new("cp")
            .arg("-r")
            .arg(&m.paths()[0])
            .arg(&out)
            .output()
            .unwrap();
        thread::sleep(Duration::from_millis(200));
        let after = fds();
        println!(
            "cp {} errors {} files {before} {after}",
            cp.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&cp.stderr).lines().count()
        );
        drop(m);
    }

    #[test]
    fn a_folder_of_more_files_than_the_open_file_limit_copies_through() {
        if !can_mount() {
            return;
        }
        let t = TempDir::new("many-out");
        let out = t.0.join("d");
        let exe = std::env::current_exe().unwrap();
        let run = Command::new("sh")
            .arg("-c")
            .arg("ulimit -n 1024 && exec \"$0\" --exact stream_linux::tests::copy_many_files_out --ignored --nocapture --test-threads=1")
            .arg(&exe)
            .env("FLOE_STREAM_TEST_MANY", &out)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&run.stdout);
        let line = said
            .lines()
            .find_map(|l| l.find("cp ").map(|at| &l[at..]))
            .unwrap_or_else(|| panic!("no result: {said}"));
        println!("{line}");
        let n: Vec<i64> = line
            .split_whitespace()
            .filter_map(|w| w.parse().ok())
            .collect();
        let [code, errors, before, after] = n[..] else {
            panic!("{line}");
        };
        assert_eq!((code, errors), (0, 0), "cp went through: {line}");
        assert!(after <= before + 2, "open files grew: {line}");
        assert_eq!(fs::read_dir(&out).unwrap().count(), 3000);
        assert_eq!(
            fs::read(out.join("f2999")).unwrap(),
            data(100, 2999usize as u8)
        );
    }

    #[test]
    fn a_mount_goes_when_read_or_failed_and_quiet_or_unread_long_enough() {
        let t0 = Instant::now();
        let s = |reading: usize, last_ms: u64, ended: &[bool]| Seen {
            last: t0 + Duration::from_millis(last_ms),
            reading,
            ..Seen::new(ended.to_vec())
        };
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let ended = t0 + Duration::from_millis(1000);
        let all = [true, true];
        let some = [true, false];
        let cases = [
            // (failed, seen, now, next)
            (false, s(0, 0, &all), at(1100), Next::Wait),
            (false, s(0, 0, &all), at(1300), Next::Unmount),
            (false, s(0, 1200, &all), at(1400), Next::Wait),
            (false, s(0, 1200, &all), at(1500), Next::Unmount),
            (false, s(1, 0, &all), at(9000), Next::Wait),
            (false, s(0, 0, &some), at(1300), Next::Wait),
            (false, s(0, 0, &some), at(30_999), Next::Wait),
            (false, s(0, 0, &some), at(31_000), Next::Unmount),
            (true, s(0, 0, &some), at(1300), Next::Unmount),
            (true, s(0, 0, &some), at(1299), Next::Wait),
            (false, s(0, 0, &some), at(61_000), Next::LetGo),
            (false, s(2, 0, &some), at(61_000), Next::Wait),
        ];
        for (i, (failed, seen, now, want)) in cases.into_iter().enumerate() {
            assert_eq!(next(failed, &seen, ended, now, &SHORT), want, "case {i}");
        }
    }

    /// Calls off what a copy given up on asks, after `ms`, into `rx`.
    fn give_up(ms: u64) -> (GiveUp, mpsc::Receiver<u64>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let stop: Stop = Arc::new(move |id| {
            let _ = lock(&tx).send(id);
        });
        let g = GiveUp {
            after: Duration::from_millis(ms),
            stop: Some((stop, quiet)),
        };
        (g, rx)
    }

    #[test]
    fn a_copy_whose_last_file_was_closed_read_in_part_is_called_off_unless_opened_again() {
        // A copy of its own for each case: its mounts share how it is used.
        const SIZE: u64 = 4 << 20;
        // Read in part, and a look at the start.
        const PART: u64 = 2 << 20;
        const SNIFF: u64 = 128 << 10;
        let mut dirs = Vec::new();
        let mut feed = || {
            let t = TempDir::new("give-up");
            let f = copy(&t, vec![file("a.bin", SIZE), file("e", 0)]);
            dirs.push(t);
            f
        };
        let wait = Duration::from_millis(600);

        // Closed after half of it, opened no more: called off once, not
        // before its time.
        let (g, stopped) = give_up(200);
        let s = FeedStream::new(feed(), g);
        s.opened(0);
        s.released(0, PART);
        thread::sleep(Duration::from_millis(100));
        assert!(stopped.try_recv().is_err(), "too soon");
        assert_eq!(stopped.recv_timeout(wait), Ok(42));
        s.opened(0);
        s.released(0, PART);
        assert!(stopped.recv_timeout(wait).is_err(), "once");

        // Opened again in time, then read to its end.
        let (g, stopped) = give_up(200);
        let s = FeedStream::new(feed(), g);
        s.opened(0);
        s.released(0, PART);
        thread::sleep(Duration::from_millis(50));
        s.opened(0);
        assert!(stopped.recv_timeout(wait).is_err(), "open again");
        s.released(0, SIZE);
        assert!(stopped.recv_timeout(wait).is_err(), "read to its end");

        // Looked at, as a file manager showing the folder or asking
        // whether to replace a file does, and closed unread, as a copy
        // asking that does: nothing, just under the bound or not.
        for look in [1, 100, 4096, SNIFF, LOOK - 1] {
            let (g, stopped) = give_up(200);
            let s = FeedStream::new(feed(), g);
            s.opened(0);
            s.released(0, look);
            assert!(stopped.recv_timeout(wait).is_err(), "looked at {look}");
            s.opened(0);
            s.released(0, 0);
            assert!(stopped.recv_timeout(wait).is_err(), "closed unread");
        }

        // Read in part, then looked at or closed unread: the look does not
        // hide that the copy stopped.
        for look in [0, SNIFF] {
            let (g, stopped) = give_up(200);
            let s = FeedStream::new(feed(), g);
            s.opened(0);
            s.released(0, LOOK);
            s.opened(0);
            s.released(0, look);
            assert_eq!(stopped.recv_timeout(wait), Ok(42), "then {look}");
        }

        // Another file still open; the empty file is not read in part.
        let (g, stopped) = give_up(200);
        let s = FeedStream::new(feed(), g);
        s.opened(0);
        s.opened(1);
        s.released(0, PART);
        assert!(stopped.recv_timeout(wait).is_err(), "one still open");
        s.released(1, 0);
        assert_eq!(stopped.recv_timeout(wait), Ok(42), "empty closed last");

        // Its copy is in already, or failed.
        for end in [Feed::done as fn(&Feed), |f: &Feed| f.fail("no")] {
            let (g, stopped) = give_up(200);
            let f = feed();
            let s = FeedStream::new(f.clone(), g);
            s.opened(0);
            s.released(0, PART);
            end(&f);
            assert!(stopped.recv_timeout(wait).is_err(), "ended");
        }

        // Mounted twice: given up on in one while read in the other is
        // not given up on, nor once that one reads it to its end; given up
        // on in both is, once.
        let f = feed();
        let (g, stopped) = give_up(200);
        let drag = FeedStream::new(f.clone(), g.clone());
        let paste = FeedStream::new(f.clone(), g);
        drag.opened(0);
        paste.opened(0);
        drag.released(0, PART);
        assert!(stopped.recv_timeout(wait).is_err(), "read in the other");
        paste.released(0, SIZE);
        assert!(stopped.recv_timeout(wait).is_err(), "read to its end");
        let f = feed();
        let (g, stopped) = give_up(200);
        let drag = FeedStream::new(f.clone(), g.clone());
        let paste = FeedStream::new(f, g);
        drag.opened(0);
        drag.released(0, PART);
        thread::sleep(Duration::from_millis(50));
        paste.opened(0);
        assert!(stopped.recv_timeout(wait).is_err(), "opened in the other");
        paste.released(0, PART + 1);
        assert_eq!(stopped.recv_timeout(wait), Ok(42));
        assert!(stopped.recv_timeout(wait).is_err(), "once");

        // A file read to its end once: the gap before the next one.
        let mut u = Use {
            opens: 2,
            left: true,
            ..Use::default()
        };
        assert!(u.given_up(2));
        assert!(!u.given_up(3), "opened since");
        u.whole = true;
        assert!(!u.given_up(2), "read to its end once");
    }

    #[test]
    fn only_entries_of_the_copy_are_mounted() {
        let t = TempDir::new("mount-paths");
        let feed = copy(&t, vec![file("a.bin", 1), folder("d")]);
        let root = t.0.join("stream");
        let other = t.0.join("x").join("a.bin");
        for bad in [vec![feed.dir().join("b.bin")], vec![other], vec![]] {
            assert!(Mount::at(&root, &bad, feed.clone()).is_err(), "{bad:?}");
        }
        assert!(!root.exists(), "nothing mounted");
    }

    /// Writes `body` into `path` in pieces, telling `feed` of each.
    fn write_slowly(feed: &Feed, path: &Path, body: &[u8]) {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap();
        for piece in body.chunks(256 << 10) {
            f.write_all(piece).unwrap();
            feed.progress();
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_mount_of_a_drag_called_off_goes_unread_and_lets_its_folder_go() {
        if !can_mount() {
            return;
        }
        let t = TempDir::new("mount-off");
        let body = data(4000, 3);
        let feed = copy(&t, vec![file("a.bin", body.len() as u64)]);
        fs::write(feed.dir().join("a.bin"), &body).unwrap();
        feed.done();
        let folder = feed.dir().to_owned();
        let root = t.0.join("stream");
        let m = Mount::at(&root, &[folder.join("a.bin")], feed).unwrap();
        let dir = root.join("000000000000002a");
        let off = CalledOff(m.off.clone());
        let keeper = m.spawn(SHORT, quiet).unwrap();
        // Nothing read it: kept for a target to come.
        thread::sleep(SHORT.quiet * 3);
        assert!(mounted(&dir));
        // A copy dropped meanwhile waits for the mount to go.
        clip::files::remove_dir(&folder);
        assert!(folder.exists(), "kept while mounted");
        off.call_off();
        keeper.join().unwrap();
        assert!(!mounted(&dir));
        let until = Instant::now() + Duration::from_secs(10);
        while folder.exists() && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!folder.exists(), "removed once the mount went");
    }

    #[test]
    #[ignore = "waits for clip::files::STALL"]
    fn the_mount_of_a_copy_that_comes_again_after_a_minute_is_still_there() {
        if !can_mount() {
            return;
        }
        let t = TempDir::new("mount-again");
        let body = data(4000, 3);
        let feed = copy(&t, vec![file("a.bin", body.len() as u64)]);
        let paths = [feed.dir().join("a.bin")];
        let root = t.0.join("stream");
        let m = Mount::at(&root, &paths, feed.clone()).unwrap();
        let dir = root.join("000000000000002a");
        let keeper = m.spawn(SHORT, quiet).unwrap();
        thread::sleep(clip::files::STALL + Duration::from_secs(1));
        assert!(mounted(&dir), "it may come again");
        feed.progress();
        fs::write(&paths[0], &body).unwrap();
        feed.done();
        assert!(fs::read(dir.join("a.bin")).unwrap() == body);
        keeper.join().unwrap();
        assert!(!mounted(&dir));
    }

    #[test]
    fn cp_copies_the_files_as_they_come_and_the_mount_goes_once_they_are_read() {
        if !can_mount() {
            return;
        }
        let t = TempDir::new("mount-cp");
        let big = data(3 * 1024 * 1024 + 17, 1);
        let small = data(5000, 2);
        let feed = copy(
            &t,
            vec![
                folder("d"),
                file("d/big.bin", big.len() as u64),
                file("d/empty", 0),
                file("small.txt", small.len() as u64),
            ],
        );
        let root = t.0.join("stream");
        let out = t.0.join("out");
        fs::create_dir_all(&out).unwrap();
        let m = Mount::at(
            &root,
            &[feed.dir().join("d"), feed.dir().join("small.txt")],
            feed.clone(),
        )
        .unwrap();
        let dir = root.join("000000000000002a");
        assert_eq!(m.paths(), [dir.join("d"), dir.join("small.txt")]);
        assert!(mounted(&dir));
        assert_eq!(
            fs::metadata(dir.join("d/big.bin")).unwrap().len(),
            big.len() as u64
        );
        // Shown writable, still read-only.
        const EROFS: i32 = 30;
        let e = fs::write(dir.join("d/new.txt"), b"x").unwrap_err();
        assert_eq!(e.raw_os_error(), Some(EROFS), "{e}");
        let e = OpenOptions::new()
            .write(true)
            .open(dir.join("d/big.bin"))
            .unwrap_err();
        assert_eq!(e.raw_os_error(), Some(EROFS), "{e}");
        let e = fs::create_dir(dir.join("d/sub")).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(EROFS), "{e}");

        let mut cp = Command::new("cp")
            .arg("-r")
            .args(m.paths())
            .arg(&out)
            .spawn()
            .unwrap();
        let (written_tx, written) = std::sync::mpsc::channel();
        let writer = {
            let (feed, big, small) = (feed.clone(), big.clone(), small.clone());
            thread::spawn(move || {
                let d = feed.dir().join("d");
                fs::create_dir_all(&d).unwrap();
                write_slowly(&feed, &d.join("big.bin"), &big);
                fs::write(d.join("empty"), b"").unwrap();
                write_slowly(&feed, &feed.dir().join("small.txt"), &small);
                written_tx.send(()).unwrap();
                thread::sleep(Duration::from_millis(500));
                feed.done();
            })
        };
        let keeper = m.spawn(SHORT, quiet).unwrap();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(cp.try_wait().unwrap(), None, "cp waits for the files");
        written.recv().unwrap();
        assert!(cp.wait().unwrap().success());
        writer.join().unwrap();
        assert!(fs::read(out.join("d/big.bin")).unwrap() == big, "big");
        assert_eq!(fs::read(out.join("small.txt")).unwrap(), small);
        assert_eq!(fs::read(out.join("d/empty")).unwrap(), b"");
        // cp keeps the modes: what came is the user's to change.
        for p in [out.join("d"), out.join("d/big.bin"), out.join("small.txt")] {
            let mode = fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o200, 0o200, "{} is {mode:o}", p.display());
        }
        fs::write(out.join("d/new.txt"), b"x").unwrap();
        OpenOptions::new()
            .append(true)
            .open(out.join("d/big.bin"))
            .unwrap()
            .write_all(b"x")
            .unwrap();

        keeper.join().unwrap();
        assert!(!mounted(&dir));
        assert!(!dir.exists());
        drop(feed);
    }

    /// Mounts a copy of `names`, each `size` bytes, that comes in over
    /// about a second and is in once `go` says so (or fails at once when
    /// called off), given up on as `g` says.
    fn coming(
        t: &TempDir,
        names: &[&str],
        size: usize,
        g: GiveUp,
    ) -> (Mount, Arc<Feed>, mpsc::Sender<()>, JoinHandle<()>) {
        let feed = copy(t, names.iter().map(|n| file(n, size as u64)).collect());
        let paths: Vec<PathBuf> = names.iter().map(|n| feed.dir().join(n)).collect();
        let m = Mount::with(&t.0.join("stream"), &paths, feed.clone(), g).unwrap();
        let (go, wait) = mpsc::channel();
        let writer = {
            let feed = feed.clone();
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            thread::spawn(move || {
                let body = data(size, 7);
                for name in names {
                    let mut f = fs::File::create_new(feed.dir().join(name)).unwrap();
                    for piece in body.chunks(size / 20) {
                        if feed.state() != State::Coming {
                            return;
                        }
                        f.write_all(piece).unwrap();
                        feed.progress();
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                let _ = wait.recv();
                feed.done();
            })
        };
        (m, feed, go, writer)
    }

    /// Reads the first `n` bytes of `path`, as one look at its start, and
    /// closes it.
    fn look(path: &Path, n: usize) {
        let mut f = fs::File::open(path).unwrap();
        let mut start = vec![0u8; n];
        f.read_exact(&mut start).unwrap();
        assert!(start == data(n, 7));
    }

    #[test]
    fn looks_at_the_start_of_a_copy_coming_in_call_nothing_off() {
        if !can_mount() {
            return;
        }
        const SIZE: usize = 4 << 20;
        // Looks at its start, as for its type or by head -c 100, and one
        // closed unread: then nothing is open for long.
        let t = TempDir::new("give-up-look");
        let (g, stopped) = give_up(300);
        let (m, feed, go, writer) = coming(&t, &["a.bin", "b.bin"], SIZE, g);
        for n in [4096, 100, 64 << 10] {
            look(&m.paths()[0], n);
            assert!(
                stopped.recv_timeout(Duration::from_millis(1500)).is_err(),
                "looked at {n} bytes"
            );
        }
        fs::File::open(&m.paths()[1]).unwrap();
        assert!(
            stopped.recv_timeout(Duration::from_millis(1500)).is_err(),
            "closed unread"
        );
        assert_eq!(feed.state(), State::Coming);
        go.send(()).unwrap();
        writer.join().unwrap();
        assert_eq!(feed.state(), State::Done);
        drop(m);
    }

    /// Run by `a_mount_off_goes_with_its_folder_whatever_its_helper_does`
    /// in a process of its own, `FUSERMOUNT_PATH` naming a helper that does
    /// not end after it took a mount off: says for a mount which that helper
    /// takes off, and for one taken off by another before, whether its
    /// folder went.
    #[test]
    #[ignore]
    fn unmount_with_a_helper_that_stays() {
        let Some(real) = std::env::var_os("FLOE_STREAM_TEST_HELPER") else {
            return;
        };
        for taken_off in [false, true] {
            let t = TempDir::new("helper-stays");
            let feed = copy(&t, vec![file("a.bin", 0)]);
            fs::write(feed.dir().join("a.bin"), b"").unwrap();
            feed.done();
            let path = feed.dir().join("a.bin");
            let m = Mount::at(&t.0.join("stream"), &[path], feed).unwrap();
            let dir = m.mounted.path().to_owned();
            assert!(mounted(&dir));
            if taken_off {
                let mut cmd = Command::new(&real);
                assert!(cmd.arg("-u").arg(&dir).status().unwrap().success());
            }
            let _keeper = m.spawn(SHORT, quiet).unwrap();
            let off = until(|| !mounted(&dir));
            let begun = Instant::now();
            let gone = until(|| !dir.exists());
            println!(
                "taken off {taken_off}: off {off}, folder gone {gone} after {:?}",
                begun.elapsed()
            );
        }
    }

    #[test]
    fn a_mount_off_goes_with_its_folder_whatever_its_helper_does() {
        if !can_mount() {
            return;
        }
        let t = TempDir::new("helper");
        let stays = t.0.join("fusermount3");
        let script = "#!/bin/sh\n\
             \"$FLOE_STREAM_TEST_HELPER\" \"$@\" || exit\n\
             [ \"$1\" != -u ] || exec sleep 45\n";
        fs::write(&stays, script).unwrap();
        fs::set_permissions(&stays, fs::Permissions::from_mode(0o755)).unwrap();
        let run = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "stream_linux::tests::unmount_with_a_helper_that_stays",
            ])
            .args(["--ignored", "--nocapture", "--test-threads=1"])
            .env("FLOE_STREAM_TEST_HELPER", helper().unwrap())
            .env("FUSERMOUNT_PATH", &stays)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&run.stdout);
        for taken_off in [false, true] {
            let went = format!("taken off {taken_off}: off true, folder gone true");
            assert!(said.contains(&went), "{went}: {said}");
        }
    }

    #[test]
    fn a_mount_is_told_from_a_folder() {
        let t = TempDir::new("is-mounted");
        assert!(!is_mounted(&t.0), "a folder");
        assert!(!is_mounted(&t.0.join("none")), "nothing there");
        assert!(is_mounted(Path::new("/proc")), "a mount");
        if !can_mount() {
            return;
        }
        let feed = copy(&t, vec![file("a.bin", 5)]);
        let path = feed.dir().join("a.bin");
        // Through a link, by which the list of mounts does not name it.
        let link = t.0.join("link");
        std::os::unix::fs::symlink(&t.0, &link).unwrap();
        let m = Mount::at(&link.join("stream"), &[path], feed).unwrap();
        let dir = m.mounted.path().to_owned();
        assert!(is_mounted(&dir));
        assert!(!mounted(&dir));
        drop(m);
        assert!(!is_mounted(&dir));
    }

    #[test]
    fn a_mount_helper_that_hangs_is_given_up_on() {
        let run = |program: &str, args: &[&str], limit| {
            let mut cmd = Command::new(program);
            cmd.args(args);
            run_helper(cmd, limit, || false)
        };
        let begun = Instant::now();
        let r = run("sleep", &["20"], Duration::from_millis(200));
        assert!(matches!(r, Err(NotUnmounted::Refused(_))), "{r:?}");
        assert!(begun.elapsed() < Duration::from_secs(10));

        assert!(run("true", &[], RUN_LIMIT).is_ok());
        let r = run("sh", &["-c", "echo busy >&2; exit 1"], RUN_LIMIT);
        assert!(matches!(r, Err(NotUnmounted::Refused(e)) if e == "busy"));
        let r = run("/no/such/helper", &[], RUN_LIMIT);
        assert!(matches!(r, Err(NotUnmounted::NoHelper(_))));
    }

    #[test]
    fn cp_cancelled_midway_calls_the_copy_off_and_cp_going_through_does_not() {
        if !can_mount() {
            return;
        }
        const SIZE: usize = 4 << 20;
        let wait = Duration::from_millis(1500);

        // cp killed with half the file copied, then a look at its start:
        // called off, the mount goes.
        let t = TempDir::new("give-up-kill");
        let (g, stopped) = give_up(300);
        let (m, feed, go, writer) = coming(&t, &["a.bin"], SIZE, g);
        let out = t.0.join("out.bin");
        let mut cp = Command::new("cp")
            .arg(&m.paths()[0])
            .arg(&out)
            .spawn()
            .unwrap();
        assert!(until(
            || fs::metadata(&out).is_ok_and(|m| m.len() >= SIZE as u64 / 2)
        ));
        cp.kill().unwrap();
        cp.wait().unwrap();
        // The kernel read ahead for cp bytes of the file still coming: the
        // read ends with cp, not when the copy stalls, and holds the look up
        // no longer.
        let looked = Instant::now();
        look(&m.paths()[0], 100);
        assert!(
            looked.elapsed() < Duration::from_secs(5),
            "looked in {:?}",
            looked.elapsed()
        );
        assert_eq!(stopped.recv_timeout(wait), Ok(42));
        feed.fail("called off");
        drop(go);
        writer.join().unwrap();
        let dir = m.paths()[0].parent().unwrap().to_owned();
        let keeper = m.spawn(SHORT, quiet).unwrap();
        assert!(until(|| keeper.is_finished()), "unmounted");
        keeper.join().unwrap();
        assert!(!mounted(&dir));

        // A look at the start, then cp through to the end; cp -r of two
        // files through to the end.
        for (names, first) in [(&["a.bin"][..], true), (&["a.bin", "b.bin"][..], false)] {
            let t = TempDir::new("give-up-through");
            let (g, stopped) = give_up(300);
            let (m, feed, go, writer) = coming(&t, names, SIZE, g);
            if first {
                look(&m.paths()[0], 10);
            }
            let out = t.0.join("out");
            fs::create_dir_all(&out).unwrap();
            let mut cp = Command::new("cp")
                .arg("-r")
                .args(m.paths())
                .arg(&out)
                .spawn()
                .unwrap();
            thread::sleep(Duration::from_millis(500));
            go.send(()).unwrap();
            assert!(cp.wait().unwrap().success());
            writer.join().unwrap();
            for n in names {
                assert!(fs::read(out.join(n)).unwrap() == data(SIZE, 7), "{n}");
            }
            assert!(stopped.recv_timeout(wait).is_err(), "{names:?}");
            assert_eq!(feed.state(), State::Done);
            drop(m);
        }
    }

    #[test]
    fn a_copy_mounted_twice_goes_on_when_cp_stops_in_one_and_reads_on_in_the_other() {
        if !can_mount() {
            return;
        }
        const SIZE: usize = 4 << 20;
        let t = TempDir::new("give-up-twice");
        let (g, stopped) = give_up(300);
        let (drag, feed, go, writer) = coming(&t, &["a.bin"], SIZE, g.clone());
        let paste = Mount::with(
            &t.0.join("stream").join(PASTE),
            &[feed.dir().join("a.bin")],
            feed.clone(),
            g,
        )
        .unwrap();
        let (cut, whole) = (t.0.join("cut.bin"), t.0.join("whole.bin"));
        let mut cp_drag = Command::new("cp")
            .arg(&drag.paths()[0])
            .arg(&cut)
            .spawn()
            .unwrap();
        let mut cp_paste = Command::new("cp")
            .arg(&paste.paths()[0])
            .arg(&whole)
            .spawn()
            .unwrap();
        // Far enough for the cut one to count as given up on.
        let started = |p: &Path| fs::metadata(p).is_ok_and(|m| m.len() >= SIZE as u64 / 2);
        assert!(until(|| started(&cut) && started(&whole)));
        cp_drag.kill().unwrap();
        cp_drag.wait().unwrap();
        assert!(
            stopped.recv_timeout(Duration::from_millis(1500)).is_err(),
            "read on in the other mount"
        );
        // The file all in, the copy not checked yet: cp ends.
        assert!(cp_paste.wait().unwrap().success());
        go.send(()).unwrap();
        writer.join().unwrap();
        assert!(fs::read(&whole).unwrap() == data(SIZE, 7));
        assert!(
            stopped.recv_timeout(Duration::from_millis(1500)).is_err(),
            "read to its end"
        );
        assert_eq!(feed.state(), State::Done);
    }

    #[test]
    fn cp_fails_when_the_copy_fails_before_the_file_is_in_and_an_open_file_keeps_the_mount() {
        if !can_mount() {
            return;
        }
        let t = TempDir::new("mount-bad");
        let body = data(1024 * 1024, 5);
        let feed = copy(&t, vec![file("a.bin", body.len() as u64)]);
        // Half of the file is in when the copy fails.
        fs::write(feed.dir().join("a.bin"), &body[..body.len() / 2]).unwrap();
        let root = t.0.join("stream");
        let out = t.0.join("out");
        fs::create_dir_all(&out).unwrap();
        let m = Mount::at(&root, &[feed.dir().join("a.bin")], feed.clone()).unwrap();
        let path = m.paths()[0].clone();
        let dir = root.join("000000000000002a");
        let held = fs::File::open(&path).unwrap();
        let keeper = m.spawn(SHORT, quiet).unwrap();
        let failing = {
            let feed = feed.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                feed.fail("SHA-256 does not match");
            })
        };
        let cp = Command::new("cp")
            .arg(&path)
            .arg(&out)
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        failing.join().unwrap();
        assert!(!cp.status.success());
        let err = String::from_utf8_lossy(&cp.stderr);
        assert!(err.contains("Input/output error"), "{err}");

        thread::sleep(SHORT.quiet * 3);
        assert!(mounted(&dir), "kept while a file is open");
        drop(held);
        assert!(until(|| keeper.is_finished()), "unmounted once closed");
        keeper.join().unwrap();
        assert!(!mounted(&dir));
        assert!(!dir.exists());
    }

    #[test]
    fn a_copy_mounted_for_a_drag_and_for_a_paste_is_mounted_twice_apart() {
        if !can_mount() {
            return;
        }
        let t = TempDir::new("mount-both");
        let root = t.0.join("stream");
        let body = data(70_000, 4);
        let feed = copy(&t, vec![file("a.bin", body.len() as u64)]);
        fs::write(feed.dir().join("a.bin"), &body).unwrap();
        feed.done();
        let path = [feed.dir().join("a.bin")];
        let drag = Mount::at(&root, &path, feed.clone()).unwrap();
        let paste = Mount::at(&root.join(PASTE), &path, feed.clone()).unwrap();
        let p = paste.paths()[0].clone();
        assert_eq!(p, root.join(PASTE).join("000000000000002a").join("a.bin"));
        drop(drag);
        assert!(mounted(p.parent().unwrap()), "the paste's stays");
        assert!(fs::read(&p).unwrap() == body);
        let drag = Mount::at(&root, &path, feed.clone()).unwrap();
        let d = drag.paths()[0].clone();
        drop(paste);
        assert!(!mounted(p.parent().unwrap()));
        assert!(mounted(d.parent().unwrap()), "the drag's stays");
        assert!(fs::read(&d).unwrap() == body);
    }

    /// Run by `a_mount_left_by_a_run_gone_is_cleared` in a process of its
    /// own: mounts in `FLOE_STREAM_TEST_ROOT` and waits to be killed.
    #[test]
    #[ignore]
    fn mount_and_wait_to_be_killed() {
        let Some(root) = std::env::var_os("FLOE_STREAM_TEST_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let dir = root.with_file_name("000000000000002a");
        fs::create_dir_all(&dir).unwrap();
        let feed = Feed::new(42, dir.clone(), Arc::from(vec![file("a.bin", 10)]));
        let m = Mount::at(&root, &[dir.join("a.bin")], feed.clone()).unwrap();
        let p = Mount::at(&root.join(PASTE), &[dir.join("a.bin")], feed).unwrap();
        // As a file manager looking at them does: the kernel keeps their
        // attributes, and answers for them after the program is gone.
        for path in [&m.paths()[0], &p.paths()[0]] {
            fs::metadata(path.parent().unwrap()).unwrap();
        }
        println!(
            "mounted {} {}",
            m.paths()[0].display(),
            p.paths()[0].display()
        );
        std::io::stdout().flush().unwrap();
        if std::env::var_os("FLOE_STREAM_TEST_EXIT").is_some() {
            std::process::exit(0);
        }
        thread::sleep(Duration::from_secs(60));
    }

    /// Starts `mount_and_wait_to_be_killed` mounting in `root`, and waits
    /// until it mounted; exiting at once with `exit`.
    fn mount_in_child(root: &Path, exit: bool) -> std::process::Child {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "stream_linux::tests::mount_and_wait_to_be_killed",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FLOE_STREAM_TEST_ROOT", root)
        .stdout(Stdio::piped());
        if exit {
            cmd.env("FLOE_STREAM_TEST_EXIT", "1");
        }
        let mut child = cmd.spawn().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let up = lines.any(|l| l.is_ok_and(|l| l.contains("mounted /")));
        assert!(up, "the child mounted");
        child
    }

    #[test]
    fn mounts_go_when_the_program_exits() {
        if !can_mount() {
            return;
        }
        let t = TempDir::new("mount-exit");
        let root = t.0.join("stream");
        let mut child = mount_in_child(&root, true);
        let status = child.wait().unwrap();
        assert!(status.success());
        for d in [
            root.join("000000000000002a"),
            root.join(PASTE).join("000000000000002a"),
        ] {
            assert!(!mounted(&d), "{} unmounted at the exit", d.display());
            assert!(!d.exists());
        }
    }

    #[test]
    fn a_mount_left_by_a_run_gone_is_cleared() {
        if !can_mount() {
            return;
        }
        let t = TempDir::new("mount-stale");
        let root = t.0.join("stream");
        fs::create_dir_all(root.join("00000000000000ff")).unwrap();
        fs::create_dir_all(root.join("keep-me")).unwrap();
        let mut child = mount_in_child(&root, false);
        child.kill().unwrap();
        child.wait().unwrap();
        let dir = root.join("000000000000002a");
        let pasted = root.join(PASTE).join("000000000000002a");
        for d in [&dir, &pasted] {
            assert!(mounted(d));
            assert_eq!(
                listed(d, LIST_WAIT).unwrap().unwrap_err().kind(),
                io::ErrorKind::NotConnected
            );
            println!(
                "{}: its attributes {}",
                d.display(),
                match fs::metadata(d) {
                    Ok(_) => "still answer".to_string(),
                    Err(e) => format!("fail: {e}"),
                }
            );
        }

        let live = TempDir::new("mount-live");
        let d = live.0.join("000000000000002b");
        fs::create_dir_all(&d).unwrap();
        let feed = Feed::new(43, d.clone(), Arc::from(vec![file("a.bin", 1)]));
        let m = Mount::at(&root, &[d.join("a.bin")], feed).unwrap();
        let live_dir = root.join("000000000000002b");

        clear_stale(&root, quiet);
        assert!(!mounted(&dir), "the dead mount went");
        assert!(!dir.exists());
        assert!(!mounted(&pasted), "the dead mount of a paste went");
        assert!(!pasted.exists());
        assert!(
            !root.join("00000000000000ff").exists(),
            "an empty folder went"
        );
        assert!(root.join("keep-me").exists(), "not a mount's name");
        assert!(mounted(&live_dir), "a live mount stays");
        drop(m);
        assert!(!mounted(&live_dir));
    }

    /// A copy of many files side by side, as when a folder's files are all
    /// selected rather than the folder, is not looked through once per file.
    #[test]
    fn many_files_side_by_side_are_found_at_once() {
        let t = TempDir::new("many");
        let entries: Vec<_> = (0..60_000).map(|i| file(&format!("f{i}"), 1)).collect();
        let feed = copy(&t, entries);
        let mut paths: Vec<PathBuf> = feed
            .entries()
            .iter()
            .map(|e| feed.dir().join(&e.name))
            .collect();
        // The last is not in the copy, so nothing is mounted.
        paths.push(feed.dir().join("other"));
        let (at, before) = (Instant::now(), crate::thread_time());
        let r = Mount::at(&t.0.join("stream"), &paths, feed);
        let (passed, took) = (at.elapsed(), crate::thread_time() - before);
        eprintln!("{} files side by side: {took:?} of {passed:?}", paths.len());
        assert!(r.is_err_and(|e| e.ends_with("is not in the copy")));
        assert!(took < Duration::from_secs(2), "{took:?}");
    }
}
