//! A drop that goes before its files are all in: what the drag core and a
//! sink share about the copy while it comes ([`Feed`]), and reading a file
//! of it that is still being written ([`Reader`]).
//!
//! The copy is written into `<incoming>/<id>/` in the order of its entries,
//! each file from its start to its end (see [`super`]), so what is on
//! disk of a file is the part that is in. A [`Reader`] reads that and, when
//! it runs out before the file's size, waits for more until the copy is in,
//! fails, or nothing of it came for [`super::STALL`]. A file ends for its
//! reader as soon as all of it is in, not when the whole copy is: a target
//! copying file after file (Explorer, a file manager) would otherwise get
//! no file to its end before all of the copy came, and gave up on a large
//! one (Windows fails a placeholder read after a minute). Every frame of
//! the copy is authenticated as it comes, so a byte that is in is the
//! byte sent; the SHA-256 of the whole copy, checked at its end, fails the
//! files not read to their end yet when it does not match. The folder
//! stays while a [`Feed`] of it lives ([`super::keep`]), so the target
//! can read to the end after the drag ended. A target that stops reading
//! before the end (its copy cancelled) says so with [`Feed::give_up`], and
//! the copy is called off ([`given_up`]).
//!
//! A copy can also be sent on to another peer as it comes in (the server
//! passing a client's copy to the others): its readers ([`Feed::forward`])
//! do not count as a target reading the copy, and the copy sent on ends
//! only once this one is checked.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::{Entry, Keep, STALL};

/// How often a [`Reader`] waiting for bytes looks at its file again.
const POLL: Duration = Duration::from_millis(50);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The folders of copies still coming whose target stopped reading them
/// ([`Feed::give_up`]), until [`given_up`] takes them.
static GIVEN_UP: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Whether the target reading the copy coming into `dir` stopped before
/// the end ([`Feed::give_up`]); once true, false again after.
pub fn given_up(dir: &Path) -> bool {
    let mut g = lock(&GIVEN_UP);
    match g.iter().position(|d| d == dir) {
        Some(i) => {
            g.swap_remove(i);
            true
        }
        None => false,
    }
}

/// Where the copy of a [`Feed`] is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Still coming in.
    Coming,
    /// In whole, its SHA-256 checked.
    Done,
    /// Not coming (failed, called off, or the connection ended): why.
    Failed(String),
}

struct Inner {
    state: State,
    /// When a part of the copy came last (or the feed was made).
    last: Instant,
}

/// A copy of [`Entry`]s coming into `dir`, dropped before it is all in. The
/// drag core tells it how the copy goes; a sink reads its files through
/// [`Feed::reader`] or waits for the end with [`Feed::wait`].
pub struct Feed {
    id: u64,
    dir: PathBuf,
    entries: Arc<[Entry]>,
    total: u64,
    inner: Mutex<Inner>,
    changed: Condvar,
    /// How long nothing may come before readers give up.
    stall: Duration,
    /// A target began reading the copy.
    read: AtomicBool,
    _keep: Keep,
}

impl Feed {
    /// The feed of copy `id` of `entries` coming into `dir`; keeps `dir`
    /// in place while it lives.
    pub fn new(id: u64, dir: PathBuf, entries: Arc<[Entry]>) -> Arc<Feed> {
        Feed::with_stall(id, dir, entries, STALL)
    }

    pub(crate) fn with_stall(
        id: u64,
        dir: PathBuf,
        entries: Arc<[Entry]>,
        stall: Duration,
    ) -> Arc<Feed> {
        let total = super::list::total_size(&entries);
        Arc::new(Feed {
            id,
            _keep: super::keep(&dir),
            dir,
            entries,
            total,
            inner: Mutex::new(Inner {
                state: State::Coming,
                last: Instant::now(),
            }),
            changed: Condvar::new(),
            stall,
            read: AtomicBool::new(false),
        })
    }

    /// The copy id.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The folder the copy comes into, `<incoming>/<id>`.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Every file and folder of the copy, parents before what is in them;
    /// names are relative to [`Feed::dir`] with `/` between parts.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Bytes in all.
    pub fn total(&self) -> u64 {
        self.total
    }

    /// Where entry `e` is (or will be) on disk.
    pub fn path(&self, e: &Entry) -> PathBuf {
        let mut p = self.dir.clone();
        p.extend(e.name.split('/'));
        p
    }

    pub fn state(&self) -> State {
        lock(&self.inner).state.clone()
    }

    /// Waits until the copy is in (`Ok`) or not coming (`Err` with why).
    /// Gives up when nothing of it came for [`super::STALL`].
    pub fn wait(&self) -> Result<(), String> {
        let mut g = lock(&self.inner);
        loop {
            match &g.state {
                State::Done => return Ok(()),
                State::Failed(why) => return Err(why.clone()),
                State::Coming if g.last.elapsed() >= self.stall => {
                    return Err(self.stalled_text());
                }
                State::Coming => {}
            }
            g = self
                .changed
                .wait_timeout(g, POLL)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// A reader of file entry `index` from its start. A target taking one
    /// begins reading the copy ([`Feed::reading`]).
    pub fn reader(self: &Arc<Self>, index: usize) -> io::Result<Reader> {
        let r = self.reader_of(index)?;
        self.read_begins();
        Ok(r)
    }

    /// A reader of file entry `index` from its start for sending the copy
    /// on as it comes ([`super::Outgoing::fed`]), which ends only once this
    /// one is checked. Not a target reading the copy.
    pub fn forward(self: &Arc<Self>, index: usize) -> io::Result<Reader> {
        self.reader_of(index)
    }

    /// A reader of file entry `index` from its start.
    fn reader_of(self: &Arc<Self>, index: usize) -> io::Result<Reader> {
        match self.entries.get(index) {
            Some(e) if !e.dir => Ok(Reader {
                feed: self.clone(),
                path: self.path(e),
                size: e.size,
                pos: 0,
                file: None,
            }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("entry {index} of copy {:016x} is not a file", self.id),
            )),
        }
    }

    /// Whether all of file entry `index` is in (on disk to its size).
    pub fn file_in(&self, index: usize) -> bool {
        match self.entries.get(index) {
            Some(e) if !e.dir => std::fs::metadata(self.path(e)).is_ok_and(|m| m.len() >= e.size),
            _ => false,
        }
    }

    /// Whether file entry `index` is done with: all of it in, given its time
    /// and closed. The copy is written file after file, so it is once the
    /// next one was made, or the copy is in. None is of a copy not coming.
    pub fn file_done(&self, index: usize) -> bool {
        let entries = self.entries.get(index..).unwrap_or_default();
        let mut files = entries.iter().filter(|e| !e.dir);
        if entries.first().is_none_or(|e| e.dir) {
            return false;
        }
        match self.state() {
            State::Done => true,
            State::Failed(_) => false,
            State::Coming => files
                .nth(1)
                .is_some_and(|e| std::fs::symlink_metadata(self.path(e)).is_ok()),
        }
    }

    /// A target began reading the copy: took a [`Feed::reader`], or said it
    /// is about to (a background copy starting).
    pub fn read_begins(&self) {
        self.read.store(true, Ordering::SeqCst);
    }

    /// Whether a target began reading the copy.
    pub fn reading(&self) -> bool {
        self.read.load(Ordering::SeqCst)
    }

    /// The target reading the copy stopped before the end (the user
    /// cancelled its copy): the copy, still coming, is to be called off
    /// ([`given_up`]). Nothing when it is not coming any more.
    pub fn give_up(&self) {
        if lock(&self.inner).state != State::Coming {
            return;
        }
        let mut g = lock(&GIVEN_UP);
        if !g.iter().any(|d| d == &self.dir) {
            g.push(self.dir.clone());
        }
    }

    /// A part of the copy came. The drag core calls it.
    pub fn progress(&self) {
        lock(&self.inner).last = Instant::now();
        self.changed.notify_all();
    }

    /// The copy is in and checked. The drag core calls it.
    pub fn done(&self) {
        self.set(State::Done);
    }

    /// The copy is not coming. The drag core calls it.
    pub fn fail(&self, why: &str) {
        self.set(State::Failed(why.to_owned()));
    }

    fn set(&self, state: State) {
        let mut g = lock(&self.inner);
        if g.state == State::Coming {
            g.state = state;
        }
        drop(g);
        self.changed.notify_all();
    }

    /// Whether the copy is in and checked, without waiting: false while it
    /// comes; an error when it is not coming, or sent nothing for too long.
    pub fn checked(&self) -> io::Result<bool> {
        let g = lock(&self.inner);
        match &g.state {
            State::Done => Ok(true),
            State::Failed(why) => Err(io::Error::other(why.clone())),
            State::Coming => self.stalled(&g).map(|()| false),
        }
    }

    /// Waits up to [`POLL`] for the copy to move on. Errors when nothing of
    /// it came for too long.
    fn wait_more(&self) -> io::Result<()> {
        let g = lock(&self.inner);
        self.stalled(&g)?;
        let _g = self
            .changed
            .wait_timeout(g, POLL)
            .unwrap_or_else(|e| e.into_inner());
        Ok(())
    }

    /// An error when the copy, still coming, sent nothing for too long.
    fn stalled(&self, g: &Inner) -> io::Result<()> {
        if g.state == State::Coming && g.last.elapsed() >= self.stall {
            return Err(io::Error::new(io::ErrorKind::TimedOut, self.stalled_text()));
        }
        Ok(())
    }

    fn stalled_text(&self) -> String {
        format!(
            "no part of copy {:016x} came for {} s",
            self.id,
            self.stall.as_secs()
        )
    }
}

/// Reads one file of a [`Feed`] while it is written: see the module comment.
pub struct Reader {
    feed: Arc<Feed>,
    path: PathBuf,
    size: u64,
    pos: u64,
    file: Option<File>,
}

impl Reader {
    /// The size the file will have.
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads what is on disk at `pos`, 0 when nothing is yet (the file may
    /// not exist yet either).
    fn read_some(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.file.is_none() {
            match File::open(&self.path) {
                Ok(mut f) => {
                    f.seek(SeekFrom::Start(self.pos))?;
                    self.file = Some(f);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
                Err(e) => return Err(e),
            }
        }
        match &mut self.file {
            Some(f) => f.read(buf),
            None => Ok(0),
        }
    }
}

impl Reader {
    /// [`Read::read`] without waiting: `None` when the next bytes are not
    /// in yet, to be asked again a little later. The end of a file goes as
    /// soon as all of it was read. Errors as `read` does, also when nothing
    /// of the copy came for too long.
    pub fn read_now(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        if buf.is_empty() || self.pos >= self.size {
            return Ok(Some(0));
        }
        // Looked at before reading: a copy in before the read below has
        // all its bytes on disk.
        let state = self.feed.state();
        if let State::Failed(why) = state {
            return Err(io::Error::other(why));
        }
        let done = state == State::Done;
        let want = (self.size - self.pos).min(buf.len() as u64) as usize;
        let n = if want > 0 {
            self.read_some(&mut buf[..want])?
        } else {
            0
        };
        if n > 0 {
            self.pos += n as u64;
            return Ok(Some(n));
        }
        if done {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "{} ends at {} of {} bytes",
                    self.path.display(),
                    self.pos,
                    self.size
                ),
            ));
        }
        self.feed.stalled(&lock(&self.feed.inner))?;
        Ok(None)
    }
}

impl Reader {
    /// [`Read::read`] that waits only while `wanted()` says the bytes are
    /// still wanted: once it says they are not (the program that asked for
    /// them is gone), an error. A read waits for bytes of the file still
    /// coming, and one nobody waits for any more is not to hold up the file
    /// meanwhile.
    pub fn read_while(&mut self, buf: &mut [u8], wanted: impl Fn() -> bool) -> io::Result<usize> {
        loop {
            if let Some(n) = self.read_now(buf)? {
                return Ok(n);
            }
            if !wanted() {
                return Err(io::Error::other(format!(
                    "nobody waits for {} at {} any more",
                    self.path.display(),
                    self.pos
                )));
            }
            self.feed.wait_more()?;
        }
    }
}

impl Read for Reader {
    /// Blocks until at least one byte is in; the end of the file once all
    /// of it was read.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_while(buf, || true)
    }
}

impl Seek for Reader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let base = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => self.size.checked_add_signed(d),
        };
        let Some(pos) = base else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before the start",
            ));
        };
        self.pos = pos;
        if let Some(f) = &mut self.file {
            f.seek(SeekFrom::Start(pos))?;
        }
        Ok(pos)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    /// A folder removed again when dropped.
    pub(crate) struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> TempDir {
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

    pub(crate) fn file(name: &str, size: u64) -> Entry {
        Entry {
            name: name.into(),
            size,
            dir: false,
            src: None,
            meta: Default::default(),
        }
    }

    pub(crate) fn folder(name: &str) -> Entry {
        Entry {
            name: name.into(),
            size: 0,
            dir: true,
            src: None,
            meta: Default::default(),
        }
    }

    const WAIT: Duration = Duration::from_secs(60);

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn a_file_is_done_with_once_the_next_one_is_made_or_the_copy_is_in() {
        let t = TempDir::new("feed-file-done");
        let dir = t.0.join("1");
        let entries = vec![file("a", 1), folder("d"), file("d/b", 1), folder("e")];
        let f = Feed::new(1, dir.clone(), Arc::from(entries));
        let done = || (0..5).map(|i| f.file_done(i)).collect::<Vec<_>>();
        fs::create_dir_all(dir.join("d")).unwrap();
        fs::write(dir.join("a"), "x").unwrap();
        assert!(f.file_in(0), "all of it, but maybe not its time");
        assert_eq!(done(), [false; 5]);
        fs::write(dir.join("d/b"), "x").unwrap();
        assert_eq!(done(), [true, false, false, false, false]);
        f.done();
        assert_eq!(done(), [true, false, true, false, false]);
        let entries = vec![file("a", 1), file("d/b", 1)];
        let f = Feed::new(1, dir, Arc::from(entries));
        assert!(f.file_done(0));
        f.fail("called off");
        assert!(!f.file_done(0));
    }

    #[test]
    fn a_file_still_being_written_is_read_to_its_end() {
        let t = TempDir::new("stream");
        let dir = t.0.join("000000000000002a");
        fs::create_dir_all(dir.join("d")).unwrap();
        let body = data(300_000);
        let entries: Arc<[Entry]> = Arc::from(vec![
            folder("d"),
            file("d/big.bin", body.len() as u64),
            file("empty", 0),
        ]);
        let feed = Feed::new(42, dir.clone(), entries);
        assert_eq!(feed.total(), body.len() as u64);
        assert!(feed.reader(0).is_err(), "a folder");
        assert!(!feed.reading(), "nothing read yet");
        let mut r = feed.reader(1).unwrap();
        assert!(feed.reading(), "a file taken");
        assert_eq!(r.path(), dir.join("d").join("big.bin"));

        // The file appears only after the reader started, and comes in
        // pieces with pauses between them.
        let writer = {
            let (feed, path, body) = (feed.clone(), r.path().to_path_buf(), body.clone());
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(80));
                let mut f = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .unwrap();
                for piece in body.chunks(70_000) {
                    f.write_all(piece).unwrap();
                    feed.progress();
                    thread::sleep(Duration::from_millis(30));
                }
                feed.done();
            })
        };
        let mut got = Vec::new();
        let started = Instant::now();
        r.read_to_end(&mut got).unwrap();
        assert!(started.elapsed() < WAIT);
        writer.join().unwrap();
        assert_eq!(got.len(), body.len());
        assert!(got == body, "same bytes");
        assert_eq!(feed.wait(), Ok(()));

        let mut empty = feed.reader(2).unwrap();
        assert_eq!(empty.read(&mut [0u8; 8]).unwrap(), 0, "nothing to wait for");

        // Seeking back reads the same bytes again.
        r.seek(SeekFrom::Start(299_990)).unwrap();
        let mut tail = Vec::new();
        r.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, body[299_990..]);
        assert!(r.seek(SeekFrom::Current(-400_000)).is_err());
    }

    #[test]
    fn a_target_giving_up_a_copy_still_coming_is_told_once() {
        let t = TempDir::new("stream-give-up");
        let dir = t.0.join("000000000000002a");
        let feed = Feed::new(42, dir.clone(), Arc::from(vec![file("a.bin", 4)]));
        assert!(!given_up(&dir));
        feed.give_up();
        feed.give_up();
        assert!(!given_up(&t.0.join("000000000000002b")), "another copy");
        assert!(given_up(&dir));
        assert!(!given_up(&dir), "once");
        feed.done();
        feed.give_up();
        assert!(!given_up(&dir), "in already: nothing to call off");
    }

    #[test]
    fn a_failed_copy_ends_the_read_with_an_error() {
        let t = TempDir::new("stream-fail");
        let dir = t.0.join("000000000000002a");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.bin"), data(1000)).unwrap();
        let entries: Arc<[Entry]> = Arc::from(vec![file("a.bin", 200_000)]);
        let feed = Feed::new(42, dir, entries);
        let mut r = feed.reader(0).unwrap();
        let mut buf = vec![0u8; 5000];
        assert_eq!(r.read(&mut buf).unwrap(), 1000, "what is in");
        let failing = {
            let feed = feed.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                feed.fail("called off");
            })
        };
        let e = r.read(&mut buf).unwrap_err();
        failing.join().unwrap();
        assert_eq!(e.to_string(), "called off");
        assert_eq!(feed.wait(), Err("called off".into()));
        feed.done();
        assert_eq!(
            feed.state(),
            State::Failed("called off".into()),
            "ends once"
        );
    }

    #[test]
    fn a_file_ends_as_soon_as_all_of_it_is_in_not_when_the_copy_is() {
        let t = TempDir::new("stream-end");
        let dir = t.0.join("000000000000002a");
        fs::create_dir_all(&dir).unwrap();
        let body = data(300_000);
        // Every byte of the first file is on disk; the second is half in,
        // and the check of the copy is still to come.
        fs::write(dir.join("a.bin"), &body).unwrap();
        fs::write(dir.join("b.bin"), &body[..1000]).unwrap();
        let entries = vec![
            file("a.bin", body.len() as u64),
            file("b.bin", body.len() as u64),
        ];
        let feed = Feed::new(42, dir, Arc::from(entries));
        let started = Instant::now();
        let mut got = Vec::new();
        feed.reader(0).unwrap().read_to_end(&mut got).unwrap();
        assert!(got == body, "read whole");
        assert!(started.elapsed() < Duration::from_secs(1), "did not wait");
        assert_eq!(feed.state(), State::Coming);
        // The copy failing then (its SHA-256 does not match) fails the
        // file not in yet.
        let mut b = feed.reader(1).unwrap();
        let mut buf = vec![0u8; body.len()];
        assert_eq!(b.read(&mut buf).unwrap(), 1000);
        let failing = {
            let feed = feed.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(150));
                feed.fail("SHA-256 does not match");
            })
        };
        let e = b.read(&mut buf).unwrap_err();
        failing.join().unwrap();
        assert_eq!(e.to_string(), "SHA-256 does not match");
    }

    #[test]
    fn an_empty_file_ends_at_once() {
        let t = TempDir::new("stream-empty");
        let dir = t.0.join("000000000000002a");
        fs::create_dir_all(&dir).unwrap();
        let feed = Feed::new(42, dir, Arc::from(vec![file("empty", 0)]));
        let started = Instant::now();
        assert_eq!(feed.reader(0).unwrap().read(&mut [0u8; 8]).unwrap(), 0);
        assert!(started.elapsed() < Duration::from_secs(1), "did not wait");
        assert_eq!(feed.state(), State::Coming);
    }

    #[test]
    fn a_read_nobody_waits_for_any_more_ends_at_once() {
        let t = TempDir::new("stream-unwanted");
        let dir = t.0.join("000000000000002a");
        fs::create_dir_all(&dir).unwrap();
        let body = data(200_000);
        fs::write(dir.join("a.bin"), &body[..1000]).unwrap();
        let feed = Feed::new(
            42,
            dir.clone(),
            Arc::from(vec![file("a.bin", body.len() as u64)]),
        );
        let mut r = feed.reader(0).unwrap();
        let mut buf = vec![0u8; body.len()];
        // What is in is read whether wanted or not.
        assert_eq!(r.read_while(&mut buf, || false).unwrap(), 1000);
        // The rest waits for its bytes while wanted, and not once it is not.
        let wanted = AtomicU64::new(3);
        let started = Instant::now();
        let e = r
            .read_while(&mut buf, || wanted.fetch_sub(1, Ordering::Relaxed) > 1)
            .unwrap_err();
        assert!(started.elapsed() < POLL * 20, "{:?}", started.elapsed());
        assert_eq!(wanted.load(Ordering::Relaxed), 0, "asked once per look");
        assert!(e.to_string().contains("nobody waits"), "{e}");
        assert_eq!(feed.state(), State::Coming, "the copy goes on");
        fs::write(dir.join("a.bin"), &body).unwrap();
        assert_eq!(r.read(&mut buf).unwrap(), body.len() - 1000, "read again");
    }

    #[test]
    fn a_file_short_of_its_size_at_the_end_is_an_error() {
        let t = TempDir::new("stream-short");
        let dir = t.0.join("000000000000002a");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.bin"), data(10)).unwrap();
        let feed = Feed::new(42, dir, Arc::from(vec![file("a.bin", 20)]));
        feed.done();
        let mut got = Vec::new();
        let e = feed.reader(0).unwrap().read_to_end(&mut got).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(got.len(), 10);
    }

    #[test]
    fn a_copy_that_stops_coming_gives_up_after_the_stall() {
        let t = TempDir::new("stream-stall");
        let dir = t.0.join("000000000000002a");
        fs::create_dir_all(&dir).unwrap();
        let stall = Duration::from_millis(200);
        let feed = Feed::with_stall(42, dir, Arc::from(vec![file("a.bin", 20)]), stall);
        let started = Instant::now();
        let e = feed.reader(0).unwrap().read(&mut [0u8; 20]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= stall);
        assert!(feed.wait().is_err());
    }

    #[test]
    fn the_folder_stays_while_a_feed_of_it_lives() {
        let t = TempDir::new("stream-keep");
        let wire = [("a.bin".to_string(), 1)];
        let coming = crate::files::Incoming::start(&t.0, 42, &wire).unwrap();
        let dir = t.0.join("000000000000002a");
        let feed = Feed::new(42, dir.clone(), Arc::from(vec![file("a.bin", 1)]));
        crate::files::Incoming::start(&t.0, 43, &wire)
            .unwrap()
            .abort();
        assert!(!t.0.join("000000000000002b").exists(), "others go");
        // The copy failing removes its folder.
        coming.abort();
        assert!(dir.exists(), "kept");
        let r = feed.reader(0).unwrap();
        drop(feed);
        assert!(dir.exists(), "the reader holds the feed");
        drop(r);
        let deadline = Instant::now() + WAIT;
        while dir.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!dir.exists(), "removed once let go");
    }
}
