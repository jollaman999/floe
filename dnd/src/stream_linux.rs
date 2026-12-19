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
//! unread for [`HOLD_MAX`] is let go of anyway. The [`Feed`], and with it
//! the copy's folder, lives as long as the mount.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::Log;
use crate::stream::{Feed, Reader};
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
/// Readers kept per file between reads.
const POOL: usize = 2;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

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

/// Unmounts the mounts in `root` and in its [`PASTE`] whose program is gone
/// (they fail with `ENOTCONN`) and removes their folders, and the empty
/// folders of mounts gone already. Those of a program still running stay.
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
        match fs::metadata(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotConnected => {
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
            Ok(m) if m.is_dir() => {
                let _ = fs::remove_dir(&path);
            }
            _ => {}
        }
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

/// Unmounts `dir` through the mount helper: lazily when `lazy`, else only
/// when nothing in it is open.
fn unmount(dir: &Path, lazy: bool) -> Result<(), NotUnmounted> {
    let bin = helper().ok_or_else(|| NotUnmounted::NoHelper("no fusermount3".into()))?;
    let mut cmd = Command::new(&bin);
    cmd.arg("-u");
    if lazy {
        cmd.arg("-z");
    }
    let out = cmd
        .arg("--")
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| NotUnmounted::NoHelper(format!("cannot run {}: {e}", bin.display())))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(NotUnmounted::Refused(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ))
    }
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

/// The files of a [`Feed`] as a [`Stream`].
struct FeedStream {
    feed: Arc<Feed>,
    entries: Vec<Entry>,
    /// Readers between reads, per entry: the next read at the offset where
    /// one ended goes on with its open file.
    idle: Mutex<HashMap<usize, Vec<Reader>>>,
    seen: Mutex<Seen>,
}

impl FeedStream {
    fn new(feed: Arc<Feed>) -> FeedStream {
        let entries: Vec<Entry> = feed
            .entries()
            .iter()
            .map(|e| Entry {
                name: e.name.clone(),
                size: e.size,
                dir: e.dir,
            })
            .collect();
        let ended = entries.iter().map(|e| e.dir || e.size == 0).collect();
        FeedStream {
            feed,
            entries,
            idle: Mutex::new(HashMap::new()),
            seen: Mutex::new(Seen {
                last: Instant::now(),
                reading: 0,
                ended,
            }),
        }
    }

    /// A reader of entry `index`, kept or new.
    fn reader(&self, index: usize) -> Result<Reader, StreamError> {
        if let Some(r) = lock(&self.idle).get_mut(&index).and_then(Vec::pop) {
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
        let size = self
            .entries
            .get(index)
            .map(|e| e.size)
            .ok_or_else(|| StreamError(format!("no entry {index}")))?;
        let mut r = self.reader(index)?;
        lock(&self.seen).reading += 1;
        let got = r.seek(SeekFrom::Start(offset)).and_then(|_| r.read(buf));
        let mut seen = lock(&self.seen);
        seen.reading -= 1;
        seen.last = Instant::now();
        if let Ok(n) = got
            && offset + n as u64 >= size
        {
            seen.ended[index] = true;
        }
        drop(seen);
        match got {
            Ok(n) => {
                let mut idle = lock(&self.idle);
                let kept = idle.entry(index).or_default();
                if kept.len() < POOL {
                    kept.push(r);
                }
                Ok(n)
            }
            Err(e) => Err(StreamError(e.to_string())),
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
        let names = paths
            .iter()
            .map(|p| {
                let name = p
                    .file_name()
                    .filter(|_| p.parent() == Some(feed.dir()))
                    .ok_or_else(|| format!("{} is not in {}", p.display(), feed.dir().display()))?;
                if feed.entries().iter().any(|e| name == e.name.as_str()) {
                    Ok(name.to_owned())
                } else {
                    Err(format!("{} is not in the copy", p.display()))
                }
            })
            .collect::<Result<Vec<OsString>, String>>()?;
        if names.is_empty() {
            return Err("no files".into());
        }
        let stream = Arc::new(FeedStream::new(feed.clone()));
        let mounted = stream_fs::mount(root, feed.id(), stream.clone())?;
        let paths = names.iter().map(|n| mounted.path().join(n)).collect();
        Ok(Mount {
            stream,
            feed,
            paths,
            mounted,
        })
    }

    /// Where the drag's entries are in the mount.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Keeps the mount until the target is done with it, on a thread of
    /// its own.
    pub fn keep(self, log: Log) {
        let dir = self.mounted.path().to_owned();
        if let Err(e) = self.spawn(TIMES, log) {
            log(format_args!(
                "cannot watch {}: {e}; unmounted",
                dir.display()
            ));
        }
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
        let failed = self.feed.wait().is_err();
        let ended = Instant::now();
        let mut retry = ended;
        let mut refused = false;
        loop {
            let now = Instant::now();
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
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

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
        }
    }

    fn folder(name: &str) -> clip::files::Entry {
        clip::files::Entry {
            name: name.into(),
            size: 0,
            dir: true,
            src: None,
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
    fn reads_give_what_came_and_end_with_an_error_when_the_copy_fails() {
        let t = TempDir::new("feed-stream");
        let feed = copy(
            &t,
            vec![folder("d"), file("d/a.bin", 200_000), file("e", 0)],
        );
        let body = data(200_000, 3);
        fs::create_dir_all(feed.dir().join("d")).unwrap();
        fs::write(feed.dir().join("d/a.bin"), &body[..1000]).unwrap();
        let s = FeedStream::new(feed.clone());
        assert_eq!(
            s.entries(),
            vec![
                Entry {
                    name: "d".into(),
                    size: 0,
                    dir: true
                },
                Entry {
                    name: "d/a.bin".into(),
                    size: 200_000,
                    dir: false
                },
                Entry {
                    name: "e".into(),
                    size: 0,
                    dir: false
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
    fn a_file_read_to_its_end_counts_once_the_copy_is_checked() {
        let t = TempDir::new("feed-stream-end");
        let feed = copy(&t, vec![file("a.bin", 300_000), file("b.bin", 10)]);
        let body = data(300_000, 0);
        fs::write(feed.dir().join("a.bin"), &body).unwrap();
        let s = FeedStream::new(feed.clone());
        let mut got = vec![0u8; body.len()];
        let mut at = 0;
        // All but the end comes out before the check.
        while at < body.len() - crate::stream::TAIL as usize {
            at += s.read_at(0, at as u64, &mut got[at..]).unwrap();
        }
        assert!(!lock(&s.seen).ended[0]);
        let checking = {
            let feed = feed.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                feed.done();
            })
        };
        while at < body.len() {
            at += s.read_at(0, at as u64, &mut got[at..]).unwrap();
        }
        checking.join().unwrap();
        assert!(got == body, "same bytes");
        assert_eq!(s.read_at(0, at as u64, &mut got[..1]).unwrap(), 0, "end");
        assert_eq!(lock(&s.seen).ended, vec![true, false]);
        assert!(lock(&s.idle).get(&0).is_some_and(|v| v.len() == 1), "kept");
    }

    #[test]
    fn a_mount_goes_when_read_or_failed_and_quiet_or_unread_long_enough() {
        let t0 = Instant::now();
        let s = |reading: usize, last_ms: u64, ended: &[bool]| Seen {
            last: t0 + Duration::from_millis(last_ms),
            reading,
            ended: ended.to_vec(),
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
        thread::sleep(Duration::from_millis(200));
        assert_eq!(cp.try_wait().unwrap(), None, "cp waits for the check");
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

    #[test]
    fn cp_fails_when_the_copy_does_not_check_out_and_an_open_file_keeps_the_mount() {
        if !can_mount() {
            return;
        }
        let t = TempDir::new("mount-bad");
        let body = data(1024 * 1024, 5);
        let feed = copy(&t, vec![file("a.bin", body.len() as u64)]);
        // Every byte is in; the check fails.
        fs::write(feed.dir().join("a.bin"), &body).unwrap();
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
        println!(
            "mounted {} {}",
            m.paths()[0].display(),
            p.paths()[0].display()
        );
        std::io::stdout().flush().unwrap();
        thread::sleep(Duration::from_secs(60));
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
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "stream_linux::tests::mount_and_wait_to_be_killed",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("FLOE_STREAM_TEST_ROOT", &root)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let up = lines.any(|l| l.is_ok_and(|l| l.contains("mounted /")));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(up, "the child mounted");
        let dir = root.join("000000000000002a");
        let pasted = root.join(PASTE).join("000000000000002a");
        for d in [&dir, &pasted] {
            assert!(mounted(d));
            assert_eq!(
                fs::metadata(d).unwrap_err().kind(),
                io::ErrorKind::NotConnected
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
}
