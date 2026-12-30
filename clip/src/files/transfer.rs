//! One copy on the wire: the sender's `FileOffer`, `FileChunk`s and
//! `FileDone`, and the receiver putting them back together on disk.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use proto::{FILE_CHUNK_MAX, Msg};

use super::list::{self, Entry};
use super::meta::{self, FileMeta};
use super::notice::Fault;
use super::stream::{Feed, Reader};
use super::sum::Sum;
use super::{COMING_MAX, MAX_ENTRIES, Reason, UNFINISHED_AFTER};

/// Bytes of names and sizes in one frame of an offer: a longer one goes in
/// parts, `FileOfferMore`s then the `FileOffer` with the last entries.
const OFFER_PART: usize = 1 << 20;

/// How long the mark of a copy coming in ([`part_mark`]) goes without being
/// changed, at most, once a file of the copy got the time it has at its
/// source: such times do not show that the copy is still coming.
const MARK_EVERY: Duration = Duration::from_secs(UNFINISHED_AFTER.as_secs() / 4);

/// Name of the folder a copy is received into.
pub fn dir_name(id: u64) -> String {
    format!("{id:016x}")
}

/// The mark beside the folder `dir` of a copy while it is not complete, or
/// asked to go while something still reads it ([`remove_dir`]):
/// `<id>.part`, holding the name of the computer that made it
/// ([`super::this_computer`]; empty when not known). It goes with the
/// folder. A folder that still has one and has not changed for
/// [`super::UNFINISHED_AFTER`] (the program stopped before it was complete
/// or removed), or any such one made on this computer after
/// [`super::receiving_alone`], is removed at a start (see
/// `super::clean_stale`).
pub(crate) fn part_mark(dir: &Path) -> PathBuf {
    dir.with_extension("part")
}

/// What makes a folder for this user alone (0700 on Unix).
fn private_dir() -> fs::DirBuilder {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b
}

/// Makes the folder `root` copies are received into, if it is not there,
/// for this user alone ([`private_dir`]), and [`narrow_root`]s one that is.
/// What is received has the permissions of any new file, and may be run if
/// it may at its source (see [`meta`]): pasted or moved out of there, it is
/// as if made where it lands.
pub(crate) fn make_root(root: &Path) -> io::Result<()> {
    private_dir().recursive(true).create(root)?;
    narrow_root(root);
    Ok(())
}

/// Takes the folder `root` copies are received into, and Floe's own above
/// it, from everyone but this user (0700 on Unix), as an earlier Floe made
/// them open to others. A link is left as it is, where it leads being the
/// user's choice; one that cannot be changed is told once.
pub(crate) fn narrow_root(root: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        static TOLD: std::sync::Once = std::sync::Once::new();
        let floe = root.parent().filter(|p| p.ends_with("floe"));
        for dir in floe.into_iter().chain([root]) {
            let open = fs::symlink_metadata(dir)
                .is_ok_and(|m| m.is_dir() && m.permissions().mode() & 0o077 != 0);
            if open && let Err(e) = fs::set_permissions(dir, fs::Permissions::from_mode(0o700)) {
                TOLD.call_once(|| {
                    eprintln!(
                        "clip: files: {} stays open to other users: {e}",
                        dir.display()
                    );
                });
            }
        }
    }
    #[cfg(not(unix))]
    let _ = root;
}

/// Where entry `name` goes under `dir`.
fn target(dir: &Path, name: &str) -> PathBuf {
    let mut p = dir.to_path_buf();
    p.extend(name.split('/'));
    p
}

/// How a send ended without an error.
#[derive(Debug, PartialEq, Eq)]
pub enum SendEnd {
    Done,
    /// `cancelled` said stop; nothing more was sent.
    Cancelled,
}

#[derive(Debug)]
pub enum SendError {
    /// The channel failed; it cannot be used any more.
    Channel(String),
    /// A file could not be read, or changed size; the copy was called off
    /// with an empty `FileOffer`.
    Source(Fault),
}

/// Sends copy `id` of `entries`, a drag's when `drag`, through `out`: the
/// offer, every file's bytes in `FILE_CHUNK_MAX` pieces, and `FileDone`.
/// `cancelled` is asked before each piece; `progress` gets the bytes sent
/// so far after each.
pub fn send(
    id: u64,
    drag: bool,
    entries: &[Entry],
    out: &mut dyn FnMut(&Msg) -> Result<(), String>,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u64),
) -> Result<SendEnd, SendError> {
    let mut going = Outgoing::new(id, drag, 0, entries.to_vec());
    let mut buf = vec![0u8; FILE_CHUNK_MAX];
    loop {
        if going.offered() && cancelled() {
            return Ok(SendEnd::Cancelled);
        }
        let before = going.sent();
        match going.step(&mut buf, out)? {
            Step::Done => return Ok(SendEnd::Done),
            Step::Wait | Step::Behind => std::thread::sleep(WAIT),
            Step::More => {}
        }
        if going.sent() > before {
            progress(going.sent());
        }
    }
}

/// How long a copy that could not open a file for too many open files
/// waits before it tries again.
pub const WAIT: std::time::Duration = std::time::Duration::from_millis(50);

/// Whether `e` says the process or the system has too many files open
/// (`EMFILE`, `ENFILE`; `ERROR_TOO_MANY_OPEN_FILES` on Windows): another
/// copy closing one makes room.
pub fn too_many_open(e: &io::Error) -> bool {
    #[cfg(unix)]
    let codes: &[i32] = &[23, 24];
    #[cfg(windows)]
    let codes: &[i32] = &[4];
    #[cfg(not(any(unix, windows)))]
    let codes: &[i32] = &[];
    e.raw_os_error().is_some_and(|c| codes.contains(&c))
}

/// What [`Outgoing::step`] sent.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// The offer or a piece: more is to come.
    More,
    /// Nothing: its next file cannot be opened now for too many open files
    /// ([`too_many_open`]). To be stepped again a little later.
    Wait,
    /// Nothing: the next bytes of a copy sent from a [`Feed`] are not in
    /// yet ([`Outgoing::fed`]). To be stepped again a little later.
    Behind,
    /// `FileDone`: the copy is out whole.
    Done,
}

/// A copy going out one message at a time, so that the pieces of several
/// copies can take turns on one channel: the offer (a part of it each
/// [`Outgoing::step`] when it is long), then a piece of a file each, then
/// `FileDone`.
pub struct Outgoing {
    id: u64,
    /// A drag's, else one for the clipboard: its offer says so.
    drag: bool,
    /// Where it falls among the sender's clipboard changes, for its offer
    /// (see `Msg::FileOffer`).
    seq: u32,
    entries: Vec<Entry>,
    offered: bool,
    /// The entries before this one went out in parts of the offer.
    offer_at: usize,
    /// Each part of the offer goes with the [`FileMeta`]s of its entries.
    metas: bool,
    /// The entry being sent, its file once open, and how much of it went.
    cur: usize,
    file: Option<File>,
    offset: u64,
    sum: Sum,
    sent: u64,
    /// Where its files are read from while they still come in, and the
    /// reader of the entry being sent: see [`Outgoing::fed`].
    feed: Option<Arc<Feed>>,
    reader: Option<Reader>,
}

impl Outgoing {
    pub fn new(id: u64, drag: bool, seq: u32, entries: Vec<Entry>) -> Outgoing {
        Outgoing {
            id,
            drag,
            seq,
            entries,
            offered: false,
            offer_at: 0,
            metas: false,
            cur: 0,
            file: None,
            offset: 0,
            sum: Sum::new(),
            sent: 0,
            feed: None,
            reader: None,
        }
    }

    /// Copy `id`, for the clipboard as change `seq`, of the copy coming in
    /// through `feed`, sent on as it comes:
    /// each file is read as far as it is in ([`Feed::forward`]), and a step
    /// finding nothing more in yet is [`Step::Behind`]. `FileDone` goes
    /// only once the copy coming in is whole and its SHA-256 checked; a
    /// copy coming in that fails calls this one off.
    pub fn fed(id: u64, seq: u32, feed: Arc<Feed>) -> Outgoing {
        let mut me = Outgoing::new(id, false, seq, feed.entries().to_vec());
        me.feed = Some(feed);
        me
    }

    /// Has the offer say when its files were changed last and which may be
    /// run (`Msg::FileMetas`): only for a peer that takes it, before the
    /// first step.
    pub fn tell_metas(&mut self) {
        self.metas = self.entries.iter().any(|e| e.meta != FileMeta::default());
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Whether its offer went out whole: the peer knows of the copy.
    pub fn offered(&self) -> bool {
        self.offered
    }

    /// Bytes of its files sent so far.
    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// Bytes of its files in all.
    pub fn total(&self) -> u64 {
        list::total_size(&self.entries)
    }

    /// Sends the next message of the copy through `out`, reading into `buf`
    /// (at most `FILE_CHUNK_MAX` of it is used). A file that cannot be read
    /// or changed size calls the copy off with an empty `FileOffer`; it is
    /// not to be stepped again after that, nor after [`Step::Done`].
    pub fn step(
        &mut self,
        buf: &mut [u8],
        out: &mut dyn FnMut(&Msg) -> Result<(), String>,
    ) -> Result<Step, SendError> {
        if !self.offered {
            self.offer_part(out).map_err(SendError::Channel)?;
            return Ok(Step::More);
        }
        let len = buf.len().min(FILE_CHUNK_MAX);
        match self.piece(&mut buf[..len], out) {
            Err(SendError::Source(why)) => {
                self.file = None;
                self.reader = None;
                out(&Msg::FileOffer {
                    transfer_id: self.id,
                    drag: self.drag,
                    seq: 0,
                    files: Vec::new(),
                })
                .map_err(SendError::Channel)?;
                Err(SendError::Source(why))
            }
            r => r,
        }
    }

    /// Sends the next part of the offer: about [`OFFER_PART`] bytes of the
    /// entries from where the last part ended, as a `FileOfferMore` while
    /// more are left, else as the `FileOffer` that ends it.
    fn offer_part(
        &mut self,
        out: &mut dyn FnMut(&Msg) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut files = Vec::new();
        let mut metas = Vec::new();
        let mut len = 0;
        while let Some(e) = self.entries.get(self.offer_at) {
            let w = e.wire();
            let n = list::wire_len(&w.0);
            if len + n > OFFER_PART && !files.is_empty() {
                break;
            }
            len += n;
            files.push(w);
            metas.push(e.meta);
            self.offer_at += 1;
        }
        let (transfer_id, drag) = (self.id, self.drag);
        if self.metas {
            out(&Msg::FileMetas { transfer_id, metas })?;
        }
        if self.offer_at < self.entries.len() {
            return out(&Msg::FileOfferMore {
                transfer_id,
                drag,
                files,
            });
        }
        out(&Msg::FileOffer {
            transfer_id,
            drag,
            seq: self.seq,
            files,
        })?;
        self.offered = true;
        Ok(())
    }

    /// Sends the next piece, or `FileDone` when no file has bytes left.
    fn piece(
        &mut self,
        buf: &mut [u8],
        out: &mut dyn FnMut(&Msg) -> Result<(), String>,
    ) -> Result<Step, SendError> {
        if self.feed.is_some() {
            return self.fed_piece(buf, out);
        }
        while let Some(e) = self.entries.get(self.cur) {
            if e.dir {
                self.cur += 1;
                continue;
            }
            let src = e
                .src
                .as_deref()
                .ok_or_else(|| SendError::Source(Fault::NoSource(e.name.clone())))?;
            let shown = || src.display().to_string();
            let open = |err: io::Error| SendError::Source(Fault::Open(shown(), err.to_string()));
            let read = |err: io::Error| SendError::Source(Fault::Read(shown(), err.to_string()));
            let f = match &mut self.file {
                Some(f) => f,
                None => match open_regular(src) {
                    Ok(f) => {
                        self.offset = 0;
                        self.file.insert(f)
                    }
                    Err(err) if too_many_open(&err) => return Ok(Step::Wait),
                    Err(err) => return Err(open(err)),
                },
            };
            if self.offset >= e.size {
                self.file = None;
                self.cur += 1;
                continue;
            }
            let want = (e.size - self.offset).min(buf.len() as u64) as usize;
            let n = loop {
                match f.read(&mut buf[..want]) {
                    Ok(0) => {
                        return Err(SendError::Source(Fault::Shorter {
                            src: shown(),
                            at: self.offset,
                            size: e.size,
                        }));
                    }
                    Ok(n) => break n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(read(err)),
                }
            };
            return self.send_piece(&buf[..n], out);
        }
        self.done(out)
    }

    /// [`Outgoing::piece`] of a copy sent from its [`Feed`]: the next piece
    /// as far as it is in, [`Step::Behind`] when none is yet.
    fn fed_piece(
        &mut self,
        buf: &mut [u8],
        out: &mut dyn FnMut(&Msg) -> Result<(), String>,
    ) -> Result<Step, SendError> {
        let Some(feed) = self.feed.clone() else {
            return self.done(out);
        };
        while let Some(e) = self.entries.get(self.cur) {
            if e.dir {
                self.cur += 1;
                continue;
            }
            let shown = || list::shown(&e.name);
            let open = |err: io::Error| SendError::Source(Fault::Open(shown(), err.to_string()));
            let read = |err: io::Error| SendError::Source(Fault::Read(shown(), err.to_string()));
            let r = match &mut self.reader {
                Some(r) => r,
                None => {
                    let r = feed.forward(self.cur).map_err(open)?;
                    self.offset = 0;
                    self.reader.insert(r)
                }
            };
            if self.offset >= e.size {
                self.reader = None;
                self.cur += 1;
                continue;
            }
            let want = (e.size - self.offset).min(buf.len() as u64) as usize;
            let n = match r.read_now(&mut buf[..want]) {
                Ok(Some(0)) => {
                    return Err(SendError::Source(Fault::Shorter {
                        src: shown(),
                        at: self.offset,
                        size: e.size,
                    }));
                }
                Ok(Some(n)) => n,
                Ok(None) => return Ok(Step::Behind),
                Err(err) => return Err(read(err)),
            };
            return self.send_piece(&buf[..n], out);
        }
        // Every byte went: `FileDone` once the copy coming in is checked.
        match feed.checked() {
            Ok(true) => self.done(out),
            Ok(false) => Ok(Step::Behind),
            Err(err) => Err(SendError::Source(Fault::said(&err.to_string()))),
        }
    }

    /// Sends `data`, the next bytes of the entry being sent.
    fn send_piece(
        &mut self,
        data: &[u8],
        out: &mut dyn FnMut(&Msg) -> Result<(), String>,
    ) -> Result<Step, SendError> {
        let msg = Msg::FileChunk {
            transfer_id: self.id,
            index: self.cur as u32,
            offset: self.offset,
            data: data.to_vec(),
        };
        out(&msg).map_err(SendError::Channel)?;
        self.offset += data.len() as u64;
        self.sent += data.len() as u64;
        if let Msg::FileChunk { data, .. } = msg {
            self.sum.update(data);
        }
        Ok(Step::More)
    }

    /// Sends `FileDone`, with the SHA-256 of every byte sent.
    fn done(&mut self, out: &mut dyn FnMut(&Msg) -> Result<(), String>) -> Result<Step, SendError> {
        let sha256 = self
            .sum
            .finish()
            .ok_or_else(|| SendError::Channel("hashing a copy failed".into()))?;
        out(&Msg::FileDone {
            transfer_id: self.id,
            sha256,
        })
        .map_err(SendError::Channel)?;
        Ok(Step::Done)
    }
}

/// Opens the file at `src` to read it. One put in its place since it was
/// listed that is no regular file is refused unopened: opening a pipe
/// nobody writes to waits for as long as nobody does.
fn open_regular(src: &Path) -> io::Result<File> {
    if !fs::metadata(src)?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    File::open(src)
}

/// Puts offers that came in parts back together, each copy's on its own:
/// the parts of several copies may come between each other.
#[derive(Default)]
pub struct Joiner {
    copies: HashMap<u64, Parts>,
    /// Entries and bytes held for all the copies: bounded as one offer is,
    /// so that copies whose offer never ends do not pile up.
    files: usize,
    len: usize,
    /// Parts of a copy were let go as there were [`COMING_MAX`] already:
    /// what ends an offer not held may be the end of that one.
    lost: bool,
    /// The [`FileMeta`]s of the entries that came or come next, by copy.
    metas: HashMap<u64, Vec<FileMeta>>,
}

/// What came of the offer of one copy.
#[derive(Default)]
struct Parts {
    files: Vec<(String, u64)>,
    len: usize,
    /// Why the offer will be refused once whole: past [`list::OFFER_MAX`]
    /// or [`MAX_ENTRIES`]; what came of it is let go.
    over: Option<Reason>,
}

/// Why an offer of `files` entries and `len` bytes is refused, if it is.
fn over_limits(files: usize, len: usize) -> Option<Reason> {
    if files > MAX_ENTRIES {
        Some(Reason::TooMany)
    } else if len > list::OFFER_MAX {
        Some(Reason::ListTooLarge)
    } else {
        None
    }
}

impl Joiner {
    /// A `FileOfferMore` of copy `id`. The one that takes what is held for
    /// all the copies past the limits of one offer is refused.
    pub fn more(&mut self, id: u64, files: Vec<(String, u64)>) {
        if files.is_empty() {
            return;
        }
        if self.copies.len() >= COMING_MAX && !self.copies.contains_key(&id) {
            self.lost = true;
            return;
        }
        let p = self.copies.entry(id).or_default();
        if p.over.is_some() {
            return;
        }
        let len = files.iter().map(|(n, _)| list::wire_len(n)).sum::<usize>();
        self.files += files.len();
        self.len += len;
        p.len += len;
        p.files.extend(files);
        if let Some(why) = over_limits(self.files, self.len) {
            self.files -= p.files.len();
            self.len -= p.len;
            *p = Parts {
                over: Some(why),
                ..Parts::default()
            };
        }
    }

    /// A `FileMetas` of copy `id`. Past what one offer holds for all the
    /// copies those of this one are let go: it comes without.
    pub fn metas(&mut self, id: u64, metas: Vec<FileMeta>) {
        let held: usize = self.metas.values().map(Vec::len).sum();
        let full = self.metas.len() >= COMING_MAX && !self.metas.contains_key(&id);
        if full || held + metas.len() > MAX_ENTRIES {
            self.metas.remove(&id);
            return;
        }
        self.metas.entry(id).or_default().extend(metas);
    }

    /// The [`FileMeta`]s of copy `id`, whose offer ends.
    pub fn take_metas(&mut self, id: u64) -> Vec<FileMeta> {
        self.metas.remove(&id).unwrap_or_default()
    }

    /// The `FileOffer` of copy `id` with entries `last`: the whole offer,
    /// with the parts of it before; or the reason it is refused, and `last`.
    /// An empty `last` calls the copy off: its parts go, and it stays empty.
    pub fn join(
        &mut self,
        id: u64,
        last: Vec<(String, u64)>,
    ) -> (Vec<(String, u64)>, Option<Reason>) {
        let Some(p) = self.copies.remove(&id) else {
            let lost = self.lost && !last.is_empty();
            return (last, lost.then_some(Reason::CopiesAtOnce));
        };
        self.files -= p.files.len();
        self.len -= p.len;
        if last.is_empty() {
            return (last, None);
        }
        if let Some(why) = p.over {
            return (last, Some(why));
        }
        let len = p.len + last.iter().map(|(n, _)| list::wire_len(n)).sum::<usize>();
        if let Some(why) = over_limits(p.files.len() + last.len(), len) {
            return (last, Some(why));
        }
        let mut whole = p.files;
        whole.extend(last);
        (whole, None)
    }
}

/// A copy being received into `root/<id>/`. The sender is held to its
/// offer: every byte must belong to a declared file, in order, and no file
/// may get more than its declared size; anything else drops the copy.
pub struct Incoming {
    id: u64,
    dir: PathBuf,
    entries: Vec<Entry>,
    /// The entry being written and how much of it is.
    cur: usize,
    written: u64,
    file: Option<File>,
    sum: Sum,
    received: u64,
    total: u64,
    /// The last file it tried to make could not be, for too many open
    /// files ([`too_many_open`]).
    busy: bool,
    /// The file of the entry being written was made; it may be closed
    /// meanwhile ([`Incoming::rest`]).
    made: bool,
    /// Entries named otherwise here than in the offer.
    renamed: usize,
    /// When its mark was changed last ([`MARK_EVERY`]).
    marked: Option<Instant>,
}

impl Incoming {
    /// Checks the offer (see [`list::from_wire`]), names its entries for
    /// this system and makes its folders under a fresh `root/<id>/`, marked
    /// as not complete until [`Incoming::finish`].
    pub fn start(root: &Path, id: u64, files: &[(String, u64)]) -> Result<Incoming, Fault> {
        let (entries, renamed) = list::from_wire(files, list::Rules::HERE)?;
        let dir = root.join(dir_name(id));
        let made = (|| -> io::Result<()> {
            make_root(root)?;
            fs::write(part_mark(&dir), mark_text())?;
            if dir.exists() {
                fs::remove_dir_all(&dir)?;
            }
            private_dir().create(&dir)?;
            for e in entries.iter().filter(|e| e.dir) {
                fs::create_dir(target(&dir, &e.name))?;
            }
            Ok(())
        })();
        let total = list::total_size(&entries);
        let me = Incoming {
            id,
            dir,
            entries,
            cur: 0,
            written: 0,
            file: None,
            sum: Sum::new(),
            received: 0,
            total,
            busy: false,
            made: false,
            renamed,
            marked: Some(Instant::now()),
        };
        if let Err(e) = made {
            let why = Fault::Making(me.dir.clone(), e.to_string());
            me.abort();
            return Err(why);
        }
        Ok(me)
    }

    /// Has each entry take what `metas` says of it, in the order of the
    /// offer; nothing when they are not as many as the entries.
    pub fn with_metas(mut self, metas: &[FileMeta]) -> Incoming {
        if metas.len() == self.entries.len() {
            for (e, m) in self.entries.iter_mut().zip(metas) {
                e.meta = *m;
            }
        }
        self
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Bytes received so far, and in all.
    pub fn progress(&self) -> (u64, u64) {
        (self.received, self.total)
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// How many entries have another name here than in the offer: one
    /// this system does not take (see [`list::from_wire`]).
    pub fn renamed(&self) -> usize {
        self.renamed
    }

    /// How many top-level items the copy has.
    pub fn items(&self) -> usize {
        list::top_level(&self.entries).len()
    }

    /// Moves past folders and finished files to the next file that wants
    /// bytes, creating it (and any empty file passed on the way).
    fn advance(&mut self) -> Result<(), Fault> {
        while let Some(e) = self.entries.get(self.cur) {
            if e.dir {
                self.cur += 1;
                continue;
            }
            if self.file.is_none() {
                let path = target(&self.dir, &e.name);
                // Made before and closed by `rest`: written on at its end.
                let opened = if self.made {
                    OpenOptions::new().append(true).open(&path)
                } else {
                    OpenOptions::new().write(true).create_new(true).open(&path)
                };
                self.busy = opened.as_ref().is_err_and(too_many_open);
                let f = opened.map_err(|err| Fault::Creating(e.name.clone(), err.to_string()))?;
                self.file = Some(f);
                if !self.made {
                    self.made = true;
                    self.written = 0;
                }
            }
            if self.written < e.size {
                return Ok(());
            }
            if let Some(f) = self.file.take()
                && e.meta.modified.is_some()
            {
                if self.marked.is_none_or(|t| t.elapsed() >= MARK_EVERY) {
                    let mark = OpenOptions::new().append(true).open(part_mark(&self.dir));
                    let _ = mark.and_then(|m| m.set_modified(SystemTime::now()));
                    self.marked = Some(Instant::now());
                }
                let _ = meta::give_time(&f, &e.meta);
            }
            self.made = false;
            self.cur += 1;
        }
        Ok(())
    }

    /// Closes the file being written, if any, to let another copy open one
    /// (too many open files); the next piece opens it again.
    pub fn rest(&mut self) {
        self.file = None;
    }

    /// Whether the last [`Incoming::push`] failed only for too many open
    /// files: nothing of the piece was written, and the same piece may be
    /// pushed again once a file was closed.
    pub fn busy(&self) -> bool {
        self.busy
    }

    /// Writes one `FileChunk`; it must be the next piece of the copy. Takes
    /// `data`, unless it fails.
    pub fn push(&mut self, index: u32, offset: u64, data: &mut Vec<u8>) -> Result<(), Fault> {
        self.advance()?;
        if self.cur >= self.entries.len() {
            return Err(Fault::AfterLast {
                index,
                offset,
                count: self.entries.len(),
            });
        }
        if index as usize != self.cur || offset != self.written {
            return Err(Fault::OutOfOrder {
                index,
                offset,
                want_index: self.cur,
                want_offset: self.written,
            });
        }
        let size = self.entries[self.cur].size;
        if data.len() as u64 > size - self.written {
            return Err(Fault::PastFile { index, offset });
        }
        // Follows from the check above; kept on its own so that the total
        // the offer declared holds even if that one changes.
        if self.received + data.len() as u64 > self.total {
            return Err(Fault::PastTotal {
                index,
                offset,
                total: self.total,
            });
        }
        let file = self.file.as_mut().ok_or(Fault::NoFile)?;
        file.write_all(data)
            .map_err(|e| Fault::Writing(self.entries[self.cur].name.clone(), e.to_string()))?;
        self.written += data.len() as u64;
        self.received += data.len() as u64;
        self.sum.update(std::mem::take(data));
        Ok(())
    }

    /// Ends the copy at `FileDone`: every byte must be in and the SHA-256
    /// must match. Then what may be run at its source may be here, and the
    /// folders, nothing more being made in them, get their times. Returns
    /// the top-level items received; on an error the folder is removed.
    pub fn finish(mut self, sha256: [u8; 32]) -> Result<Vec<PathBuf>, Fault> {
        let checked = self.advance().and_then(|()| {
            if self.cur < self.entries.len() {
                return Err(Fault::EndedShort {
                    received: self.received,
                    total: self.total,
                });
            }
            if self.sum.finish() != Some(sha256) {
                return Err(Fault::Checksum);
            }
            Ok(())
        });
        self.file = None;
        if let Err(e) = checked {
            self.abort();
            return Err(e);
        }
        // What is in a folder before the folder.
        for e in self.entries.iter().rev() {
            let exec = e.meta.exec == Some(true) && !e.dir;
            if !exec && (!e.dir || e.meta.modified.is_none()) {
                continue;
            }
            let _ = meta::open(&target(&self.dir, &e.name)).and_then(|f| {
                if e.dir {
                    meta::give_time(&f, &e.meta)
                } else {
                    meta::give_exec(&f, &e.meta)
                }
            });
        }
        remove_mark(&self.dir);
        Ok(list::top_level(&self.entries)
            .into_iter()
            .map(|n| self.dir.join(n))
            .collect())
    }

    /// Drops the copy and removes its folder, and then its mark.
    pub fn abort(mut self) {
        self.file = None;
        remove_dir(&self.dir);
    }
}

/// Removes the not-complete mark of the copy folder `dir`, if any.
pub(crate) fn remove_mark(dir: &Path) {
    match fs::remove_file(part_mark(dir)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => proto::logln!("clip: files: removing {}: {e}", part_mark(dir).display()),
    }
}

/// A copy folder something still reads from where it is, with how many
/// [`Keep`]s hold it and whether removing it waits for them.
struct Kept {
    dir: PathBuf,
    holders: usize,
    remove: bool,
}

/// The folders [`keep`] holds.
static KEPT: Mutex<Vec<Kept>> = Mutex::new(Vec::new());

/// Holds a copy folder in place while it lives: see [`keep`].
#[derive(Debug)]
pub struct Keep {
    dir: PathBuf,
}

/// Keeps the copy folder `dir` in place while the returned [`Keep`] lives:
/// a drop whose target reads the files from there after the drag ended.
/// [`remove_dir`] of it meanwhile (a newer copy, the copy failing) waits
/// and removes it once the last `Keep` of it goes.
pub fn keep(dir: &Path) -> Keep {
    let mut kept = super::lock(&KEPT);
    match kept.iter_mut().find(|k| k.dir == dir) {
        Some(k) => k.holders += 1,
        None => kept.push(Kept {
            dir: dir.to_path_buf(),
            holders: 1,
            remove: false,
        }),
    }
    Keep {
        dir: dir.to_path_buf(),
    }
}

impl Drop for Keep {
    fn drop(&mut self) {
        let remove = {
            let mut kept = super::lock(&KEPT);
            let Some(i) = kept.iter().position(|k| k.dir == self.dir) else {
                return;
            };
            kept[i].holders -= 1;
            if kept[i].holders > 0 {
                return;
            }
            kept.swap_remove(i).remove
        };
        if remove {
            // Off the thread letting go: that may be a drag's, and the
            // folder may be large.
            let dir = self.dir.clone();
            let spawned = std::thread::Builder::new()
                .name("files-rm".into())
                .spawn(move || remove_now(&dir));
            if spawned.is_err() {
                remove_now(&self.dir);
            }
        }
    }
}

/// Removes `dir` and everything in it, if it is there, and then its mark;
/// once nothing [`keep`]s it. Until then the mark is there, so that a start
/// after the program stopped meanwhile removes the folder.
pub fn remove_dir(dir: &Path) {
    let marked = {
        let mut kept = super::lock(&KEPT);
        kept.iter_mut().find(|k| k.dir == dir).map(|k| {
            k.remove = true;
            put_mark(dir)
        })
    };
    match marked {
        None => remove_now(dir),
        Some(Ok(())) => {}
        // Said with `KEPT` let go of: what lets go of a feed waits for it.
        Some(Err(e)) => proto::logln!("clip: files: marking {}: {e}", part_mark(dir).display()),
    }
}

/// Removes at once, with their marks, the folders asked to go that are
/// still kept. For the end of the program: what keeps them reads them for
/// this program (a [`super::stream::Feed`]), so nothing does after it.
pub fn remove_kept_asked() {
    remove_kept_asked_of(|_| true);
}

/// [`remove_kept_asked`] of the folders `which` picks.
fn remove_kept_asked_of(which: impl Fn(&Path) -> bool) {
    let asked: Vec<PathBuf> = {
        let mut kept = super::lock(&KEPT);
        let (go, stay): (Vec<Kept>, Vec<Kept>) =
            kept.drain(..).partition(|k| k.remove && which(&k.dir));
        *kept = stay;
        go.into_iter().map(|k| k.dir).collect()
    };
    for dir in asked {
        remove_now(&dir);
    }
}

/// What a mark made here holds: this computer's name, if known.
fn mark_text() -> &'static [u8] {
    super::this_computer().unwrap_or_default().as_bytes()
}

/// Makes the mark of the copy folder `dir`, if missing.
fn put_mark(dir: &Path) -> io::Result<()> {
    let made = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(part_mark(dir))
        .and_then(|mut f| f.write_all(mark_text()));
    match made {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        made => made,
    }
}

fn remove_now(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Ok(()) => remove_mark(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => remove_mark(dir),
        Err(e) => proto::logln!("clip: files: removing {}: {e}", dir.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::TempDir;
    use super::*;
    use ring::digest::{Context, SHA256};
    use std::cell::Cell;

    fn sha(data: &[u8]) -> [u8; 32] {
        let mut out = [0u8; 32];
        out.copy_from_slice(ring::digest::digest(&SHA256, data).as_ref());
        out
    }

    /// Two files and a folder with an empty file, a large file and an empty
    /// sub-folder, under `src`.
    fn sample(src: &Path) -> (Vec<PathBuf>, Vec<(String, Vec<u8>)>) {
        let big: Vec<u8> = (0..FILE_CHUNK_MAX * 2 + 123)
            .map(|i| (i % 251) as u8)
            .collect();
        let files = vec![
            ("a.txt".to_owned(), b"alpha".to_vec()),
            ("d/big.bin".to_owned(), big),
            ("d/empty".to_owned(), Vec::new()),
            ("z.bin".to_owned(), vec![7u8; 1000]),
        ];
        fs::create_dir_all(src.join("d/hollow")).unwrap();
        for (n, data) in &files {
            fs::write(target(src, n), data).unwrap();
        }
        let paths = vec![src.join("a.txt"), src.join("d"), src.join("z.bin")];
        (paths, files)
    }

    fn sent(entries: &[Entry], id: u64) -> (Vec<Msg>, Result<SendEnd, SendError>) {
        let mut msgs = Vec::new();
        let r = send(
            id,
            false,
            entries,
            &mut |m| {
                msgs.push(m.clone());
                Ok(())
            },
            &|| false,
            &mut |_| {},
        );
        (msgs, r)
    }

    /// Feeds `msgs` to a new `Incoming` under `root`.
    fn receive(root: &Path, msgs: &[Msg]) -> Result<Vec<PathBuf>, String> {
        let mut inc = None;
        let mut joiner = Joiner::default();
        for m in msgs {
            match m {
                Msg::FileOfferMore {
                    transfer_id, files, ..
                } => joiner.more(*transfer_id, files.clone()),
                Msg::FileOffer {
                    transfer_id, files, ..
                } => {
                    let (files, over) = joiner.join(*transfer_id, files.clone());
                    if let Some(why) = over {
                        return Err(why.to_string());
                    }
                    inc = Some(
                        Incoming::start(root, *transfer_id, &files).map_err(|e| e.to_string())?,
                    )
                }
                Msg::FileChunk {
                    index,
                    offset,
                    data,
                    ..
                } => inc
                    .as_mut()
                    .unwrap()
                    .push(*index, *offset, &mut data.clone())
                    .map_err(|e| e.to_string())?,
                Msg::FileDone { sha256, .. } => {
                    return inc
                        .take()
                        .unwrap()
                        .finish(*sha256)
                        .map_err(|e| e.to_string());
                }
                m => panic!("unexpected {m:?}"),
            }
        }
        Err("no FileDone".into())
    }

    #[cfg(unix)]
    #[test]
    fn a_file_runs_only_once_the_copy_is_checked_and_its_mark_stays_new() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new("transfer-metas");
        let root = t.path().join("in");
        let meta = FileMeta {
            modified: Some((5, 0)),
            exec: Some(true),
        };
        let files = [("a".to_owned(), 3), ("b".to_owned(), 3)];
        let start = |id| {
            Incoming::start(&root, id, &files)
                .unwrap()
                .with_metas(&[meta; 2])
        };
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let mut inc = start(1);
        let dir = root.join(dir_name(1));
        // As if it came in for long.
        inc.marked = None;
        let mark = File::open(part_mark(&dir)).unwrap();
        mark.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        inc.push(0, 0, &mut b"abc".to_vec()).unwrap();
        inc.push(1, 0, &mut b"abc".to_vec()).unwrap();
        assert_eq!(mode(&dir.join("a")) & 0o111, 0, "not checked yet");
        let changed = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
        assert_eq!(changed(&dir.join("a")), meta::modified(&meta).unwrap());
        let age = changed(&part_mark(&dir)).elapsed().unwrap_or_default();
        assert!(age < Duration::from_secs(600), "{age:?}");
        let paths = inc.finish(sha(b"abcabc")).unwrap();
        assert!(paths.iter().all(|p| mode(p) & 0o7100 == 0o100));

        let mut inc = start(2);
        inc.push(0, 0, &mut b"abc".to_vec()).unwrap();
        inc.push(1, 0, &mut b"abd".to_vec()).unwrap();
        assert!(matches!(inc.finish(sha(b"abcabc")), Err(Fault::Checksum)));

        // A link put in place of a file is not followed.
        let other = t.path().join("other");
        fs::write(&other, b"x").unwrap();
        let was = (mode(&other), changed(&other));
        let mut inc = start(3);
        inc.push(0, 0, &mut b"abc".to_vec()).unwrap();
        inc.push(1, 0, &mut b"abc".to_vec()).unwrap();
        let a = root.join(dir_name(3)).join("a");
        fs::remove_file(&a).unwrap();
        std::os::unix::fs::symlink(&other, &a).unwrap();
        inc.finish(sha(b"abcabc")).unwrap();
        assert_eq!((mode(&other), changed(&other)), was);
    }

    #[test]
    fn a_large_file_has_the_time_of_its_source_after_its_last_piece() {
        // Large enough to be hashed on a thread of its own: writing it stays
        // in order with the time it is given.
        let t = TempDir::new("transfer-large-time");
        let root = t.path().join("in");
        let meta = FileMeta {
            modified: Some((5, 0)),
            exec: Some(true),
        };
        let data: Vec<u8> = (0..9 << 20).map(|i: u32| (i / 7 % 253) as u8).collect();
        let files = [("big".to_owned(), data.len() as u64), ("b".to_owned(), 1)];
        let mut inc = Incoming::start(&root, 1, &files)
            .unwrap()
            .with_metas(&[meta; 2]);
        for (i, piece) in data.chunks(FILE_CHUNK_MAX).enumerate() {
            let offset = (i * FILE_CHUNK_MAX) as u64;
            inc.push(0, offset, &mut piece.to_vec()).unwrap();
        }
        let changed = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
        let big = root.join(dir_name(1)).join("big");
        assert_ne!(changed(&big), meta::modified(&meta).unwrap(), "still open");
        inc.push(1, 0, &mut b"b".to_vec()).unwrap();
        assert_eq!(changed(&big), meta::modified(&meta).unwrap());
        inc.finish(sha(&[&data[..], b"b"].concat())).unwrap();
        assert_eq!(changed(&big), meta::modified(&meta).unwrap());
        assert!(fs::read(&big).unwrap() == data);
    }

    #[test]
    fn a_kept_folder_is_removed_only_once_the_last_keep_goes() {
        let t = TempDir::new("keep");
        let dir = t.path().join(dir_name(9));
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/f"), b"x").unwrap();
        let first = keep(&dir);
        let second = keep(&dir);
        remove_dir(&dir);
        assert!(dir.join("sub/f").exists(), "kept");
        drop(first);
        assert!(dir.exists(), "still kept by the second");
        drop(second);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while dir.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!dir.exists(), "removed when let go");

        // Kept but never asked to go: it stays.
        fs::create_dir_all(&dir).unwrap();
        drop(keep(&dir));
        assert!(dir.exists());
        remove_dir(&dir);
        assert!(!dir.exists(), "nothing keeps it now");
    }

    #[test]
    fn a_copy_called_off_while_kept_stays_marked_until_it_goes() {
        let t = TempDir::new("keep-part");
        let root = t.path().join("in");
        let mut inc = Incoming::start(&root, 11, &[("a".into(), 10)]).unwrap();
        inc.push(0, 0, &mut b"half".to_vec()).unwrap();
        let dir = root.join(dir_name(11));
        let held = keep(&dir);
        inc.abort();
        assert!(dir.join("a").exists(), "kept");
        assert!(
            part_mark(&dir).exists(),
            "a start after an exit now removes it"
        );
        drop(held);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while part_mark(&dir).exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!dir.exists(), "removed when let go");
        assert!(!part_mark(&dir).exists(), "and its mark after it");

        // A complete copy asked to go while kept gets a mark too.
        let done = root.join(dir_name(12));
        fs::create_dir_all(&done).unwrap();
        let held = keep(&done);
        remove_dir(&done);
        assert!(done.exists());
        assert_eq!(fs::read(part_mark(&done)).unwrap(), mark_text());
        drop(held);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while part_mark(&done).exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!done.exists() && !part_mark(&done).exists());

        // At the end of the program, those asked to go go at once; a kept
        // one not asked to stays.
        let (asked, stays) = (root.join(dir_name(13)), root.join(dir_name(14)));
        fs::create_dir_all(&asked).unwrap();
        fs::create_dir_all(&stays).unwrap();
        let (a, b) = (keep(&asked), keep(&stays));
        remove_dir(&asked);
        remove_kept_asked_of(|d| d.starts_with(&root));
        assert!(!asked.exists() && !part_mark(&asked).exists());
        assert!(stays.exists());
        drop((a, b));
        assert!(stays.exists(), "never asked to go");
    }

    #[test]
    fn a_copy_comes_out_the_same_on_the_other_side() {
        let t = TempDir::new("copy");
        let (paths, files) = sample(&t.path().join("src"));
        let entries = list::expand(&paths).unwrap();
        let (msgs, r) = sent(&entries, 0xab);
        assert_eq!(r.unwrap(), SendEnd::Done);

        let chunks: Vec<(u32, u64, usize)> = msgs
            .iter()
            .filter_map(|m| match m {
                Msg::FileChunk {
                    index,
                    offset,
                    data,
                    ..
                } => Some((*index, *offset, data.len())),
                _ => None,
            })
            .collect();
        let big = FILE_CHUNK_MAX as u64;
        assert_eq!(
            chunks,
            vec![
                (0, 0, 5),
                (2, 0, FILE_CHUNK_MAX),
                (2, big, FILE_CHUNK_MAX),
                (2, 2 * big, 123),
                (5, 0, 1000),
            ],
            "{entries:?}"
        );
        let all: Vec<u8> = files.iter().flat_map(|(_, d)| d.clone()).collect();
        assert_eq!(
            msgs.last(),
            Some(&Msg::FileDone {
                transfer_id: 0xab,
                sha256: sha(&all)
            })
        );

        let root = t.path().join("incoming");
        let got = receive(&root, &msgs).unwrap();
        let dir = root.join(dir_name(0xab));
        assert_eq!(
            got,
            vec![dir.join("a.txt"), dir.join("d"), dir.join("z.bin")]
        );
        for (n, data) in &files {
            assert_eq!(&fs::read(target(&dir, n)).unwrap(), data, "{n}");
        }
        assert!(dir.join("d/hollow").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn copies_land_where_only_this_user_looks_with_the_permissions_of_new_files() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let widen = |p: &Path| fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        let t = TempDir::new("private");
        widen(t.path());
        let (paths, _) = sample(&t.path().join("src"));
        let (msgs, _) = sent(&list::expand(&paths).unwrap(), 7);
        let floe = t.path().join("floe");
        let root = floe.join("incoming");
        let dir = root.join(dir_name(7));
        receive(&root, &msgs).unwrap();
        assert_eq!([&floe, &root, &dir].map(|p| mode(p)), [0o700; 3]);
        // The copy itself is as anything made here is: a file manager gives
        // what it pastes the permissions it finds.
        fs::create_dir(t.path().join("plain")).unwrap();
        fs::write(t.path().join("plain.txt"), b"x").unwrap();
        assert_eq!(mode(&dir.join("d")), mode(&t.path().join("plain")));
        assert_eq!(mode(&dir.join("a.txt")), mode(&t.path().join("plain.txt")));

        // Those an earlier Floe made: narrowed by the next copy, and as the
        // program starts.
        for p in [&floe, &root, &dir] {
            widen(p);
        }
        receive(&root, &msgs).unwrap();
        assert_eq!([&floe, &root, &dir].map(|p| mode(p)), [0o700; 3]);
        widen(&floe);
        widen(&root);
        super::super::clean_stale(&root, super::super::STALE_AFTER);
        assert_eq!([&floe, &root].map(|p| mode(p)), [0o700; 2]);
        // Not a folder of another name above, nor where a link leads.
        assert_eq!(mode(t.path()), 0o755);
        let (real, linked) = (t.path().join("real"), t.path().join("linked"));
        fs::create_dir(&real).unwrap();
        widen(&real);
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        receive(&linked, &msgs).unwrap();
        assert_eq!(mode(&real), 0o755);
        assert_eq!(mode(&real.join(dir_name(7))), 0o700);
    }

    #[test]
    fn copies_stepped_in_turn_each_come_out_the_same() {
        let t = TempDir::new("turns");
        let (paths, files) = sample(&t.path().join("src"));
        let entries = list::expand(&paths).unwrap();
        let mut going = [
            Outgoing::new(1, false, 5, entries.clone()),
            Outgoing::new(2, true, 0, list::expand(&paths[1..2]).unwrap()),
        ];
        let mut ended = [false; 2];
        let mut buf = vec![0u8; FILE_CHUNK_MAX];
        let mut msgs = Vec::new();
        while ended.contains(&false) {
            for (g, end) in going.iter_mut().zip(ended.iter_mut()) {
                if !*end {
                    let mut out = |m: &Msg| {
                        msgs.push(m.clone());
                        Ok(())
                    };
                    *end = g.step(&mut buf, &mut out).unwrap() == Step::Done;
                }
            }
        }
        let id_of = |m: &Msg| match m {
            Msg::FileOffer { transfer_id, .. }
            | Msg::FileChunk { transfer_id, .. }
            | Msg::FileDone { transfer_id, .. } => *transfer_id,
            m => panic!("unexpected {m:?}"),
        };
        let ids: Vec<u64> = msgs.iter().map(id_of).collect();
        assert_eq!(ids[..4], [1, 2, 1, 2], "the offers, then a piece each");
        let root = t.path().join("incoming");
        for (id, names) in [(1u64, vec!["a.txt", "d", "z.bin"]), (2, vec!["d"])] {
            let of: Vec<Msg> = msgs.iter().filter(|m| id_of(m) == id).cloned().collect();
            let dir = root.join(dir_name(id));
            let got = receive(&root, &of).unwrap();
            assert_eq!(got, names.iter().map(|n| dir.join(n)).collect::<Vec<_>>());
            for (n, data) in &files {
                if id == 1 || n.starts_with("d/") {
                    assert_eq!(&fs::read(target(&dir, n)).unwrap(), data, "{id}: {n}");
                }
            }
        }
        assert_eq!(going[0].sent(), going[1].sent() + 5 + 1000);
    }

    #[test]
    fn a_copy_whose_file_is_closed_between_pieces_comes_out_the_same() {
        let t = TempDir::new("rest");
        let (paths, files) = sample(&t.path().join("src"));
        let entries = list::expand(&paths).unwrap();
        let (msgs, _) = sent(&entries, 5);
        let root = t.path().join("incoming");
        let mut inc = None;
        for m in &msgs {
            match m {
                Msg::FileOffer {
                    transfer_id, files, ..
                } => inc = Some(Incoming::start(&root, *transfer_id, files).unwrap()),
                Msg::FileChunk {
                    index,
                    offset,
                    data,
                    ..
                } => {
                    let i = inc.as_mut().unwrap();
                    i.push(*index, *offset, &mut data.clone()).unwrap();
                    i.rest();
                }
                Msg::FileDone { sha256, .. } => {
                    inc.take().unwrap().finish(*sha256).unwrap();
                }
                m => panic!("unexpected {m:?}"),
            }
        }
        let dir = root.join(dir_name(5));
        for (n, data) in &files {
            assert_eq!(&fs::read(target(&dir, n)).unwrap(), data, "{n}");
        }
    }

    #[test]
    fn a_wrong_hash_missing_or_misplaced_piece_drops_the_copy() {
        let t = TempDir::new("bad");
        let (paths, _) = sample(&t.path().join("src"));
        let entries = list::expand(&paths).unwrap();
        let (msgs, _) = sent(&entries, 5);
        let root = t.path().join("incoming");
        let dir = root.join(dir_name(5));

        let mut wrong = msgs.clone();
        if let Some(Msg::FileDone { sha256, .. }) = wrong.last_mut() {
            sha256[0] ^= 1;
        }
        assert_eq!(
            receive(&root, &wrong).unwrap_err(),
            "SHA-256 does not match"
        );
        assert!(!dir.exists());

        let mut short = msgs.clone();
        short.remove(short.len() - 2);
        assert!(
            receive(&root, &short)
                .unwrap_err()
                .starts_with("ended with")
        );
        assert!(!dir.exists());

        let mut swapped = msgs.clone();
        swapped.swap(2, 3);
        assert!(
            receive(&root, &swapped)
                .unwrap_err()
                .contains("out of order")
        );

        let mut flipped = msgs.clone();
        if let Msg::FileChunk { data, .. } = &mut flipped[1] {
            data[0] ^= 1;
        }
        assert!(receive(&root, &flipped).is_err());

        let mut long = msgs.clone();
        if let Msg::FileChunk { data, .. } = &mut long[1] {
            data.push(0);
        }
        assert!(
            receive(&root, &long)
                .unwrap_err()
                .contains("past the file's size")
        );
    }

    #[test]
    fn a_byte_changed_anywhere_in_a_large_copy_drops_it() {
        // Large enough to be hashed on a thread of its own from some byte on.
        let t = TempDir::new("transfer-aside");
        let big = t.path().join("big.bin");
        let data: Vec<u8> = (0..9 << 20).map(|i: u32| (i / 7 % 253) as u8).collect();
        fs::write(&big, &data).unwrap();
        let entries = list::list(&[big]).unwrap().entries;
        let (msgs, r) = sent(&entries, 5);
        assert_eq!(r.unwrap(), SendEnd::Done);
        let root = t.path().join("in");
        let paths = receive(&root, &msgs).unwrap();
        assert!(fs::read(&paths[0]).unwrap() == data);
        // The first piece, one hashed on the thread, and the last.
        let last = msgs.len() - 2;
        for at in [1, last - 3, last] {
            let mut bad = msgs.clone();
            let Msg::FileChunk { data, .. } = &mut bad[at] else {
                panic!("no piece at {at}");
            };
            data[100] ^= 1;
            assert_eq!(
                receive(&root, &bad).unwrap_err(),
                Fault::Checksum.to_string(),
                "{at}"
            );
            assert!(!root.join(dir_name(5)).exists(), "{at}");
        }
    }

    #[test]
    fn a_bad_offer_writes_nothing() {
        let t = TempDir::new("offer");
        let root = t.path().join("incoming");
        for files in [
            vec![("../escape".to_owned(), 1)],
            vec![("/etc/x".to_owned(), 1)],
            vec![("C:\\x".to_owned(), 1)],
            vec![("a".to_owned(), u64::MAX), ("b".to_owned(), 1)],
        ] {
            assert!(Incoming::start(&root, 1, &files).is_err(), "{files:?}");
        }
        assert!(!root.join(dir_name(1)).exists());
        assert!(!t.path().join("escape").exists());
    }

    /// Steps `g` once, its messages going into `out`.
    fn step_into(g: &mut Outgoing, buf: &mut [u8], out: &mut Vec<Msg>) -> Result<Step, SendError> {
        g.step(buf, &mut |m| {
            out.push(m.clone());
            Ok(())
        })
    }

    #[test]
    fn a_copy_sent_on_as_it_comes_goes_as_far_as_it_is_in_and_ends_once_checked() {
        for ok in [true, false] {
            let t = TempDir::new("fed");
            let (paths, files) = sample(&t.path().join("src"));
            let entries = list::expand(&paths).unwrap();
            let (msgs, _) = sent(&entries, 7);
            let Some(Msg::FileOffer { files: offer, .. }) = msgs.first() else {
                panic!("{:?}", msgs.first());
            };
            let Some(&Msg::FileDone { sha256, .. }) = msgs.last() else {
                panic!("{:?}", msgs.last());
            };
            // The copy coming in here, and what goes on of it.
            let here = t.path().join("here");
            let mut inc = Incoming::start(&here, 7, offer).unwrap();
            let feed = Feed::new(7, here.join(dir_name(7)), Arc::from(inc.entries()));
            let mut going = Outgoing::fed(8, 3, feed.clone());
            let mut buf = vec![0u8; FILE_CHUNK_MAX];
            let mut out = Vec::new();
            let mut step = |g: &mut Outgoing, out: &mut Vec<Msg>| step_into(g, &mut buf, out);
            assert_eq!(step(&mut going, &mut out).unwrap(), Step::More, "the offer");
            assert_eq!(
                step(&mut going, &mut out).unwrap(),
                Step::Behind,
                "nothing in"
            );
            let mut came = 0;
            for m in &msgs {
                let Msg::FileChunk {
                    index,
                    offset,
                    data,
                    ..
                } = m
                else {
                    continue;
                };
                inc.push(*index, *offset, &mut data.clone()).unwrap();
                came += data.len() as u64;
                while step(&mut going, &mut out).unwrap() == Step::More {}
                assert_eq!(going.sent(), came, "as far as it is in, the end too");
            }
            assert_eq!(going.sent(), going.total());
            assert_eq!(
                step(&mut going, &mut out).unwrap(),
                Step::Behind,
                "FileDone waits for the check"
            );
            assert!(!out.iter().any(|m| matches!(m, Msg::FileDone { .. })));
            if ok {
                inc.finish(sha256).unwrap();
                feed.done();
                assert_eq!(step(&mut going, &mut out).unwrap(), Step::Done);
                assert_eq!(
                    out.last(),
                    Some(&Msg::FileDone {
                        transfer_id: 8,
                        sha256
                    })
                );
                let there = t.path().join("there");
                receive(&there, &out).unwrap();
                for (n, data) in &files {
                    let got = fs::read(target(&there.join(dir_name(8)), n)).unwrap();
                    assert_eq!(&got, data, "{n}");
                }
            } else {
                inc.abort();
                feed.fail("SHA-256 does not match");
                let e = step(&mut going, &mut out).unwrap_err();
                assert!(matches!(&e, SendError::Source(Fault::Checksum)), "{e:?}");
                assert_eq!(
                    out.last(),
                    Some(&Msg::FileOffer {
                        transfer_id: 8,
                        drag: false,
                        seq: 0,
                        files: Vec::new()
                    }),
                    "called off"
                );
            }
        }
    }

    #[test]
    fn cancelling_stops_before_the_next_piece() {
        let t = TempDir::new("cancel");
        let (paths, _) = sample(&t.path().join("src"));
        let entries = list::expand(&paths).unwrap();
        let pieces = Cell::new(0);
        let mut msgs = Vec::new();
        let r = send(
            9,
            false,
            &entries,
            &mut |m| {
                if matches!(m, Msg::FileChunk { .. }) {
                    pieces.set(pieces.get() + 1);
                }
                msgs.push(m.clone());
                Ok(())
            },
            &|| pieces.get() >= 2,
            &mut |_| {},
        );
        assert_eq!(r.unwrap(), SendEnd::Cancelled);
        assert_eq!(pieces.get(), 2);
        assert!(!msgs.iter().any(|m| matches!(m, Msg::FileDone { .. })));
    }

    #[test]
    fn a_file_that_shrank_calls_the_copy_off() {
        let t = TempDir::new("shrank");
        let (paths, _) = sample(&t.path().join("src"));
        let entries = list::expand(&paths).unwrap();
        fs::write(t.path().join("src/z.bin"), b"short").unwrap();
        let (msgs, r) = sent(&entries, 3);
        assert!(
            matches!(r, Err(SendError::Source(ref m)) if m.to_string().contains("ended at 5")),
            "{r:?}"
        );
        assert_eq!(
            msgs.last(),
            Some(&Msg::FileOffer {
                transfer_id: 3,
                drag: false,
                seq: 0,
                files: Vec::new()
            })
        );
        let r = send(
            3,
            false,
            &entries,
            &mut |_| Err("gone".into()),
            &|| false,
            &mut |_| {},
        );
        assert!(
            matches!(r, Err(SendError::Channel(ref m)) if m == "gone"),
            "{r:?}"
        );
    }

    /// A sparse file of `size` bytes, zeros but for `tail` at its end.
    fn sparse(path: &Path, size: u64, tail: &[u8]) {
        use std::io::{Seek, SeekFrom};
        let mut f = File::create(path).unwrap();
        f.set_len(size).unwrap();
        f.seek(SeekFrom::Start(size - tail.len() as u64)).unwrap();
        f.write_all(tail).unwrap();
    }

    #[test]
    fn a_file_past_4_gib_goes_out_whole_with_offsets_past_32_bits() {
        let t = TempDir::new("sparse");
        let p = t.path().join("big.bin");
        let size = (4u64 << 30) + 3 * FILE_CHUNK_MAX as u64 + 17;
        sparse(&p, size, b"tail!");
        let entries = list::expand(std::slice::from_ref(&p)).unwrap();
        assert_eq!(entries[0].size, size);
        assert_eq!(Entry::wire(&entries[0]), ("big.bin".to_owned(), size));

        let mut hash = Context::new(&SHA256);
        let (mut next, mut last_data, mut done, mut offer) = (0u64, Vec::new(), None, None);
        let mut progress = 0u64;
        let r = send(
            0x4b,
            false,
            &entries,
            &mut |m| {
                match m {
                    Msg::FileOffer { files, .. } => offer = Some(files.clone()),
                    Msg::FileChunk {
                        offset,
                        data,
                        index,
                        ..
                    } => {
                        assert_eq!((*index, *offset), (0, next));
                        next += data.len() as u64;
                        hash.update(data);
                        last_data = data.clone();
                    }
                    Msg::FileDone { sha256, .. } => done = Some(*sha256),
                    _ => {}
                }
                Ok(())
            },
            &|| false,
            &mut |sent| progress = sent,
        );
        assert_eq!(r.unwrap(), SendEnd::Done);
        assert_eq!(offer, Some(vec![("big.bin".to_owned(), size)]));
        assert_eq!((next, progress), (size, size));
        assert!(next > u64::from(u32::MAX));
        assert!(last_data.ends_with(b"tail!"));
        assert_eq!(done.unwrap().as_slice(), hash.finish().as_ref());
        println!(
            "sent {size} bytes ({}), last offset past 2^32, SHA-256 matches",
            super::super::notice::size_text(size)
        );
    }

    #[test]
    fn an_offer_past_4_gib_is_taken_and_held_to_its_sizes() {
        let t = TempDir::new("big-offer");
        let root = t.path().join("in");
        let five = 5u64 << 30;
        let mut inc = Incoming::start(&root, 7, &[("a".into(), five), ("b".into(), 3)]).unwrap();
        assert_eq!(inc.progress(), (0, five + 3));
        assert_eq!(
            fs::read(part_mark(&root.join(dir_name(7)))).unwrap(),
            mark_text()
        );
        inc.push(0, 0, &mut b"abc".to_vec()).unwrap();
        assert!(
            inc.push(0, 10, &mut b"x".to_vec())
                .unwrap_err()
                .to_string()
                .contains("out of order")
        );
        inc.abort();
        assert!(!root.join(dir_name(7)).exists());
        assert!(!part_mark(&root.join(dir_name(7))).exists());
    }

    #[test]
    fn a_long_offer_goes_in_parts_and_comes_back_whole() {
        let t = TempDir::new("parts");
        let src = t.path().join("src");
        let dir = src.join("p".repeat(200));
        fs::create_dir_all(&dir).unwrap();
        let n = 6000;
        for i in 0..n {
            fs::write(dir.join(format!("{i:05}{}", "f".repeat(200))), [i as u8]).unwrap();
        }
        let entries = list::expand(std::slice::from_ref(&src)).unwrap();
        assert_eq!(entries.len(), n + 2);
        let (msgs, r) = sent(&entries, 0x77);
        assert_eq!(r.unwrap(), SendEnd::Done);
        let parts: Vec<usize> = msgs
            .iter()
            .filter_map(|m| match m {
                Msg::FileOfferMore { .. } | Msg::FileOffer { .. } => {
                    Some(m.encode().unwrap().len())
                }
                _ => None,
            })
            .collect();
        assert!(parts.len() >= 3, "{parts:?}");
        assert!(parts.iter().all(|&p| p <= OFFER_PART + 4096), "{parts:?}");
        assert!(matches!(msgs[parts.len() - 1], Msg::FileOffer { .. }));
        assert!(
            msgs[..parts.len() - 1]
                .iter()
                .all(|m| matches!(m, Msg::FileOfferMore { .. }))
        );
        let root = t.path().join("in");
        let got = receive(&root, &msgs).unwrap();
        assert_eq!(got, vec![root.join(dir_name(0x77)).join("src")]);
        let back = root.join(dir_name(0x77)).join("src").join("p".repeat(200));
        assert_eq!(fs::read_dir(&back).unwrap().count(), n);
        assert_eq!(
            fs::read(back.join(format!("{:05}{}", 300, "f".repeat(200)))).unwrap(),
            [300u16 as u8]
        );

        // Two copies stepped in turn: the parts of their offers come
        // between each other, and each is put back together whole.
        let mut going = [
            Outgoing::new(1, false, 5, entries.clone()),
            Outgoing::new(2, true, 0, entries.clone()),
        ];
        let mut buf = vec![0u8; FILE_CHUNK_MAX];
        let mut msgs = Vec::new();
        while going.iter().any(|g| !g.offered()) {
            for g in going.iter_mut().filter(|g| !g.offered()) {
                let mut out = |m: &Msg| {
                    msgs.push(m.clone());
                    Ok(())
                };
                assert_eq!(g.step(&mut buf, &mut out).unwrap(), Step::More);
            }
        }
        let ids: Vec<u64> = msgs
            .iter()
            .map(|m| match m {
                Msg::FileOfferMore {
                    transfer_id, drag, ..
                }
                | Msg::FileOffer {
                    transfer_id, drag, ..
                } => {
                    assert_eq!(*drag, *transfer_id == 2, "every part says it");
                    *transfer_id
                }
                m => panic!("unexpected {m:?}"),
            })
            .collect();
        assert_eq!(ids[..4], [1, 2, 1, 2]);
        let wire: Vec<(String, u64)> = entries.iter().map(Entry::wire).collect();
        let mut j = Joiner::default();
        let mut whole = Vec::new();
        for m in msgs {
            match m {
                Msg::FileOfferMore {
                    transfer_id, files, ..
                } => j.more(transfer_id, files),
                Msg::FileOffer {
                    transfer_id, files, ..
                } => whole.push((transfer_id, j.join(transfer_id, files))),
                _ => unreachable!(),
            }
        }
        assert_eq!(
            whole,
            [(1, (wire.clone(), None)), (2, (wire.clone(), None))]
        );
    }

    #[test]
    fn parts_of_an_offer_are_held_to_its_limits() {
        let f = |n: &str| (n.to_owned(), 1u64);
        // The parts of copies that come between each other are put back
        // together each; an empty offer calls a copy off.
        let mut j = Joiner::default();
        j.more(1, vec![f("a")]);
        j.more(2, vec![f("b")]);
        j.more(1, vec![f("a2")]);
        assert_eq!(j.join(9, Vec::new()), (Vec::new(), None));
        assert_eq!(j.join(2, vec![f("c")]), (vec![f("b"), f("c")], None));
        assert_eq!(j.join(2, vec![f("d")]), (vec![f("d")], None));
        assert_eq!(
            j.join(1, vec![f("a3")]),
            (vec![f("a"), f("a2"), f("a3")], None)
        );
        j.more(3, vec![f("e")]);
        assert_eq!(j.join(3, Vec::new()), (Vec::new(), None));
        assert_eq!(j.join(3, vec![f("x")]), (vec![f("x")], None), "gone");
        assert_eq!((j.files, j.len, j.copies.len()), (0, 0, 0));

        // Past MAX_ENTRIES or OFFER_MAX: refused, what came let go.
        let many: Vec<(String, u64)> = (0..MAX_ENTRIES).map(|i| f(&i.to_string())).collect();
        j.more(6, many);
        assert_eq!(
            j.join(6, vec![f("x")]),
            (vec![f("x")], Some(Reason::TooMany))
        );
        j.more(7, vec![f(&"n".repeat(list::OFFER_MAX))]);
        assert_eq!((j.files, j.len), (0, 0));
        j.more(7, vec![f("y")]);
        assert_eq!(
            j.join(7, vec![f("z")]),
            (vec![f("z")], Some(Reason::ListTooLarge))
        );
        // The limits hold for what all the copies hold: the copy that goes
        // past them is refused, the one before goes on.
        let half = list::OFFER_MAX / 2;
        j.more(10, vec![f(&"n".repeat(half))]);
        j.more(11, vec![f(&"m".repeat(half))]);
        assert_eq!(
            j.join(11, vec![f("z")]),
            (vec![f("z")], Some(Reason::ListTooLarge))
        );
        let (whole, why) = j.join(10, vec![f("z")]);
        assert_eq!((whole.len(), why), (2, None));
        assert_eq!((j.files, j.len, j.copies.len()), (0, 0, 0));
        let msgs = [
            Msg::FileOfferMore {
                transfer_id: 8,
                drag: false,
                files: vec![f(&"n".repeat(list::OFFER_MAX - 20))],
            },
            Msg::FileOffer {
                transfer_id: 8,
                drag: false,
                seq: 0,
                files: vec![f("tail")],
            },
        ];
        let t = TempDir::new("over");
        assert_eq!(
            receive(t.path(), &msgs).unwrap_err(),
            Reason::ListTooLarge.to_string()
        );
    }

    #[test]
    fn offers_that_never_end_do_not_pile_up() {
        let f = |n: &str| (n.to_owned(), 1u64);
        let mut j = Joiner::default();
        for id in 0..10_000 {
            j.more(id, Vec::new());
        }
        assert_eq!(j.copies.len(), 0);
        assert_eq!(j.join(1, vec![f("a")]), (vec![f("a")], None));
        for id in 0..10_000 {
            j.more(id, vec![f("a")]);
        }
        assert_eq!(j.copies.len(), COMING_MAX);
        // One held is whole; of one let go only the end would come.
        assert_eq!(j.join(0, vec![f("b")]), (vec![f("a"), f("b")], None));
        assert_eq!(
            j.join(9_999, vec![f("b")]),
            (vec![f("b")], Some(Reason::CopiesAtOnce))
        );
        assert_eq!(j.join(9_999, Vec::new()), (Vec::new(), None));
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_in_the_place_of_a_file_is_refused_unopened() {
        let t = TempDir::new("pipe");
        let path = t.path().join("a.txt");
        fs::write(&path, b"a").unwrap();
        assert!(open_regular(&path).is_ok());
        fs::remove_file(&path).unwrap();
        assert_eq!(
            open_regular(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        let (tx, rx) = std::sync::mpsc::channel();
        let pipe = path.clone();
        std::thread::spawn(move || tx.send(open_regular(&pipe).map_err(|e| e.to_string())));
        let r = rx.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(r.expect("waits").unwrap_err(), "not a regular file");
    }
}
