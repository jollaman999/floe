//! Placeholders on Windows: files offered by a real path before they are
//! all in, through the Cloud Files API, so that Explorer copies them with
//! its own (Windows 10/11) copy window and any program can read them.
//!
//! `%LOCALAPPDATA%\floe\stream` is a sync root Floe registers (without a
//! package) and connects to as it first needs it. A copy offered so gets a
//! folder `stream\<id>\` of placeholders named and sized as its entries,
//! each knowing its copy and entry ([`identity`]). Reading one makes
//! Windows ask Floe for the bytes the read needs (`FETCH_DATA`; the
//! hydration policy is progressive, so a copy engine gets a file in parts
//! as they come (CopyFile2 asks for 1 MiB at a time) and stops between
//! them when its copy is cancelled). A thread of its own reads them from
//! the copy's [`Feed`] as they come and hands them over in whole pages
//! ([`serve`]), the end of the file as it is, as soon as the file is all
//! in (see [`super::stream`]); when the copy fails before, Windows is told
//! the read failed, and the copy reading the placeholder stops with an
//! error. A filled placeholder holds its bytes as well, until its folder
//! goes.
//!
//! A virus scanner may look into a file as it is opened: Windows asks for
//! all of it, and the open waits. Windows lets such an open go after 30 s,
//! and the copy engine then failed (0x8007017B) on the file; with the full
//! policy its open waited for the whole copy instead, and a cancelled copy
//! went on to the end. Such a read, all of a large file asked for first
//! thing after it opened ([`open_read`]), is served once the file is in and
//! failed when it is not in after [`OPEN_WAIT`]: the open goes on and the
//! program reads in parts. A program reading all of a large file in one
//! piece first thing after opening it, before it is in, fails so too.
//!
//! A program reading file after file (Explorer copying a folder) finds the
//! small ones further on as plain files: the received file itself, under a
//! second name (a hard link) in place of its placeholder, once it is done
//! with ([`Placements::next_to_give`]). Filling a placeholder takes Windows
//! longer than copying a small file does, and writes its bytes once more.
//! Windows tells nothing of those, so a placeholder is left among them every
//! [`LEFT_EVERY`] files to say how far the program is.
//!
//! The folder goes once nothing offers the copy and nothing happened to it
//! for [`GRACE`] (a program that took the paths may open them a little
//! later), with no placeholder open: as Windows tells, or, as a program
//! ended by force is never told closed, when each can be had alone. Folders
//! left by an earlier run go when Floe starts ([`clean_left`]);
//! uninstalling unregisters the sync root ([`remove`]).
//!
//! A program that had the copy open for [`HELD`] and closed it all, a file
//! read but not to its end, with nothing opened again for [`CONFIRM`],
//! stopped in the middle (the user cancelled its copy): the copy, still
//! coming, is given up ([`Feed::give_up`]). One looking into a file closes
//! it sooner. Windows did not call off a read asked for as the file was
//! opened (`CANCEL_FETCH_DATA`) when the copy reading it was cancelled.

use std::collections::HashSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::Entry;
use super::stream::{Feed, State};
use super::transfer::dir_name;

/// Windows takes the bytes of a placeholder in whole pages of this many,
/// but for the end of the file.
pub(crate) const PAGE: u64 = 4096;
/// Most bytes handed over at once.
const CHUNK: usize = 1 << 20;
/// How long the placeholders of a copy nothing offers nor has open stay.
pub(crate) const GRACE: Duration = Duration::from_secs(10);
/// [`GRACE`] of a copy with files given ahead ([`Placements::next_to_give`]),
/// whose reading Windows does not tell of.
pub(crate) const GRACE_GIVEN: Duration = Duration::from_secs(60);
/// How many entries past the one a program opened last files are given.
pub(crate) const AHEAD: usize = 64;
/// Of so many files in a row one is left a placeholder, sooner when those
/// given since the last one hold [`LEFT_BYTES`]: opening it tells how far
/// the program is, and that it still reads.
pub(crate) const LEFT_EVERY: usize = 32;
/// See [`LEFT_EVERY`].
pub(crate) const LEFT_BYTES: u64 = 4 << 20;
/// How long nothing of a copy is open before a read stopped in the middle
/// counts as given up: a program that looks into a file and opens it again
/// to copy it does so sooner.
pub(crate) const CONFIRM: Duration = Duration::from_secs(2);
/// How long a program must have had the copy open for a read of it stopped
/// in the middle to count as given up: one that looks into a file (a
/// preview, a check of what it is) closes it sooner.
pub(crate) const HELD: Duration = Duration::from_secs(2);

/// How long a read of all of a file asked for as it is opened
/// ([`open_read`]) may wait for the file to be in before it fails, short
/// of the 30 s after which Windows lets such an open go and the copy
/// engine Explorer pastes with fails on the file.
pub(crate) const OPEN_WAIT: Duration = Duration::from_secs(20);
/// Files of at most this many bytes are read whole as they are opened by
/// copy engines too, in one piece: their reads never count as
/// [`open_read`].
pub(crate) const OPEN_SMALL: u64 = 1 << 20;

/// Paths with this many UTF-16 units or more go to Windows with the
/// `\\?\` prefix, which lifts the limit of 260 (the program declares no
/// long paths in a manifest); shorter ones go as they are.
pub(crate) const LONG: usize = 248;

/// `path` (UTF-16, absolute, no closing NUL) for a call that adds up to
/// `more` units to it: as it is when all fits under [`LONG`], else with
/// the prefix for long paths, `\\?\C:\...` or `\\?\UNC\server\...`.
pub(crate) fn long_path(path: &[u16], more: usize) -> Vec<u16> {
    let unit = |c: char| c as u16;
    let backslash = |u: u16| if u == unit('/') { unit('\\') } else { u };
    if path.len() + more < LONG {
        return path.to_vec();
    }
    let lead: Vec<u16> = path.iter().take(4).map(|&u| backslash(u)).collect();
    let is = |s: &str| lead.iter().copied().eq(s.encode_utf16());
    if is(r"\\?\") || is(r"\\.\") {
        return path.to_vec();
    }
    let (prefix, rest): (&str, &[u16]) = if lead.starts_with(&[unit('\\'), unit('\\')]) {
        (r"\\?\UNC\", &path[2..])
    } else if path.get(1) == Some(&unit(':')) {
        (r"\\?\", path)
    } else {
        return path.to_vec();
    };
    prefix
        .encode_utf16()
        .chain(rest.iter().map(|&u| backslash(u)))
        .collect()
}

/// A read being served: of which copy, where it is, and its flag to
/// stop.
struct Active {
    id: u64,
    transfer: i64,
    start: u64,
    end: u64,
    stop: Arc<AtomicBool>,
}

/// The reads being served. A read is in from when Windows asks for it, so
/// that calling it off at once stops it too.
#[derive(Default)]
pub(crate) struct Actives {
    list: Vec<Active>,
}

impl Actives {
    /// Copy `id` is read, `start..end` of transfer `transfer`: the flag
    /// [`Actives::cancel`] sets.
    pub fn begin(&mut self, id: u64, transfer: i64, start: u64, end: u64) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        self.list.push(Active {
            id,
            transfer,
            start,
            end,
            stop: stop.clone(),
        });
        stop
    }

    /// Windows called off `from..to` of transfer `transfer`: the reads of
    /// it in that range stop.
    pub fn cancel(&self, transfer: i64, from: u64, to: u64) {
        for a in &self.list {
            if a.transfer == transfer && a.start < to && from < a.end {
                a.stop.store(true, Ordering::SeqCst);
            }
        }
    }

    /// The read whose flag is `stop` ended.
    pub fn end(&mut self, stop: &Arc<AtomicBool>) {
        self.list.retain(|a| !Arc::ptr_eq(&a.stop, stop));
    }

    /// Something of copy `id` is being read.
    pub fn reading(&self, id: u64) -> bool {
        self.list.iter().any(|a| a.id == id)
    }
}

/// The bytes a request for `len` bytes at `offset` of a file of `size` is
/// served with: from the start of the page `offset` is in to the end of the
/// page the request ends in, or the end of the file.
pub(crate) fn span(offset: u64, len: u64, size: u64) -> (u64, u64) {
    let start = (offset / PAGE * PAGE).min(size);
    let end = offset.saturating_add(len).min(size);
    let end = end.div_ceil(PAGE).saturating_mul(PAGE).min(size);
    (start, end.max(start))
}

/// How many of `filled` bytes read from `at` (the start of a page) on may
/// go now, the span ending at `end`: all when they reach it, else whole
/// pages.
pub(crate) fn ready(at: u64, filled: usize, end: u64) -> usize {
    if at + filled as u64 >= end {
        filled
    } else {
        filled / PAGE as usize * PAGE as usize
    }
}

/// Why [`serve`] stopped short.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// The bytes cannot be had (the copy failed, its SHA-256 does not
    /// match, nothing came for too long): Windows is to hear the read
    /// failed.
    Failed(String),
    /// Windows no longer waits for them (called off, or the handing over
    /// failed): nothing to tell it.
    Gone(String),
}

/// Reads `start..end` from `r` (at `start` already) and hands the bytes to
/// `send` (with where they go) as they come: in whole pages, the last piece
/// up to `end` as it is. `stop` set ends it. On failure, says from where
/// on the bytes did not go, and why.
pub(crate) fn serve(
    r: &mut impl Read,
    start: u64,
    end: u64,
    stop: &AtomicBool,
    send: &mut dyn FnMut(u64, &[u8]) -> Result<(), String>,
) -> Result<(), (u64, Stop)> {
    let len = end.saturating_sub(start);
    let mut buf = vec![0u8; (len.min(CHUNK as u64) as usize).max(1)];
    let mut at = start;
    let mut filled = 0usize;
    while at < end {
        if stop.load(Ordering::SeqCst) {
            return Err((at, Stop::Gone("called off by Windows".into())));
        }
        let left = (end - at) as usize - filled;
        let want = left.min(buf.len() - filled);
        let n = match r.read(&mut buf[filled..filled + want]) {
            Ok(0) => {
                return Err((
                    at,
                    Stop::Failed(format!("the file ends at {} of {end}", at + filled as u64)),
                ));
            }
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err((at, Stop::Failed(e.to_string()))),
        };
        filled += n;
        let go = ready(at, filled, end);
        if go > 0 {
            send(at, &buf[..go]).map_err(|e| (at, Stop::Gone(e)))?;
            buf.copy_within(go..filled, 0);
            filled -= go;
            at += go as u64;
        }
    }
    Ok(())
}

/// Whether a read of `len` bytes at `offset` of a file of `size` is one
/// asked for as the file is opened, before the program opening it read
/// anything (`fresh`: the first since it was opened): all of a file larger
/// than [`OPEN_SMALL`]. A virus scanner looks into the file so as it is
/// opened (Windows asks for all of it, the open waiting), and lets the
/// open go on when the read fails.
pub(crate) fn open_read(offset: u64, len: u64, size: u64, fresh: bool) -> bool {
    fresh && offset == 0 && len >= size && size > OPEN_SMALL
}

/// How [`wait_in`] ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Waited {
    /// The file is in: every read of it is served at once.
    In,
    /// The copy is not coming: why.
    Failed(String),
    /// Not in after the time given.
    Late,
    /// `stop` was set.
    Stopped,
}

/// Waits up to `wait` for file entry `index` of the copy of `feed` to be
/// in, looking every [`OPEN_POLL`].
pub(crate) fn wait_in(feed: &Feed, index: usize, wait: Duration, stop: &AtomicBool) -> Waited {
    let started = Instant::now();
    loop {
        match feed.state() {
            State::Done => return Waited::In,
            State::Failed(why) => return Waited::Failed(why),
            State::Coming if feed.file_in(index) => return Waited::In,
            State::Coming => {}
        }
        if stop.load(Ordering::SeqCst) {
            return Waited::Stopped;
        }
        if started.elapsed() >= wait {
            return Waited::Late;
        }
        std::thread::sleep(OPEN_POLL);
    }
}

/// How often [`wait_in`] looks at the copy.
const OPEN_POLL: Duration = Duration::from_millis(50);

/// What a placeholder knows of itself: its copy and its entry there.
pub(crate) fn identity(id: u64, index: usize) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&id.to_le_bytes());
    b[8..].copy_from_slice(&(index as u64).to_le_bytes());
    b
}

/// The copy and entry of a placeholder, from its [`identity`].
pub(crate) fn of_identity(b: &[u8]) -> Option<(u64, usize)> {
    if b.len() != 16 {
        return None;
    }
    let id = u64::from_le_bytes(b[..8].try_into().ok()?);
    let index = usize::try_from(u64::from_le_bytes(b[8..].try_into().ok()?)).ok()?;
    Some((id, index))
}

/// The folder of the placeholders of copy `id` in the sync root `root`.
pub(crate) fn copy_dir(root: &Path, id: u64) -> PathBuf {
    root.join(dir_name(id))
}

/// The placeholders of the top-level items of `entries`, copy `id`.
pub(crate) fn tops(root: &Path, id: u64, entries: &[Entry]) -> Vec<PathBuf> {
    let dir = copy_dir(root, id);
    super::list::top_level(entries)
        .into_iter()
        .map(|n| dir.join(n))
        .collect()
}

/// `entries` in runs of neighbours in the same folder, in order (parents
/// come before what is in them): the folder, `/` between its parts, "" for
/// the copy's own, and the indices of the run.
pub(crate) fn runs(entries: &[Entry]) -> Vec<(String, Vec<usize>)> {
    let mut out: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        let parent = e.name.rsplit_once('/').map_or("", |(p, _)| p);
        match out.last_mut() {
            Some((p, run)) if p == parent => run.push(i),
            _ => out.push((parent.to_owned(), vec![i])),
        }
    }
    out
}

/// A copy offered as placeholders.
struct Placement {
    feed: Arc<Feed>,
    /// Offers of it alive ([`Placements::own`]).
    owners: usize,
    /// Its placeholders open for reading, writing or deleting, as Windows
    /// told (a program ended by force may never be told closed).
    open: usize,
    /// When it was last offered, let go of, opened, closed or read.
    last: Instant,
    /// Since when something of it is open, while something is.
    busy: Option<Instant>,
    /// How long it was open last time, until all of it was closed.
    held: Duration,
    /// Its files Windows asked bytes of, and those served to their end.
    fetched: HashSet<usize>,
    served: HashSet<usize>,
    /// Files served to their end and emptied again since.
    emptied: HashSet<usize>,
    /// Files opened that Windows asked no bytes of since.
    fresh: HashSet<usize>,
    /// Files with the received file itself in place of their placeholder.
    given: HashSet<usize>,
    /// The entries looked at to give: given, or left as they are.
    seen: HashSet<usize>,
    /// The files given in a row last, and the bytes in them.
    row: (usize, u64),
    /// The entry opened last by a program reading file after file.
    at: usize,
    /// A thread gives files now.
    giving: bool,
    /// A file that could not be given was told of.
    told: bool,
    /// None can be: the disk the received files are on does no such thing.
    cannot: bool,
    /// The drop of the offer that went last was taken by nothing, and
    /// nothing opened it since: it goes without waiting for [`GRACE`].
    unwanted: bool,
}

impl Placement {
    /// How long it stays after something last happened to it.
    fn grace(&self) -> Duration {
        if self.given.is_empty() {
            GRACE
        } else {
            GRACE_GIVEN
        }
    }
}

/// What to do about a copy nothing offers ([`Placements::sweep`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Sweep {
    /// Not here any more, or offered again: nothing.
    Done,
    /// Something happened to it lately: look again later.
    Wait,
    /// Nothing has it open: its folder goes (the feed, to let go of).
    Remove,
    /// Windows told of placeholders still open, or has files it tells
    /// nothing of: its folder goes if none is open after all.
    IfClosed,
}

/// The copies offered as placeholders, by id.
#[derive(Default)]
pub(crate) struct Placements {
    list: Vec<(u64, Placement)>,
}

impl Placements {
    fn get(&mut self, id: u64) -> Option<&mut Placement> {
        self.list.iter_mut().find(|(i, _)| *i == id).map(|(_, p)| p)
    }

    /// One more offer of `feed`'s copy. True when it is new here: its
    /// placeholders are to be made.
    pub fn own(&mut self, feed: &Arc<Feed>, now: Instant) -> bool {
        if let Some(p) = self.get(feed.id()) {
            p.owners += 1;
            p.last = now;
            p.unwanted = false;
            return false;
        }
        self.list.push((
            feed.id(),
            Placement {
                feed: feed.clone(),
                owners: 1,
                open: 0,
                last: now,
                busy: None,
                held: Duration::ZERO,
                fetched: HashSet::new(),
                served: HashSet::new(),
                emptied: HashSet::new(),
                fresh: HashSet::new(),
                given: HashSet::new(),
                seen: HashSet::new(),
                row: (0, 0),
                at: 0,
                giving: false,
                told: false,
                cannot: false,
                unwanted: false,
            },
        ));
        true
    }

    /// Takes copy `id` out (its placeholders could not be made, or they
    /// go): its feed, to let go of outside the lock.
    pub fn forget(&mut self, id: u64) -> Option<Arc<Feed>> {
        let i = self.list.iter().position(|(i, _)| *i == id)?;
        Some(self.list.swap_remove(i).1.feed)
    }

    /// An offer of copy `id` went. True when nothing offers it now: it is
    /// to be swept ([`Placements::sweep`]).
    pub fn disown(&mut self, id: u64, now: Instant) -> bool {
        let Some(p) = self.get(id) else {
            return false;
        };
        p.owners = p.owners.saturating_sub(1);
        p.last = now;
        p.owners == 0
    }

    /// The drop that offered copy `id` was taken by nothing: once nothing
    /// offers it, it goes at once ([`Placements::wait`]).
    pub fn unwanted(&mut self, id: u64) {
        if let Some(p) = self.get(id) {
            p.unwanted = true;
        }
    }

    /// How long copy `id`, which nothing offers now, is let be before it
    /// is first swept: [`GRACE`], for a program that took its paths and
    /// opens them a little later; nothing when no drop of it was taken.
    pub fn wait(&mut self, id: u64) -> Duration {
        match self.get(id) {
            Some(p) if p.unwanted => Duration::ZERO,
            _ => GRACE,
        }
    }

    /// Placeholder `index` of copy `id` was opened.
    pub fn opened(&mut self, id: u64, index: usize, now: Instant) {
        if let Some(p) = self.get(id) {
            if p.open == 0 {
                p.busy = Some(now);
            }
            p.open += 1;
            p.last = now;
            p.fresh.insert(index);
            p.unwanted = false;
        }
    }

    /// A placeholder of copy `id` was closed. True when none is open now:
    /// whether the reader gave up is to be looked at after [`CONFIRM`]
    /// ([`Placements::gave_up`]).
    pub fn closed(&mut self, id: u64, now: Instant) -> bool {
        let Some(p) = self.get(id) else {
            return false;
        };
        p.open = p.open.saturating_sub(1);
        p.last = now;
        if p.open > 0 {
            return false;
        }
        if let Some(since) = p.busy.take() {
            p.held = now.duration_since(since);
        }
        true
    }

    /// Windows asks for bytes of file `index` of copy `id`: its feed, and
    /// whether this is the first ask since the file was opened.
    pub fn fetched(&mut self, id: u64, index: usize, now: Instant) -> Option<(Arc<Feed>, bool)> {
        let p = self.get(id)?;
        p.last = now;
        p.emptied.remove(&index);
        p.fetched.insert(index);
        let fresh = p.fresh.remove(&index);
        Some((p.feed.clone(), fresh))
    }

    /// File `index` of copy `id` was served to its end.
    pub fn served(&mut self, id: u64, index: usize) {
        if let Some(p) = self.get(id) {
            p.served.insert(index);
        }
    }

    /// Placeholder `index` of copy `id` was opened, by a program that reads
    /// file after file when another was served before: the files after it
    /// are to be given. True when no thread does: one is to
    /// ([`Placements::next_to_give`]).
    pub fn reads_on(&mut self, id: u64, index: usize) -> bool {
        let Some(p) = self.get(id) else {
            return false;
        };
        if p.cannot || !p.served.iter().any(|i| *i != index) {
            return false;
        }
        p.at = index;
        !std::mem::replace(&mut p.giving, true)
    }

    /// The next file of copy `id` to give, at most [`AHEAD`] entries past
    /// the one opened last: a small one nothing asked bytes of yet. `None`
    /// when there is none now; the thread asking is done then. What became
    /// of it is told with [`Placements::gave`] or [`Placements::rests`].
    pub fn next_to_give(&mut self, id: u64) -> Option<(Arc<Feed>, usize)> {
        let p = self.get(id)?;
        for i in p.at + 1..=p.at.saturating_add(AHEAD) {
            let Some(e) = p.feed.entries().get(i) else {
                break;
            };
            if p.seen.contains(&i) {
                continue;
            }
            let (files, bytes) = p.row;
            let small = !e.dir && (1..=OPEN_SMALL).contains(&e.size);
            let left = files + 1 >= LEFT_EVERY || bytes + e.size > LEFT_BYTES;
            if small && !left && !p.fetched.contains(&i) {
                return Some((p.feed.clone(), i));
            }
            if !e.dir {
                p.row = (0, 0);
            }
            p.seen.insert(i);
        }
        p.giving = false;
        None
    }

    /// File `index` of copy `id` was given (`done`), or stays a placeholder.
    pub fn gave(&mut self, id: u64, index: usize, done: bool) {
        let Some(p) = self.get(id) else {
            return;
        };
        p.seen.insert(index);
        if done {
            let size = p.feed.entries().get(index).map_or(0, |e| e.size);
            p.given.insert(index);
            p.row = (p.row.0 + 1, p.row.1 + size);
        } else {
            p.row = (0, 0);
        }
    }

    /// A file of copy `id` could not be given: whether it is the first.
    pub fn first_not_given(&mut self, id: u64) -> bool {
        self.get(id)
            .is_some_and(|p| !std::mem::replace(&mut p.told, true))
    }

    /// No file of copy `id` can be given: the thread giving them ends, and
    /// none begins again.
    pub fn cannot_give(&mut self, id: u64) {
        if let Some(p) = self.get(id) {
            p.cannot = true;
            p.giving = false;
        }
    }

    /// The thread giving files of copy `id` ends: the next one is not in
    /// yet. The program comes to its placeholder, which starts another.
    pub fn rests(&mut self, id: u64) {
        if let Some(p) = self.get(id) {
            p.giving = false;
        }
    }

    /// The feed of copy `id` to give up, once: when nothing of it was open
    /// for [`CONFIRM`] after something had it open for [`HELD`], it is
    /// still coming, and a file of it was read but not to its end. The
    /// program reading stopped in the middle.
    pub fn gave_up(&mut self, id: u64, now: Instant) -> Option<Arc<Feed>> {
        let p = self.get(id)?;
        if p.open > 0 || now.duration_since(p.last) < CONFIRM || p.held < HELD {
            return None;
        }
        if p.feed.state() != State::Coming || p.fetched.is_subset(&p.served) {
            return None;
        }
        p.fetched.clear();
        Some(p.feed.clone())
    }

    /// The files of copy `id` to empty, by name: those served to their end
    /// and not emptied since, once nothing of it was open for [`CONFIRM`].
    /// Their bytes are in the copy's folder still; a placeholder read again
    /// is filled again.
    pub fn to_empty(&mut self, id: u64, now: Instant) -> Vec<String> {
        let Some(p) = self.get(id) else {
            return Vec::new();
        };
        if p.open > 0 || now.duration_since(p.last) < CONFIRM {
            return Vec::new();
        }
        let left = p.served.difference(&p.emptied);
        let mut now: Vec<usize> = left.filter(|i| !p.given.contains(i)).copied().collect();
        now.sort_unstable();
        let mut out = Vec::new();
        for i in now {
            if let Some(e) = p.feed.entries().get(i) {
                p.emptied.insert(i);
                out.push(e.name.clone());
            }
        }
        out
    }

    /// What to do about copy `id`, which nothing offered lately.
    pub fn sweep(&mut self, id: u64, now: Instant) -> Sweep {
        let Some(p) = self.get(id) else {
            return Sweep::Done;
        };
        if p.owners > 0 {
            Sweep::Done
        } else if !p.unwanted && now.duration_since(p.last) < p.grace() {
            Sweep::Wait
        } else if p.open == 0 && p.given.is_empty() {
            Sweep::Remove
        } else {
            Sweep::IfClosed
        }
    }

    /// Takes copy `id` out if nothing offers it: its feed.
    pub fn expire(&mut self, id: u64) -> Option<Arc<Feed>> {
        if self.get(id)?.owners > 0 {
            return None;
        }
        self.forget(id)
    }
}
#[cfg(windows)]
pub use imp::{Placed, clean_left, place, remove, remove_at, root, start_at, unwanted};

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::fs;
    use std::io::{self, Seek, SeekFrom};
    use std::mem::{offset_of, size_of, zeroed};
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use windows_sys::Win32::Foundation::{
        HANDLE, NTSTATUS, STATUS_CLOUD_FILE_UNSUCCESSFUL, STATUS_SUCCESS,
    };
    use windows_sys::Win32::Storage::CloudFilters::{
        CF_CALLBACK_CANCEL_FLAG_IO_TIMEOUT, CF_CALLBACK_INFO, CF_CALLBACK_PARAMETERS,
        CF_CALLBACK_REGISTRATION, CF_CALLBACK_TYPE_CANCEL_FETCH_DATA, CF_CALLBACK_TYPE_FETCH_DATA,
        CF_CALLBACK_TYPE_NONE, CF_CALLBACK_TYPE_NOTIFY_FILE_CLOSE_COMPLETION,
        CF_CALLBACK_TYPE_NOTIFY_FILE_OPEN_COMPLETION, CF_CONNECT_FLAG_NONE,
        CF_CREATE_FLAG_STOP_ON_ERROR, CF_DEHYDRATE_FLAG_NONE, CF_FS_METADATA,
        CF_HARDLINK_POLICY_NONE, CF_HYDRATION_POLICY, CF_HYDRATION_POLICY_MODIFIER_NONE,
        CF_HYDRATION_POLICY_PROGRESSIVE, CF_INSYNC_POLICY_NONE, CF_OPERATION_INFO,
        CF_OPERATION_PARAMETERS, CF_OPERATION_PARAMETERS_0_0, CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
        CF_OPERATION_TYPE_TRANSFER_DATA, CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION,
        CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC, CF_PLACEHOLDER_CREATE_INFO,
        CF_PLACEHOLDER_MANAGEMENT_POLICY_DEFAULT, CF_POPULATION_POLICY,
        CF_POPULATION_POLICY_ALWAYS_FULL, CF_POPULATION_POLICY_MODIFIER_NONE,
        CF_REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION_ON_ROOT,
        CF_REGISTER_FLAG_MARK_IN_SYNC_ON_ROOT, CF_REGISTER_FLAG_UPDATE, CF_SYNC_POLICIES,
        CF_SYNC_REGISTRATION, CfConnectSyncRoot, CfCreatePlaceholders, CfDehydratePlaceholder,
        CfExecute, CfRegisterSyncRoot, CfReportProviderProgress, CfUnregisterSyncRoot,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_BASIC_INFO,
    };
    use windows_sys::core::GUID;

    use super::super::stream::Feed;
    use super::super::{lock, meta, note};
    use super::{
        Actives, CONFIRM, GRACE, OPEN_WAIT, Placements, Stop, Sweep, Waited, copy_dir, identity,
        long_path, of_identity, open_read, runs, serve, span, tops, wait_in,
    };

    /// How often a read being served tells Windows it is being worked on
    /// ([`keep_alive`]), well within the 60 s after which it calls it off.
    const ALIVE: Duration = Duration::from_secs(20);

    /// Floe as a sync provider.
    const PROVIDER_ID: GUID = GUID::from_u128(0x6f1c5d2e_8a43_4b7e_9c1d_2f0a7b3e5d81);

    /// The connected sync root.
    struct Cloud {
        root: PathBuf,
    }

    static CLOUD: OnceLock<Result<Cloud, String>> = OnceLock::new();
    /// The copies offered as placeholders.
    static PLACED: Mutex<Placements> = Mutex::new(Placements { list: Vec::new() });
    /// Held while placeholders are made or left ones removed.
    static MAKING: Mutex<()> = Mutex::new(());
    /// Reads being served.
    static ACTIVE: Mutex<Actives> = Mutex::new(Actives { list: Vec::new() });

    /// Takes a read out of [`ACTIVE`] when dropped.
    struct Serving(Arc<AtomicBool>);

    impl Drop for Serving {
        fn drop(&mut self) {
            lock(&ACTIVE).end(&self.0);
        }
    }

    static CALLBACKS: [CF_CALLBACK_REGISTRATION; 5] = [
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_FETCH_DATA,
            Callback: Some(on_fetch),
        },
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_CANCEL_FETCH_DATA,
            Callback: Some(on_cancel),
        },
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_NOTIFY_FILE_OPEN_COMPLETION,
            Callback: Some(on_open),
        },
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_NOTIFY_FILE_CLOSE_COMPLETION,
            Callback: Some(on_close),
        },
        CF_CALLBACK_REGISTRATION {
            Type: CF_CALLBACK_TYPE_NONE,
            Callback: None,
        },
    ];

    fn wide(p: &Path) -> Vec<u16> {
        wide_for(p, 0)
    }

    /// `p`, NUL-terminated, for a call that adds up to `more` units to it
    /// ([`long_path`]).
    fn wide_for(p: &Path, more: usize) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        let units: Vec<u16> = p.as_os_str().encode_wide().collect();
        let mut out = long_path(&units, more);
        out.push(0);
        out
    }

    /// The sync root Floe uses: `%LOCALAPPDATA%\floe\stream`.
    pub fn root() -> Option<PathBuf> {
        std::env::var_os("LOCALAPPDATA").map(|b| PathBuf::from(b).join("floe").join("stream"))
    }

    /// Registers `root` as a sync root and connects to it, unless a sync
    /// root is connected already; an error when it cannot be (then, or the
    /// first time).
    pub fn start_at(root: &Path) -> Result<(), String> {
        CLOUD.get_or_init(|| connect(root)).as_ref().map(|_| ())?;
        Ok(())
    }

    fn cloud() -> Result<&'static Cloud, String> {
        CLOUD
            .get_or_init(|| match root() {
                Some(r) => connect(&r),
                None => Err("LOCALAPPDATA is not set".into()),
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn connect(root: &Path) -> Result<Cloud, String> {
        let made = connect_now(root);
        match &made {
            Ok(_) => note(&format!(
                "copies are offered as placeholders in {}",
                root.display()
            )),
            Err(e) => note(&format!("no placeholders: {e}")),
        }
        made
    }

    fn connect_now(root: &Path) -> Result<Cloud, String> {
        fs::create_dir_all(root).map_err(|e| format!("making {}: {e}", root.display()))?;
        let path = wide(root);
        let name: Vec<u16> = "Floe".encode_utf16().chain(Some(0)).collect();
        let version: Vec<u16> = env!("CARGO_PKG_VERSION")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let me = b"floe";
        let registration = CF_SYNC_REGISTRATION {
            StructSize: size_of::<CF_SYNC_REGISTRATION>() as u32,
            ProviderName: name.as_ptr(),
            ProviderVersion: version.as_ptr(),
            SyncRootIdentity: me.as_ptr() as *const c_void,
            SyncRootIdentityLength: me.len() as u32,
            FileIdentity: null(),
            FileIdentityLength: 0,
            ProviderId: PROVIDER_ID,
        };
        let policies = CF_SYNC_POLICIES {
            StructSize: size_of::<CF_SYNC_POLICIES>() as u32,
            Hydration: CF_HYDRATION_POLICY {
                Primary: CF_HYDRATION_POLICY_PROGRESSIVE,
                Modifier: CF_HYDRATION_POLICY_MODIFIER_NONE,
            },
            Population: CF_POPULATION_POLICY {
                Primary: CF_POPULATION_POLICY_ALWAYS_FULL,
                Modifier: CF_POPULATION_POLICY_MODIFIER_NONE,
            },
            InSync: CF_INSYNC_POLICY_NONE,
            HardLink: CF_HARDLINK_POLICY_NONE,
            PlaceholderManagement: CF_PLACEHOLDER_MANAGEMENT_POLICY_DEFAULT,
        };
        // SAFETY: NUL-terminated strings and structs alive for the call.
        let hr = unsafe {
            CfRegisterSyncRoot(
                path.as_ptr(),
                &registration,
                &policies,
                CF_REGISTER_FLAG_UPDATE
                    | CF_REGISTER_FLAG_DISABLE_ON_DEMAND_POPULATION_ON_ROOT
                    | CF_REGISTER_FLAG_MARK_IN_SYNC_ON_ROOT,
            )
        };
        if hr < 0 {
            return Err(format!(
                "registering {} as a sync root failed: {hr:#010x}",
                root.display()
            ));
        }
        let mut key = 0i64;
        // SAFETY: the table is static and ends with CF_CALLBACK_TYPE_NONE.
        let hr = unsafe {
            CfConnectSyncRoot(
                path.as_ptr(),
                CALLBACKS.as_ptr(),
                null(),
                CF_CONNECT_FLAG_NONE,
                &mut key,
            )
        };
        if hr < 0 {
            return Err(format!(
                "connecting to the sync root {} failed: {hr:#010x}",
                root.display()
            ));
        }
        {
            let _making = lock(&MAKING);
            remove_children(root);
        }
        Ok(Cloud {
            root: root.to_path_buf(),
        })
    }

    /// Removes the placeholder folders of an earlier run from the sync
    /// root Floe uses, if it is there and nothing here connected to it
    /// yet. For the start of the program, on a thread of its own.
    pub fn clean_left() {
        if CLOUD.get().is_some() {
            return;
        }
        let Some(root) = root() else {
            return;
        };
        let _making = lock(&MAKING);
        if CLOUD.get().is_none() && root.is_dir() {
            remove_children(&root);
        }
    }

    fn remove_children(root: &Path) {
        let Ok(dir) = fs::read_dir(root) else {
            return;
        };
        for e in dir.flatten() {
            if let Err(err) = remove_tree(&e.path()) {
                note(&format!("removing {}: {err}", e.path().display()));
            }
        }
    }

    /// Removes `p` and everything in it, files first, each by itself (a
    /// placeholder folder is a reparse point a whole-tree removal may not
    /// go into).
    fn remove_tree(p: &Path) -> io::Result<()> {
        let meta = match fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if !meta.is_dir() {
            return match fs::remove_file(p) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        let mut first = None;
        for e in fs::read_dir(p)?.flatten() {
            if let Err(err) = remove_tree(&e.path()) {
                first.get_or_insert(err);
            }
        }
        match fs::remove_dir(p) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(first.unwrap_or(e)),
            _ => first.map_or(Ok(()), Err),
        }
    }

    /// Unregisters the sync root Floe uses and removes it, for uninstalling.
    pub fn remove() -> Result<(), String> {
        match root() {
            Some(r) => remove_at(&r),
            None => Ok(()),
        }
    }

    /// Unregisters the sync root `root` and removes it with everything in
    /// it; nothing when it is not there.
    pub fn remove_at(root: &Path) -> Result<(), String> {
        if !root.exists() {
            return Ok(());
        }
        let path = wide(root);
        // SAFETY: a NUL-terminated path.
        let hr = unsafe { CfUnregisterSyncRoot(path.as_ptr()) };
        let removed = remove_tree(root).map_err(|e| format!("removing {}: {e}", root.display()));
        if hr < 0 {
            return Err(format!(
                "unregistering the sync root {} failed: {hr:#010x}",
                root.display()
            ));
        }
        removed
    }

    /// Copy `id` offered as placeholders while this lives (with
    /// [`GRACE`] and while they are open after).
    pub struct Placed {
        id: u64,
        paths: Vec<PathBuf>,
    }

    impl Placed {
        /// The placeholders of the copy's top-level items.
        pub fn paths(&self) -> &[PathBuf] {
            &self.paths
        }
    }

    impl Drop for Placed {
        fn drop(&mut self) {
            let unowned = lock(&PLACED).disown(self.id, Instant::now());
            if unowned {
                sweep_later(self.id);
            }
        }
    }

    /// The drop that offered copy `id` was taken by nothing: its
    /// placeholders go as soon as nothing offers them
    /// ([`Placements::unwanted`]).
    pub fn unwanted(id: u64) {
        lock(&PLACED).unwanted(id);
    }

    /// Removes the placeholders of copy `id`, which nothing offers now,
    /// once nothing happened to them for [`GRACE`] (at once when no drop
    /// of it was taken) and none is open. Looks again every [`GRACE`]
    /// until then, or until it is offered again.
    fn sweep_later(id: u64) {
        let _ = thread::Builder::new()
            .name("cloud-rm".into())
            .spawn(move || {
                let Ok(cloud) = cloud() else {
                    return;
                };
                let dir = copy_dir(&cloud.root, id);
                let mut wait = lock(&PLACED).wait(id);
                loop {
                    thread::sleep(wait);
                    wait = GRACE;
                    let reading = lock(&ACTIVE).reading(id);
                    let what = lock(&PLACED).sweep(id, Instant::now());
                    let go = match what {
                        Sweep::Done => return,
                        Sweep::Wait => false,
                        Sweep::Remove => true,
                        // A program ended by force is never told closed:
                        // none is open when each can be had alone.
                        Sweep::IfClosed => !reading && all_closed(&dir),
                    };
                    if !go {
                        continue;
                    }
                    let _making = lock(&MAKING);
                    let gone = lock(&PLACED).expire(id);
                    if let Some(feed) = gone {
                        if let Err(e) = remove_tree(&dir) {
                            note(&format!("removing {}: {e}", dir.display()));
                        }
                        drop(feed);
                    }
                    return;
                }
            });
    }

    /// Whether no file in `dir` is open: each can be opened with no
    /// sharing (for deleting, which reads nothing).
    fn all_closed(dir: &Path) -> bool {
        use std::os::windows::fs::OpenOptionsExt;
        const DELETE: u32 = 0x0001_0000;
        let Ok(list) = fs::read_dir(dir) else {
            return true;
        };
        for e in list.flatten() {
            let p = e.path();
            let closed = if e.file_type().is_ok_and(|t| t.is_dir()) {
                all_closed(&p)
            } else {
                fs::OpenOptions::new()
                    .access_mode(DELETE)
                    .share_mode(0)
                    .open(&p)
                    .is_ok()
            };
            if !closed {
                return false;
            }
        }
        true
    }

    /// Offers the files of `feed` as placeholders: connects to the sync
    /// root the first time, and makes them unless they are there already.
    /// An error when they cannot be.
    pub fn place(feed: &Arc<Feed>) -> Result<Placed, String> {
        let cloud = cloud()?;
        let id = feed.id();
        let _making = lock(&MAKING);
        let new = lock(&PLACED).own(feed, Instant::now());
        if new && let Err(e) = make(&cloud.root, id, feed.entries()) {
            let gone = lock(&PLACED).forget(id);
            let _ = remove_tree(&copy_dir(&cloud.root, id));
            drop(gone);
            return Err(e);
        }
        Ok(Placed {
            id,
            paths: tops(&cloud.root, id, feed.entries()),
        })
    }

    /// Now, as a `FILETIME`.
    fn now() -> i64 {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        (since.as_nanos() / 100) as i64 + 116_444_736_000_000_000
    }

    /// Makes the placeholders of `entries`, copy `id`, in its folder.
    fn make(root: &Path, id: u64, entries: &[super::Entry]) -> Result<(), String> {
        let dir = copy_dir(root, id);
        remove_tree(&dir).map_err(|e| format!("removing {}: {e}", dir.display()))?;
        fs::create_dir(&dir).map_err(|e| format!("making {}: {e}", dir.display()))?;
        let time = now();
        for (parent, run) in runs(entries) {
            let mut base = dir.clone();
            if !parent.is_empty() {
                base.extend(parent.split('/'));
            }
            let names: Vec<Vec<u16>> = run
                .iter()
                .map(|&i| {
                    let e = &entries[i];
                    let name = e.name.rsplit('/').next().unwrap_or(&e.name);
                    name.encode_utf16().chain(Some(0)).collect()
                })
                .collect();
            let ids: Vec<[u8; 16]> = run.iter().map(|&i| identity(id, i)).collect();
            let mut infos: Vec<CF_PLACEHOLDER_CREATE_INFO> = run
                .iter()
                .enumerate()
                .map(|(k, &i)| {
                    let e = &entries[i];
                    // SAFETY: plain data; zero is a valid value of every field.
                    let mut info: CF_PLACEHOLDER_CREATE_INFO = unsafe { zeroed() };
                    info.RelativeFileName = names[k].as_ptr();
                    info.FsMetadata = CF_FS_METADATA {
                        BasicInfo: FILE_BASIC_INFO {
                            CreationTime: time,
                            LastAccessTime: time,
                            LastWriteTime: meta::filetime(&e.meta).unwrap_or(time),
                            ChangeTime: time,
                            FileAttributes: if e.dir {
                                FILE_ATTRIBUTE_DIRECTORY
                            } else {
                                FILE_ATTRIBUTE_NORMAL
                            },
                        },
                        FileSize: if e.dir { 0 } else { e.size as i64 },
                    };
                    info.FileIdentity = ids[k].as_ptr() as *const c_void;
                    info.FileIdentityLength = ids[k].len() as u32;
                    info.Flags = if e.dir {
                        CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC
                            | CF_PLACEHOLDER_CREATE_FLAG_DISABLE_ON_DEMAND_POPULATION
                    } else {
                        CF_PLACEHOLDER_CREATE_FLAG_MARK_IN_SYNC
                    };
                    info
                })
                .collect();
            let longest = names.iter().map(Vec::len).max().unwrap_or(0);
            let base_w = wide_for(&base, longest);
            let mut done = 0u32;
            // SAFETY: the names and identities outlive the call; `infos`
            // holds `run.len()` entries.
            let hr = unsafe {
                CfCreatePlaceholders(
                    base_w.as_ptr(),
                    infos.as_mut_ptr(),
                    infos.len() as u32,
                    CF_CREATE_FLAG_STOP_ON_ERROR,
                    &mut done,
                )
            };
            let failed = infos.iter().find(|i| i.Result < 0).map(|i| i.Result);
            if hr < 0 || failed.is_some() {
                return Err(format!(
                    "making placeholders in {} failed: {:#010x}",
                    base.display(),
                    failed.unwrap_or(hr)
                ));
            }
        }
        // Making what is in a folder changed it.
        for e in entries.iter().rev().filter(|e| e.dir) {
            let mut path = dir.clone();
            path.extend(e.name.split('/'));
            let _ = meta::open(&path).and_then(|f| meta::give_time(&f, &e.meta));
        }
        Ok(())
    }

    /// A read Windows asks for, as the callback had it.
    #[derive(Clone, Copy)]
    struct Ask {
        key: i64,
        transfer: i64,
        request: i64,
        file: Option<(u64, usize)>,
        offset: u64,
        len: u64,
        size: u64,
    }

    /// The copy and entry of the placeholder a callback is about.
    ///
    /// # Safety
    ///
    /// `info` as Windows passes it to a callback.
    unsafe fn file_of(info: &CF_CALLBACK_INFO) -> Option<(u64, usize)> {
        if info.FileIdentity.is_null() {
            return None;
        }
        // SAFETY: Windows passes the identity with its length.
        let b = unsafe {
            std::slice::from_raw_parts(
                info.FileIdentity as *const u8,
                info.FileIdentityLength as usize,
            )
        };
        of_identity(b)
    }

    /// Hands `len` bytes at `buf` over for `offset` of the file `ask` is
    /// about, or (with a failure `status`) tells Windows that the read of
    /// `offset..offset + len` failed.
    fn transfer(ask: &Ask, status: NTSTATUS, buf: *const c_void, offset: u64, len: u64) -> i32 {
        let info = CF_OPERATION_INFO {
            StructSize: size_of::<CF_OPERATION_INFO>() as u32,
            Type: CF_OPERATION_TYPE_TRANSFER_DATA,
            ConnectionKey: ask.key,
            TransferKey: ask.transfer,
            CorrelationVector: null(),
            SyncStatus: null(),
            RequestKey: ask.request,
        };
        // SAFETY: plain data; zero is a valid value of every field.
        let mut params: CF_OPERATION_PARAMETERS = unsafe { zeroed() };
        params.ParamSize = (offset_of!(CF_OPERATION_PARAMETERS, Anonymous)
            + size_of::<CF_OPERATION_PARAMETERS_0_0>()) as u32;
        params.Anonymous.TransferData = CF_OPERATION_PARAMETERS_0_0 {
            Flags: CF_OPERATION_TRANSFER_DATA_FLAG_NONE,
            CompletionStatus: status,
            Buffer: buf,
            Offset: offset as i64,
            Length: len as i64,
        };
        // SAFETY: both structs are alive for the call; `buf` holds `len`
        // bytes when given.
        unsafe { CfExecute(&info, &mut params) }
    }

    unsafe extern "system" fn on_fetch(
        info: *const CF_CALLBACK_INFO,
        params: *const CF_CALLBACK_PARAMETERS,
    ) {
        // SAFETY: as Windows passes them to a FETCH_DATA callback.
        let ask = unsafe {
            let (info, p) = (&*info, (*params).Anonymous.FetchData);
            Ask {
                key: info.ConnectionKey,
                transfer: info.TransferKey,
                request: info.RequestKey,
                file: file_of(info),
                offset: p.RequiredFileOffset.max(0) as u64,
                len: p.RequiredLength.max(0) as u64,
                size: info.FileSize.max(0) as u64,
            }
        };
        let (start, end) = span(ask.offset, ask.len, ask.size);
        let id = ask.file.map_or(0, |(id, _)| id);
        let stop = lock(&ACTIVE).begin(id, ask.transfer, start, end);
        let serving = Serving(stop);
        let spawned = thread::Builder::new()
            .name("cloud-fetch".into())
            .spawn(move || fetch(ask, serving));
        if let Err(e) = spawned {
            note(&format!("serving a placeholder read: {e}"));
            transfer(
                &ask,
                STATUS_CLOUD_FILE_UNSUCCESSFUL,
                null(),
                start,
                end - start,
            );
        }
    }

    /// Serves the read `ask` from the copy's feed as its bytes come, until
    /// `serving` is told to stop, telling Windows every [`ALIVE`] meanwhile
    /// that it is being worked on ([`keep_alive`]).
    fn fetch(ask: Ask, serving: Serving) {
        let sent = AtomicU64::new(0);
        let done = AtomicBool::new(false);
        thread::scope(|s| {
            let alive = thread::Builder::new()
                .name("cloud-alive".into())
                .spawn_scoped(s, || keep_alive(&ask, &sent, &done));
            if let Err(e) = &alive {
                note(&format!("keeping a placeholder read alive: {e}"));
            }
            fetch_now(ask, serving, &sent);
            done.store(true, Ordering::SeqCst);
            if let Ok(a) = alive {
                a.thread().unpark();
            }
        });
    }

    /// Tells Windows every [`ALIVE`] how far the read `ask` got (`sent`
    /// bytes handed over), until `done`: it calls a read off after 60 s
    /// with nothing handed over, as a read of a file still coming slowly
    /// may be.
    fn keep_alive(ask: &Ask, sent: &AtomicU64, done: &AtomicBool) {
        loop {
            let since = Instant::now();
            while since.elapsed() < ALIVE {
                if done.load(Ordering::SeqCst) {
                    return;
                }
                thread::park_timeout(ALIVE.saturating_sub(since.elapsed()));
            }
            if done.load(Ordering::SeqCst) {
                return;
            }
            // SAFETY: the keys Windows gave with the request; plain values.
            unsafe {
                CfReportProviderProgress(
                    ask.key,
                    ask.transfer,
                    ask.size as i64,
                    sent.load(Ordering::SeqCst) as i64,
                );
            }
        }
    }

    /// Serves the read `ask` from the copy's feed as its bytes come, until
    /// `serving` is told to stop; `sent` follows the bytes handed over.
    fn fetch_now(ask: Ask, serving: Serving, sent: &AtomicU64) {
        let (start, end) = span(ask.offset, ask.len, ask.size);
        let fail = |at: u64, why: &str| {
            note(&format!("placeholder read of {}..{end} failed: {why}", at));
            transfer(&ask, STATUS_CLOUD_FILE_UNSUCCESSFUL, null(), at, end - at);
        };
        let found = ask.file.and_then(|(id, index)| {
            lock(&PLACED)
                .fetched(id, index, Instant::now())
                .map(|(f, fresh)| (f, index, fresh))
        });
        let Some((feed, index, fresh)) = found else {
            fail(start, "not a copy offered now");
            return;
        };
        if !feed.reading() {
            note(&format!(
                "copy {:016x}: a program reads its placeholders",
                feed.id()
            ));
        }
        if open_read(ask.offset, ask.len, ask.size, fresh) {
            match wait_in(&feed, index, OPEN_WAIT, &serving.0) {
                Waited::In => {}
                Waited::Failed(why) => return fail(start, &why),
                Waited::Late => {
                    return fail(
                        start,
                        &format!(
                            "asked for whole as a file of copy {:016x} was opened, not in after {} s",
                            feed.id(),
                            OPEN_WAIT.as_secs()
                        ),
                    );
                }
                Waited::Stopped => {
                    return note(&format!(
                        "placeholder read of {start}..{end} of copy {:016x} ended: called off by Windows",
                        feed.id()
                    ));
                }
            }
        }
        let mut reader = match feed.reader(index) {
            Ok(r) => r,
            Err(e) => return fail(start, &e.to_string()),
        };
        if let Err(e) = reader.seek(SeekFrom::Start(start)) {
            return fail(start, &e.to_string());
        }
        let served = serve(&mut reader, start, end, &serving.0, &mut |offset, bytes| {
            let hr = transfer(
                &ask,
                STATUS_SUCCESS,
                bytes.as_ptr() as *const c_void,
                offset,
                bytes.len() as u64,
            );
            if hr < 0 {
                return Err(format!("handing bytes over failed: {hr:#010x}"));
            }
            sent.store(offset + bytes.len() as u64, Ordering::SeqCst);
            Ok(())
        });
        drop(serving);
        match served {
            Ok(()) if end == ask.size => lock(&PLACED).served(feed.id(), index),
            Ok(()) => {}
            Err((at, Stop::Failed(why))) => fail(at, &why),
            Err((at, Stop::Gone(why))) => note(&format!(
                "placeholder read of {at}..{end} of copy {:016x} ended: {why}",
                feed.id()
            )),
        }
    }

    unsafe extern "system" fn on_cancel(
        info: *const CF_CALLBACK_INFO,
        params: *const CF_CALLBACK_PARAMETERS,
    ) {
        // SAFETY: as Windows passes them to a CANCEL_FETCH_DATA callback.
        let (transfer, file, flags, from, len) = unsafe {
            let (info, c) = (&*info, (*params).Anonymous.Cancel);
            let r = c.Anonymous.FetchData;
            (
                info.TransferKey,
                file_of(info),
                c.Flags,
                r.FileOffset.max(0) as u64,
                r.Length.max(0) as u64,
            )
        };
        let to = from.saturating_add(len);
        lock(&ACTIVE).cancel(transfer, from, to);
        let timeout = flags & CF_CALLBACK_CANCEL_FLAG_IO_TIMEOUT != 0;
        if let Some((id, _)) = file {
            note(&format!(
                "copy {id:016x}: Windows called off a placeholder read of {from}..{to}{}",
                if timeout { " (timed out)" } else { "" }
            ));
        }
    }

    unsafe extern "system" fn on_open(
        info: *const CF_CALLBACK_INFO,
        _params: *const CF_CALLBACK_PARAMETERS,
    ) {
        // SAFETY: as Windows passes it.
        if let Some((id, index)) = unsafe { file_of(&*info) } {
            let begins = {
                let mut p = lock(&PLACED);
                p.opened(id, index, Instant::now());
                p.reads_on(id, index)
            };
            if begins {
                let spawned = thread::Builder::new()
                    .name("cloud-give".into())
                    .spawn(move || give_ahead(id));
                if spawned.is_err() {
                    lock(&PLACED).rests(id);
                }
            }
        }
    }

    /// Gives the files of copy `id` that are next ([`Placements::next_to_give`]).
    fn give_ahead(id: u64) {
        let Ok(cloud) = cloud() else {
            return;
        };
        let dir = copy_dir(&cloud.root, id);
        // One thread at a time gives files of a copy.
        let link = dir.with_extension("link");
        loop {
            let next = lock(&PLACED).next_to_give(id);
            let Some((feed, index)) = next else {
                return;
            };
            if !feed.file_done(index) {
                return lock(&PLACED).rests(id);
            }
            let e = &feed.entries()[index];
            let mut to = dir.clone();
            to.extend(e.name.split('/'));
            // The received file itself, by way of another name. A program
            // that has the placeholder open reads on from that one.
            if let Err(e) = fs::hard_link(feed.path(e), &link) {
                note(&format!("copy {id:016x}: all stay placeholders: {e}"));
                return lock(&PLACED).cannot_give(id);
            }
            let given = fs::rename(&link, &to);
            let mut p = lock(&PLACED);
            p.gave(id, index, given.is_ok());
            if let Err(e) = given {
                let first = p.first_not_given(id);
                drop(p);
                let _ = fs::remove_file(&link);
                if first {
                    note(&format!("{} stays a placeholder: {e}", to.display()));
                }
            }
        }
    }

    unsafe extern "system" fn on_close(
        info: *const CF_CALLBACK_INFO,
        _params: *const CF_CALLBACK_PARAMETERS,
    ) {
        // SAFETY: as Windows passes it.
        let Some((id, _)) = (unsafe { file_of(&*info) }) else {
            return;
        };
        let none_open = lock(&PLACED).closed(id, Instant::now());
        if none_open {
            confirm_later(id);
        }
    }

    /// After [`CONFIRM`] with nothing of copy `id` open: gives it up if
    /// the program reading it stopped in the middle ([`Placements::gave_up`]),
    /// and empties the placeholders read to their end
    /// ([`Placements::to_empty`]), so that a copy kept on the clipboard does
    /// not hold its bytes twice.
    fn confirm_later(id: u64) {
        let _ = thread::Builder::new()
            .name("cloud-confirm".into())
            .spawn(move || {
                thread::sleep(CONFIRM);
                let now = Instant::now();
                let (gave_up, empty) = {
                    let mut p = lock(&PLACED);
                    (p.gave_up(id, now), p.to_empty(id, now))
                };
                if let Some(feed) = gave_up {
                    note(&format!(
                        "copy {id:016x}: the program reading its placeholders stopped in the middle"
                    ));
                    feed.give_up();
                }
                let Ok(cloud) = cloud() else {
                    return;
                };
                let dir = copy_dir(&cloud.root, id);
                for name in empty {
                    let mut p = dir.clone();
                    p.extend(name.split('/'));
                    if let Err(e) = dehydrate(&p) {
                        note(&format!("emptying {}: {e}", p.display()));
                    }
                }
            });
    }

    /// Lets the bytes of the placeholder `p` go, leaving its name and size.
    fn dehydrate(p: &Path) -> Result<(), String> {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        const FILE_WRITE_DATA: u32 = 0x0002;
        const FILE_SHARE_ALL: u32 = 0x7;
        let f = fs::OpenOptions::new()
            .access_mode(FILE_WRITE_DATA)
            .share_mode(FILE_SHARE_ALL)
            .open(p)
            .map_err(|e| e.to_string())?;
        // SAFETY: a handle alive for the call; no OVERLAPPED, so it waits.
        let hr = unsafe {
            CfDehydratePlaceholder(
                f.as_raw_handle() as HANDLE,
                0,
                -1,
                CF_DEHYDRATE_FLAG_NONE,
                null_mut(),
            )
        };
        if hr < 0 {
            return Err(format!("CfDehydratePlaceholder failed: {hr:#010x}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::stream::tests::{TempDir, file, folder};
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::thread;
    use std::time::Instant;

    #[test]
    fn a_request_is_served_in_whole_pages_but_for_the_end_of_the_file() {
        assert_eq!(span(0, 1, 10_000), (0, 4096));
        assert_eq!(span(5000, 100, 10_000), (4096, 8192));
        assert_eq!(span(8192, 4096, 10_000), (8192, 10_000), "the end as it is");
        assert_eq!(span(4096, 1 << 20, 10_000), (4096, 10_000));
        assert_eq!(span(0, 0, 0), (0, 0));
        assert_eq!(span(20_000, 10, 10_000), (10_000, 10_000), "past the end");

        assert_eq!(ready(0, 4095, 10_000), 0, "less than a page waits");
        assert_eq!(ready(0, 9000, 10_000), 8192);
        assert_eq!(ready(8192, 1808, 10_000), 1808, "the end goes as it is");
        assert_eq!(ready(4096, 4096, 8192), 4096);
    }

    /// Gives what it holds `piece` bytes at a time.
    struct Pieces<'a> {
        data: &'a [u8],
        piece: usize,
    }

    impl Read for Pieces<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.piece.min(buf.len()).min(self.data.len());
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn bytes_go_as_they_come_in_pages_to_the_end() {
        let body = data(3 * CHUNK + 1234);
        let (start, end) = span(0, body.len() as u64, body.len() as u64);
        let mut r = Pieces {
            data: &body,
            piece: 1000,
        };
        let mut got: Vec<(u64, usize)> = Vec::new();
        let mut copy = Vec::new();
        serve(&mut r, start, end, &AtomicBool::new(false), &mut |at, b| {
            got.push((at, b.len()));
            copy.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        assert!(copy == body, "every byte, in order");
        let (last, pieces) = got.split_last().unwrap();
        for (at, len) in pieces {
            assert_eq!(at % PAGE, 0, "at {at}");
            assert_eq!(*len as u64 % PAGE, 0, "{len} at {at}");
        }
        assert_eq!(last.0 + last.1 as u64, body.len() as u64);
        assert!(got.len() > 3, "as they came, not all at once");

        // From the middle, the read ending short of the file.
        let mut r = Pieces {
            data: &body[4096..],
            piece: 777,
        };
        let mut sent = 0u64;
        serve(
            &mut r,
            4096,
            3 * 4096,
            &AtomicBool::new(false),
            &mut |at, b| {
                assert_eq!(at, 4096 + sent);
                assert!(b == &body[at as usize..at as usize + b.len()]);
                sent += b.len() as u64;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(sent, 2 * 4096);
    }

    #[test]
    fn a_file_short_of_its_size_or_a_stop_ends_the_serving() {
        let body = data(10_000);
        let mut r = Pieces {
            data: &body[..9000],
            piece: 3000,
        };
        let e = serve(&mut r, 0, 10_000, &AtomicBool::new(false), &mut |_, _| {
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(e, (8192, Stop::Failed(_))), "{e:?}");

        let mut r = Pieces {
            data: &body,
            piece: 5000,
        };
        let e = serve(&mut r, 0, 10_000, &AtomicBool::new(false), &mut |_, _| {
            Err("gone".into())
        })
        .unwrap_err();
        assert_eq!(e, (0, Stop::Gone("gone".into())));

        let mut r = Pieces {
            data: &body,
            piece: 5000,
        };
        let e = serve(
            &mut r,
            0,
            10_000,
            &AtomicBool::new(true),
            &mut |_, _| Ok(()),
        )
        .unwrap_err();
        assert!(matches!(e, (0, Stop::Gone(_))));
    }

    #[test]
    fn a_file_goes_to_its_end_as_it_comes_and_fails_when_the_copy_does() {
        for ok in [true, false] {
            let t = TempDir::new("cloud-end");
            let dir = t.0.join("000000000000002a");
            fs::create_dir_all(&dir).unwrap();
            let body = data(300_100);
            let feed = Feed::new(
                42,
                dir.clone(),
                Arc::from(vec![file("a.bin", body.len() as u64)]),
            );
            let writer = {
                let (feed, path, body) = (feed.clone(), dir.join("a.bin"), body.clone());
                thread::spawn(move || {
                    let mut f = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .unwrap();
                    let pieces: Vec<&[u8]> = body.chunks(30_000).collect();
                    // Failing, the copy ends before its last piece.
                    let upto = if ok { pieces.len() } else { pieces.len() - 1 };
                    for piece in &pieces[..upto] {
                        f.write_all(piece).unwrap();
                        feed.progress();
                        thread::sleep(Duration::from_millis(20));
                    }
                    if !ok {
                        feed.fail("the connection ended");
                    }
                })
            };
            let mut r = feed.reader(0).unwrap();
            let size = body.len() as u64;
            let (start, end) = span(0, size, size);
            let mut got = Vec::new();
            let served = serve(&mut r, start, end, &AtomicBool::new(false), &mut |at, b| {
                assert_eq!(at, got.len() as u64);
                got.extend_from_slice(b);
                Ok(())
            });
            writer.join().unwrap();
            if ok {
                served.unwrap();
                assert!(got == body, "all of it");
                assert_eq!(feed.state(), State::Coming, "before the copy is checked");
            } else {
                let (at, why) = served.unwrap_err();
                assert_eq!(why, Stop::Failed("the connection ended".into()));
                assert!(at < size, "the end never went: {at}");
                assert_eq!(at % PAGE, 0);
            }
        }
    }

    /// Never gives a byte: reading it is a mistake.
    struct Never;

    impl Read for Never {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("read after the read was called off");
        }
    }

    #[test]
    fn a_read_called_off_as_soon_as_windows_asks_for_it_ends_at_once() {
        let mut a = Actives::default();
        let first = a.begin(7, 100, 0, 8192);
        let other = a.begin(7, 200, 0, 8192);
        let later = a.begin(8, 100, 8192, 16_384);
        assert!(a.reading(7) && a.reading(8) && !a.reading(9));

        // Called off before the thread serving it even looked.
        a.cancel(100, 4096, 4096 + 10);
        assert!(first.load(Ordering::SeqCst));
        assert!(!other.load(Ordering::SeqCst), "another transfer");
        assert!(!later.load(Ordering::SeqCst), "after the range called off");
        let e = serve(&mut Never, 0, 8192, &first, &mut |_, _| Ok(())).unwrap_err();
        assert!(matches!(e, (0, Stop::Gone(_))), "{e:?}");

        a.end(&first);
        assert!(a.reading(7), "the other read of it goes on");
        a.cancel(100, 0, 1 << 20);
        assert!(later.load(Ordering::SeqCst));
        assert!(!other.load(Ordering::SeqCst));
        a.end(&other);
        a.end(&later);
        assert!(!a.reading(7) && !a.reading(8));
        assert!(a.list.is_empty());
    }

    #[test]
    fn long_paths_get_the_prefix_that_lifts_the_limit() {
        let w = |s: &str| -> Vec<u16> { s.encode_utf16().collect() };
        let s = |u: Vec<u16>| String::from_utf16(&u).unwrap();
        let deep = format!(r"C:\Users\a\{}", "x".repeat(LONG));
        assert_eq!(s(long_path(&w(r"C:\a\b"), 10)), r"C:\a\b", "short");
        assert_eq!(s(long_path(&w(&deep), 0)), format!(r"\\?\{deep}"));
        let near = format!(r"C:\{}", "x".repeat(LONG - 10));
        assert_eq!(s(long_path(&w(&near), 0)), near, "fits");
        assert_eq!(
            s(long_path(&w(&near), 10)),
            format!(r"\\?\{near}"),
            "with the name to come it does not"
        );
        let unc = format!(r"\\server\share\{}", "y".repeat(LONG));
        assert_eq!(
            s(long_path(&w(&unc), 0)),
            format!(r"\\?\UNC\server\share\{}", "y".repeat(LONG))
        );
        let mixed = format!("C:/a/{}", "z".repeat(LONG));
        assert_eq!(
            s(long_path(&w(&mixed), 0)),
            format!(r"\\?\C:\a\{}", "z".repeat(LONG)),
            "no slashes under the prefix"
        );
        let already = format!(r"\\?\C:\{}", "q".repeat(LONG));
        assert_eq!(s(long_path(&w(&already), 0)), already);
        let relative = "r".repeat(LONG);
        assert_eq!(s(long_path(&w(&relative), 0)), relative);
    }

    #[test]
    fn a_placeholder_knows_its_copy_and_entry_and_where_it_is() {
        let b = identity(0x0123_4567_89ab_cdef, 7);
        assert_eq!(of_identity(&b), Some((0x0123_4567_89ab_cdef, 7)));
        assert_eq!(of_identity(&b[..15]), None);
        assert_eq!(of_identity(b"floe"), None);

        let root = Path::new("stream");
        let entries = vec![
            folder("d"),
            file("d/a", 1),
            folder("d/sub"),
            file("d/sub/b", 2),
            file("d/c", 3),
            file("top", 4),
        ];
        assert_eq!(
            tops(root, 42, &entries),
            [
                root.join("000000000000002a").join("d"),
                root.join("000000000000002a").join("top")
            ]
        );
        let r = runs(&entries);
        assert_eq!(
            r,
            [
                ("".to_string(), vec![0]),
                ("d".to_string(), vec![1, 2]),
                ("d/sub".to_string(), vec![3]),
                ("d".to_string(), vec![4]),
                ("".to_string(), vec![5]),
            ]
        );
    }

    fn feed(t: &TempDir, id: u64) -> Arc<Feed> {
        Feed::new(
            id,
            t.0.join(dir_name(id)),
            Arc::from(vec![file("a.bin", 4)]),
        )
    }

    #[test]
    fn placeholders_go_once_nothing_offers_them_for_a_while_and_none_is_open() {
        let t = TempDir::new("cloud-placed");
        let mut p = Placements::default();
        let f = feed(&t, 1);
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert!(p.own(&f, t0), "new");
        assert!(!p.own(&f, t0), "offered twice");
        assert!(!p.disown(1, t0), "still offered");
        p.opened(1, 0, at(1));
        assert!(p.disown(1, at(1)), "nothing offers it");
        assert_eq!(p.sweep(1, at(2)), Sweep::Wait, "lately let go of");
        assert_eq!(p.sweep(1, at(12)), Sweep::IfClosed, "told open");
        assert!(p.closed(1, at(13)));
        assert_eq!(p.sweep(1, at(14)), Sweep::Wait, "lately closed");
        assert_eq!(p.sweep(1, at(23)), Sweep::Remove);
        assert!(p.expire(1).is_some());
        assert_eq!(p.sweep(1, at(24)), Sweep::Done, "gone");
        assert!(p.fetched(1, 0, at(24)).is_none());

        // Offered again before it went: kept.
        let g = feed(&t, 2);
        p.own(&g, t0);
        assert!(p.disown(2, t0));
        p.own(&g, at(5));
        assert_eq!(p.sweep(2, at(20)), Sweep::Done);
        assert!(p.expire(2).is_none(), "offered");
        assert!(p.forget(2).is_some());
        assert!(p.forget(2).is_none());
    }

    #[test]
    fn placeholders_of_a_drop_nothing_took_go_at_once() {
        let t = TempDir::new("cloud-unwanted");
        let mut p = Placements::default();
        let f = feed(&t, 1);
        let t0 = Instant::now();
        p.own(&f, t0);
        assert_eq!(p.wait(1), GRACE);
        p.unwanted(1);
        assert!(p.disown(1, t0));
        assert_eq!(p.wait(1), Duration::ZERO);
        assert_eq!(p.sweep(1, t0), Sweep::Remove, "no grace");

        // Opened after all, or offered again: the grace again.
        let g = feed(&t, 2);
        p.own(&g, t0);
        p.unwanted(2);
        p.opened(2, 0, t0);
        p.closed(2, t0);
        assert!(p.disown(2, t0));
        assert_eq!(p.wait(2), GRACE);
        assert_eq!(p.sweep(2, t0), Sweep::Wait);
        let h = feed(&t, 3);
        p.own(&h, t0);
        p.unwanted(3);
        p.own(&h, t0);
        assert!(!p.disown(3, t0));
        assert!(p.disown(3, t0));
        assert_eq!(p.sweep(3, t0), Sweep::Wait);
        assert_eq!(p.wait(4), GRACE, "not here");
    }

    #[test]
    fn files_read_to_their_end_are_emptied_once_all_stays_closed() {
        let t = TempDir::new("cloud-empty");
        let mut p = Placements::default();
        let f = Feed::new(
            1,
            t.0.join(dir_name(1)),
            Arc::from(vec![folder("d"), file("d/a", 4), file("b", 4)]),
        );
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        p.own(&f, t0);
        p.opened(1, 0, t0);
        p.fetched(1, 1, t0);
        p.fetched(1, 2, t0);
        p.served(1, 1);
        assert!(p.to_empty(1, at(5000)).is_empty(), "open");
        assert!(p.closed(1, at(5000)));
        assert!(p.to_empty(1, at(6000)).is_empty(), "too soon");
        assert_eq!(p.to_empty(1, at(7000)), ["d/a"], "only the one read whole");
        assert!(p.to_empty(1, at(8000)).is_empty(), "once");
        // Read again: filled again, and emptied again after.
        p.opened(1, 0, at(9000));
        p.fetched(1, 1, at(9000));
        p.closed(1, at(9100));
        assert_eq!(p.to_empty(1, at(11_200)), ["d/a"]);
        assert!(p.to_empty(2, at(20_000)).is_empty(), "another copy");
    }

    /// The processor time this thread took so far: unlike the time that
    /// passed, not longer while other programs keep the processors busy.
    #[cfg(unix)]
    fn thread_time() -> Duration {
        use std::ffi::{c_int, c_long};
        #[repr(C)]
        struct Timespec {
            sec: c_long,
            nsec: c_long,
        }
        unsafe extern "C" {
            fn clock_gettime(clock: c_int, t: *mut Timespec) -> c_int;
        }
        #[cfg(target_os = "macos")]
        const CLOCK_THREAD_CPUTIME_ID: c_int = 16;
        #[cfg(not(target_os = "macos"))]
        const CLOCK_THREAD_CPUTIME_ID: c_int = 3;
        let mut t = Timespec { sec: 0, nsec: 0 };
        // SAFETY: `t` is writable for the call.
        assert_eq!(unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut t) }, 0);
        Duration::new(t.sec as u64, t.nsec as u32)
    }

    #[cfg(windows)]
    fn thread_time() -> Duration {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThread() -> *mut c_void;
            fn GetThreadTimes(
                thread: *mut c_void,
                created: *mut u64,
                exited: *mut u64,
                kernel: *mut u64,
                user: *mut u64,
            ) -> i32;
        }
        let (mut created, mut exited, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
        // SAFETY: four writable FILETIMEs (two u32 each, as a u64) for the
        // call, about this thread.
        let ok = unsafe {
            GetThreadTimes(
                GetCurrentThread(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        };
        assert_ne!(ok, 0);
        Duration::from_nanos((kernel + user) * 100)
    }

    /// The files [`Placements::next_to_give`] says now, each given.
    fn give_all(p: &mut Placements, id: u64) -> Vec<usize> {
        let mut out = Vec::new();
        while let Some((_, i)) = p.next_to_give(id) {
            p.gave(id, i, true);
            out.push(i);
        }
        out
    }

    #[test]
    fn small_files_after_those_read_are_given_but_for_one_in_a_row() {
        let t = TempDir::new("cloud-ahead");
        let mut entries = vec![folder("d")];
        entries.extend((1..200).map(|i| file(&format!("d/f{i}"), 10)));
        entries[5] = file("d/big", OPEN_SMALL + 1);
        entries[7] = file("d/empty", 0);
        let f = Feed::new(1, t.0.join(dir_name(1)), Arc::from(entries));
        let mut p = Placements::default();
        let t0 = Instant::now();
        p.own(&f, t0);
        // Looking into one file is not reading file after file.
        p.opened(1, 1, t0);
        assert!(!p.reads_on(1, 1));
        p.fetched(1, 1, t0);
        p.served(1, 1);
        assert!(!p.reads_on(1, 1), "the same file again");
        assert!(!p.reads_on(2, 1), "another copy");
        // The next one is.
        p.fetched(1, 4, t0);
        assert!(p.reads_on(1, 2));
        assert!(!p.reads_on(1, 2), "a thread gives them already");
        let given = give_all(&mut p, 1);
        let mut want: Vec<usize> = (3..=2 + AHEAD).collect();
        want.retain(|i| ![4, 5, 7, 7 + LEFT_EVERY].contains(i));
        assert_eq!(given, want, "not one asked for, big, empty or left");
        // The one left is opened: those after it, and no other twice.
        assert!(p.reads_on(1, 7 + LEFT_EVERY));
        let next = give_all(&mut p, 1);
        assert_eq!(next[0], 3 + AHEAD);
        assert_eq!(next.last(), Some(&(6 + LEFT_EVERY + AHEAD)), "one left");
        // Not in yet, or open: another try at the next one opened.
        assert!(p.reads_on(1, 150));
        assert_eq!(p.next_to_give(1).unwrap().1, 151);
        p.rests(1);
        assert!(p.reads_on(1, 150));
        assert_eq!(p.next_to_give(1).unwrap().1, 151);
        p.gave(1, 151, false);
        assert_eq!(p.next_to_give(1).unwrap().1, 152);
        // Another file looked into further on: those between are given still.
        assert!(!p.reads_on(1, 180), "still at it");
        assert_eq!(p.next_to_give(1).unwrap().1, 181);
        p.reads_on(1, 151);
        assert_eq!(p.next_to_give(1).unwrap().1, 152);
        assert!(p.first_not_given(1) && !p.first_not_given(1));
        assert!(!p.first_not_given(2), "another copy");
        // To the end of the copy.
        assert_eq!(give_all(&mut p, 1).last(), Some(&199));
        assert!(p.reads_on(1, 199));
        assert!(give_all(&mut p, 1).is_empty());
        assert!(p.reads_on(1, 199));
        p.cannot_give(1);
        assert!(!p.reads_on(1, 199), "nor does another thread try");
    }

    #[test]
    fn few_bytes_are_given_before_one_is_left() {
        let t = TempDir::new("cloud-ahead-bytes");
        let entries: Vec<Entry> = (0..40)
            .map(|i| file(&format!("f{i}"), OPEN_SMALL))
            .collect();
        let f = Feed::new(1, t.0.join(dir_name(1)), Arc::from(entries));
        let mut p = Placements::default();
        p.own(&f, Instant::now());
        p.served(1, 0);
        assert!(p.reads_on(1, 1));
        let given = give_all(&mut p, 1);
        let row = (LEFT_BYTES / OPEN_SMALL) as usize;
        assert_eq!(given[..row], (2..2 + row).collect::<Vec<_>>());
        assert_eq!(given[row], 2 + row + 1, "one left between");
    }

    #[test]
    fn files_given_stay_longer_and_are_not_emptied() {
        let t = TempDir::new("cloud-given");
        let mut p = Placements::default();
        let f = Feed::new(
            1,
            t.0.join(dir_name(1)),
            Arc::from(vec![file("a", 4), file("b", 4), file("c", 4)]),
        );
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        p.own(&f, t0);
        p.opened(1, 0, t0);
        p.served(1, 0);
        p.served(1, 2);
        p.gave(1, 2, true);
        p.closed(1, t0);
        assert_eq!(p.to_empty(1, at(5)), ["a"], "not the received file");
        assert!(p.disown(1, t0));
        assert_eq!(p.sweep(1, at(GRACE_GIVEN.as_secs() - 1)), Sweep::Wait);
        // Windows does not tell of one open there.
        assert_eq!(p.sweep(1, at(GRACE_GIVEN.as_secs())), Sweep::IfClosed);
        assert!(p.expire(1).is_some());
    }

    #[test]
    fn a_copy_of_many_files_is_kept_track_of_without_slowing_down() {
        const N: usize = 100_000;
        let t = TempDir::new("cloud-many");
        let entries: Vec<Entry> = (0..N).map(|i| file(&format!("f{i}"), 1)).collect();
        let f = Feed::new(1, t.0.join(dir_name(1)), Arc::from(entries));
        let mut p = Placements::default();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let started = thread_time();
        p.own(&f, t0);
        p.opened(1, 0, t0);
        for i in (0..N).rev() {
            p.fetched(1, i, t0);
            p.fetched(1, i, t0);
            p.served(1, i);
        }
        p.closed(1, at(10));
        assert!(p.gave_up(1, at(5000)).is_none(), "all read to their end");
        let empty = p.to_empty(1, at(5000));
        assert_eq!(empty.len(), N);
        assert_eq!(empty[0], "f0");
        assert_eq!(empty[N - 1], format!("f{}", N - 1), "in order");
        assert!(p.to_empty(1, at(6000)).is_empty());
        let took = thread_time() - started;
        assert!(took < Duration::from_secs(5), "took {took:?}");
    }

    #[test]
    fn a_read_stopped_in_the_middle_gives_the_copy_up_once_all_stays_closed() {
        let t = TempDir::new("cloud-abort");
        let mut p = Placements::default();
        let f = Feed::new(
            1,
            t.0.join(dir_name(1)),
            Arc::from(vec![file("a", 4), file("b", 4)]),
        );
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        p.own(&f, t0);

        // Read to its end and closed: nothing to give up.
        p.opened(1, 0, t0);
        p.fetched(1, 0, t0);
        p.served(1, 0);
        assert!(p.closed(1, at(10)));
        assert!(p.gave_up(1, at(5000)).is_none());

        // Looked into for a moment: nothing.
        p.opened(1, 0, at(5000));
        p.fetched(1, 1, at(5000));
        assert!(p.closed(1, at(5100)));
        assert!(p.gave_up(1, at(8000)).is_none(), "a look");

        // Read in part for a while and closed, but opened again soon.
        p.opened(1, 0, at(8000));
        assert!(p.closed(1, at(11_000)));
        assert!(p.gave_up(1, at(11_100)).is_none(), "too soon");
        p.opened(1, 0, at(12_000));
        assert!(p.gave_up(1, at(14_000)).is_none(), "open again");

        // ... and staying closed: given up, once.
        assert!(p.closed(1, at(15_000)));
        assert_eq!(p.gave_up(1, at(17_000)).map(|f| f.id()), Some(1));
        assert!(p.gave_up(1, at(18_000)).is_none(), "once");

        // A copy in already is not given up.
        p.opened(1, 0, at(18_000));
        p.fetched(1, 1, at(18_000));
        f.done();
        p.closed(1, at(22_000));
        assert!(p.gave_up(1, at(30_000)).is_none());
    }

    #[test]
    fn only_all_of_a_big_file_first_thing_after_it_opened_is_an_open_read() {
        let big = OPEN_SMALL + 1;
        assert!(open_read(0, big, big, true));
        assert!(open_read(0, big + 4096, big, true), "past the end too");
        assert!(!open_read(0, big, big, false), "not the first ask");
        assert!(!open_read(0, big - 1, big, true), "not all of it");
        assert!(!open_read(4096, big, big, true), "not from the start");
        assert!(
            !open_read(0, OPEN_SMALL, OPEN_SMALL, true),
            "a small file a copy engine reads in one piece"
        );
    }

    #[test]
    fn the_first_ask_after_a_file_opened_is_told_fresh() {
        let t = TempDir::new("cloud-fresh");
        let mut p = Placements::default();
        let f = Feed::new(
            1,
            t.0.join(dir_name(1)),
            Arc::from(vec![file("a", 4), file("b", 4)]),
        );
        let t0 = Instant::now();
        p.own(&f, t0);
        let fresh = |p: &mut Placements, i| p.fetched(1, i, t0).map(|(_, fresh)| fresh);
        assert_eq!(fresh(&mut p, 0), Some(false), "never opened");
        p.opened(1, 0, t0);
        assert_eq!(fresh(&mut p, 1), Some(false), "another file");
        assert_eq!(fresh(&mut p, 0), Some(true));
        assert_eq!(fresh(&mut p, 0), Some(false), "once");
        p.opened(1, 0, t0);
        p.opened(1, 1, t0);
        assert_eq!(fresh(&mut p, 1), Some(true));
        assert_eq!(fresh(&mut p, 0), Some(true), "opened again");
        assert_eq!(p.fetched(2, 0, t0).map(|(_, fresh)| fresh), None);
    }

    #[test]
    fn an_open_read_waits_for_the_file_until_it_is_in_fails_or_is_late() {
        let t = TempDir::new("cloud-wait-in");
        let stop = AtomicBool::new(false);
        let f = feed(&t, 1);
        let started = Instant::now();
        assert_eq!(
            wait_in(&f, 0, Duration::from_millis(200), &stop),
            Waited::Late
        );
        assert!(started.elapsed() >= Duration::from_millis(200));

        let g = feed(&t, 2);
        let done = {
            let g = g.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                g.done();
            })
        };
        assert_eq!(wait_in(&g, 0, Duration::from_secs(30), &stop), Waited::In);
        done.join().unwrap();

        let h = feed(&t, 3);
        h.fail("SHA-256 does not match");
        assert_eq!(
            wait_in(&h, 0, Duration::from_secs(30), &stop),
            Waited::Failed("SHA-256 does not match".into())
        );

        // The file all on disk, the copy still coming: in.
        let k = feed(&t, 4);
        fs::create_dir_all(k.dir()).unwrap();
        fs::write(k.dir().join("a.bin"), b"abcd").unwrap();
        assert_eq!(wait_in(&k, 0, Duration::from_secs(30), &stop), Waited::In);
        assert_eq!(k.state(), State::Coming);

        stop.store(true, Ordering::SeqCst);
        let started = Instant::now();
        assert_eq!(
            wait_in(&f, 0, Duration::from_secs(30), &stop),
            Waited::Stopped
        );
        assert!(started.elapsed() < Duration::from_secs(5), "at once");
    }
}
