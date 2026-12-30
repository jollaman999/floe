//! Files still on their way, shown as real files: a read-only FUSE file
//! system under `<root>/<id>/` (Linux).
//!
//! Every entry has its full size from the start. A read returns the bytes
//! that have come and waits for those that have not; a [`Stream`] that fails
//! fails the read with `EIO`, so a program copying out of it stops with an
//! error rather than a short file. Each open file has a thread of its own
//! that waits for its reads, so one file waiting holds up neither the
//! listing nor the reads of another. The stream hears of every open and
//! close of a file, and of how far the reads through it went
//! ([`Stream::opened`], [`Stream::released`]).
//!
//! A read whose program is gone stops waiting ([`gone`]): the kernel reads
//! ahead for a program, and a read of a file still coming waits for its
//! bytes. Until it ends, the kernel holds the pages it reads into, and with
//! them every open of the file (which drops the pages it has of the file)
//! and the close of the descriptor the program had.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, SystemTime};

use clip::files::meta::{self, FileMeta};
use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, MountOption, OpenAccMode, OpenFlags, ReplyAttr, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, Request,
};

/// How long the kernel keeps names and attributes: they do not change, but
/// for whether a file may be run (see [`Fs::ttl`]).
const TTL: Duration = Duration::from_secs(3600);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One entry of what comes in: a file, or a folder when `dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative path with `/` between parts.
    pub name: String,
    /// Full size of the file, whatever has come of it so far.
    pub size: u64,
    pub dir: bool,
    /// When it was changed last, and whether it may be run.
    pub meta: FileMeta,
}

/// Why the bytes of an entry will not come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamError(pub String);

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The files of a copy that is coming in.
pub trait Stream: Send + Sync {
    /// The entries, in the order they are offered. Asked once, at mount.
    fn entries(&self) -> Vec<Entry>;

    /// Reads the file `entries()[index]` at `offset` into `buf`: as many
    /// bytes as have come, at least one, waiting for one when none has.
    /// `Ok(0)` only at the end of the file. An error when the bytes will not
    /// come (the copy failed or was called off, or did not check out); it
    /// is to end a read that waits, too.
    fn read_at(&self, index: usize, offset: u64, buf: &mut [u8]) -> Result<usize, StreamError>;

    /// [`Stream::read_at`] that waits only while `wanted()`: once it says
    /// the bytes are not wanted any more, an error.
    fn read_at_while(
        &self,
        index: usize,
        offset: u64,
        buf: &mut [u8],
        wanted: &dyn Fn() -> bool,
    ) -> Result<usize, StreamError> {
        let _ = wanted;
        self.read_at(index, offset, buf)
    }

    /// Whether the copy is in whole and checked: until then no file of it
    /// may be run.
    fn checked(&self) -> bool {
        false
    }

    /// The file `entries()[index]` was opened.
    fn opened(&self, index: usize) {
        let _ = index;
    }

    /// A handle of the file `entries()[index]` was closed (every
    /// descriptor of it); the reads through it gave the file's bytes up to
    /// `reach`, the furthest one ended.
    fn released(&self, index: usize, reach: u64) {
        let _ = (index, reach);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File { index: usize, size: u64 },
}

/// A file or folder of the tree; its inode is its place in `Tree::nodes` plus one.
#[derive(Debug)]
struct Node {
    name: OsString,
    parent: u64,
    kind: Kind,
    meta: FileMeta,
    children: Vec<u64>,
    /// The children by name.
    by_name: HashMap<OsString, u64>,
}

/// The entries as a tree of inodes; inode 1 is the mount's own folder.
#[derive(Debug)]
struct Tree {
    nodes: Vec<Node>,
}

impl Tree {
    /// Builds the tree of `entries`. Folders that are not listed but hold
    /// a listed entry are made up; a name with an empty, `.` or `..` part,
    /// or one listed twice, is refused.
    fn build(entries: &[Entry]) -> Result<Tree, String> {
        let mut tree = Tree {
            nodes: vec![Node {
                name: OsString::new(),
                parent: INodeNo::ROOT.0,
                kind: Kind::Dir,
                meta: FileMeta::default(),
                children: Vec::new(),
                by_name: HashMap::new(),
            }],
        };
        for (index, e) in entries.iter().enumerate() {
            let parts: Vec<&str> = e.name.split('/').collect();
            if let Some(p) = parts
                .iter()
                .find(|p| p.is_empty() || **p == "." || **p == ".." || p.contains('\0'))
            {
                return Err(format!("{:?}: part {p:?} not allowed", e.name));
            }
            let (last, dirs) = parts.split_last().expect("split gives one part at least");
            let mut parent = INodeNo::ROOT.0;
            for part in dirs {
                parent = tree.dir_in(parent, part, &e.name)?;
            }
            let ino = if e.dir {
                tree.dir_in(parent, last, &e.name)?
            } else {
                if tree.child(parent, OsStr::new(last)).is_some() {
                    return Err(format!("{:?} listed twice", e.name));
                }
                tree.add(
                    parent,
                    last,
                    Kind::File {
                        index,
                        size: e.size,
                    },
                )
            };
            tree.nodes[ino as usize - 1].meta = e.meta;
        }
        Ok(tree)
    }

    /// The folder `name` in `parent`, made if missing.
    fn dir_in(&mut self, parent: u64, name: &str, full: &str) -> Result<u64, String> {
        match self.child(parent, OsStr::new(name)) {
            Some(ino) if self.node(ino).map(|n| n.kind) == Some(Kind::Dir) => Ok(ino),
            Some(_) => Err(format!("{full:?}: {name:?} is a file")),
            None => Ok(self.add(parent, name, Kind::Dir)),
        }
    }

    fn add(&mut self, parent: u64, name: &str, kind: Kind) -> u64 {
        self.nodes.push(Node {
            name: name.into(),
            parent,
            kind,
            meta: FileMeta::default(),
            children: Vec::new(),
            by_name: HashMap::new(),
        });
        let ino = self.nodes.len() as u64;
        let p = &mut self.nodes[parent as usize - 1];
        p.children.push(ino);
        p.by_name.insert(name.into(), ino);
        ino
    }

    fn node(&self, ino: u64) -> Option<&Node> {
        let i = usize::try_from(ino).ok()?.checked_sub(1)?;
        self.nodes.get(i)
    }

    fn child(&self, parent: u64, name: &OsStr) -> Option<u64> {
        self.node(parent)?.by_name.get(name).copied()
    }

    /// The listing of the folder `node` (inode `ino`) from its place `from`
    /// on, `.` and `..` first: each entry's place, inode and name.
    fn listed<'a>(
        &'a self,
        ino: u64,
        node: &'a Node,
        from: u64,
    ) -> impl Iterator<Item = (u64, (u64, &'a OsStr))> {
        let dots = [(ino, OsStr::new(".")), (node.parent, OsStr::new(".."))];
        let from = usize::try_from(from).unwrap_or(usize::MAX);
        let children = node.children.get(from.saturating_sub(dots.len())..);
        let children = children.unwrap_or_default().iter();
        let named = children.filter_map(|&c| Some((c, self.node(c)?.name.as_os_str())));
        (from as u64..).zip(dots.into_iter().skip(from).chain(named))
    }
}

/// Reads `len` bytes of entry `index` (of `size` bytes) at `offset`, fewer
/// only at the end of the file, waiting for them while `wanted()`. A stream
/// that ends before `size` is an error: the kernel would fill the rest with
/// zeroes.
fn fill(
    stream: &dyn Stream,
    index: usize,
    size: u64,
    offset: u64,
    len: u32,
    wanted: &dyn Fn() -> bool,
) -> Result<Vec<u8>, StreamError> {
    if offset >= size {
        return Ok(Vec::new());
    }
    let want = (size - offset).min(u64::from(len)) as usize;
    let mut buf = vec![0; want];
    let mut got = 0;
    while got < want {
        let n = stream.read_at_while(index, offset + got as u64, &mut buf[got..], wanted)?;
        if n == 0 {
            return Err(StreamError(format!(
                "entry {index} ended at {} of {size} bytes",
                offset + got as u64
            )));
        }
        got += n.min(want - got);
    }
    Ok(buf)
}

/// A read for the thread of an open file.
struct Job {
    index: usize,
    size: u64,
    offset: u64,
    len: u32,
    /// The process the read is for, as the kernel said (0: not said).
    pid: u32,
    reply: ReplyData,
}

/// Whether the process `pid` a read is for is gone: ended, or ending (a
/// zombie, whose descriptors are closed). Not known (0, or `/proc` not
/// readable for another reason): not gone.
fn gone(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    const ESRCH: i32 = 3;
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        // The state follows the name, which is in parentheses and may hold
        // any character.
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.trim_start().chars().next())
            .is_some_and(|state| matches!(state, 'Z' | 'X')),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(ESRCH),
    }
}

/// An open file: the thread that serves its reads, and how far into the
/// file the reads it gave went.
struct Handle {
    index: usize,
    reads: Sender<Job>,
    reach: Arc<AtomicU64>,
}

struct Fs {
    tree: Tree,
    stream: Arc<dyn Stream>,
    uid: u32,
    gid: u32,
    time: SystemTime,
    next_fh: AtomicU64,
    /// Each open file; its thread ends when its handle is released.
    open: Mutex<HashMap<u64, Handle>>,
}

impl Fs {
    /// How long the kernel keeps what [`Fs::attr`] says of `ino`: not at all
    /// while a file that may be run at its source may not be yet.
    fn ttl(&self, ino: u64) -> Duration {
        let exec = |n: &Node| n.meta.exec == Some(true);
        if self.tree.node(ino).is_some_and(exec) && !self.stream.checked() {
            Duration::ZERO
        } else {
            TTL
        }
    }

    fn attr(&self, ino: u64) -> Option<FileAttr> {
        let node = self.tree.node(ino)?;
        let (kind, size, perm, nlink) = match node.kind {
            Kind::Dir => (FileType::Directory, 0, 0o755, 2),
            Kind::File { size, .. } => {
                let exec = node.meta.exec == Some(true) && self.stream.checked();
                let mode = if exec { meta::runnable(0o644) } else { 0o644 };
                (FileType::RegularFile, size, mode as u16, 1)
            }
        };
        Some(FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: self.time,
            mtime: meta::modified(&node.meta).unwrap_or(self.time),
            ctime: self.time,
            crtime: self.time,
            kind,
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }

    /// Starts the thread that serves the reads of one open file; it
    /// moves `reach` on to the end of every read it gives.
    fn reader(&self, reach: Arc<AtomicU64>) -> std::io::Result<Sender<Job>> {
        let (tx, rx) = mpsc::channel::<Job>();
        let stream = self.stream.clone();
        thread::Builder::new()
            .name("stream-fs-read".into())
            .spawn(move || {
                for job in rx {
                    let wanted = || !gone(job.pid);
                    match fill(&*stream, job.index, job.size, job.offset, job.len, &wanted) {
                        Ok(data) => {
                            reach.fetch_max(job.offset + data.len() as u64, Ordering::Relaxed);
                            job.reply.data(&data);
                        }
                        Err(_) => job.reply.error(Errno::EIO),
                    }
                }
            })?;
        Ok(tx)
    }
}

impl Filesystem for Fs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.tree.node(parent.0).map(|n| n.kind) {
            None => return reply.error(Errno::ENOENT),
            Some(Kind::File { .. }) => return reply.error(Errno::ENOTDIR),
            Some(Kind::Dir) => {}
        }
        // Asked before what `attr` says, which may change in between.
        let child = self.tree.child(parent.0, name);
        let ttl = child.map_or(TTL, |ino| self.ttl(ino));
        match child.and_then(|ino| self.attr(ino)) {
            Some(attr) => reply.entry(&ttl, &attr, Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let ttl = self.ttl(ino.0);
        match self.attr(ino.0) {
            Some(attr) => reply.attr(&ttl, &attr),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        let index = match self.tree.node(ino.0).map(|n| n.kind) {
            None => return reply.error(Errno::ENOENT),
            Some(Kind::Dir) => return reply.error(Errno::EISDIR),
            Some(Kind::File { index, .. }) => index,
        };
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            return reply.error(Errno::EROFS);
        }
        let reach = Arc::new(AtomicU64::new(0));
        let Ok(reads) = self.reader(reach.clone()) else {
            return reply.error(Errno::EIO);
        };
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        lock(&self.open).insert(
            fh,
            Handle {
                index,
                reads,
                reach,
            },
        );
        self.stream.opened(index);
        reply.opened(FileHandle(fh), FopenFlags::empty());
    }

    fn read(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Some(Kind::File { index, size: len }) = self.tree.node(ino.0).map(|n| n.kind) else {
            return reply.error(Errno::EISDIR);
        };
        let Some(tx) = lock(&self.open).get(&fh.0).map(|h| h.reads.clone()) else {
            return reply.error(Errno::EBADF);
        };
        let job = Job {
            index,
            size: len,
            offset,
            len: size,
            pid: req.pid(),
            reply,
        };
        if let Err(mpsc::SendError(job)) = tx.send(job) {
            job.reply.error(Errno::EIO);
        }
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let handle = lock(&self.open).remove(&fh.0);
        reply.ok();
        if let Some(h) = handle {
            self.stream
                .released(h.index, h.reach.load(Ordering::Relaxed));
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let Some(node) = self.tree.node(ino.0) else {
            return reply.error(Errno::ENOENT);
        };
        if node.kind != Kind::Dir {
            return reply.error(Errno::ENOTDIR);
        }
        // Asked for a page at a time: only what is on this one is looked at.
        for (i, (ino, name)) in self.tree.listed(ino.0, node, offset) {
            let kind = match self.tree.node(ino).map(|n| n.kind) {
                Some(Kind::File { .. }) => FileType::RegularFile,
                _ => FileType::Directory,
            };
            if reply.add(INodeNo(ino), i + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }
}

/// A mounted stream; dropping it unmounts it and removes its folder.
pub struct Mounted {
    session: Option<BackgroundSession>,
    dir: PathBuf,
}

impl Mounted {
    /// The folder the entries are in: `<root>/<id>`.
    pub fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        drop(self.session.take());
        let _ = fs::remove_dir(&self.dir);
    }
}

/// Mounts `stream` on `<root>/<id as 16 hex digits>/`, made if missing: its
/// entries as read-only files and folders of their full sizes, for the user
/// running this alone. Their modes say writable (0644, 0755), so that a copy
/// that keeps them is, and that a file may be run once the copy is checked
/// if it may at its source; the mount itself takes no writes and runs
/// nothing.
pub fn mount(root: &Path, id: u64, stream: Arc<dyn Stream>) -> Result<Mounted, String> {
    let tree = Tree::build(&stream.entries())?;
    let dir = root.join(format!("{id:016x}"));
    fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    let meta = fs::metadata(&dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    let fs = Fs {
        tree,
        stream,
        uid: meta.uid(),
        gid: meta.gid(),
        time: SystemTime::now(),
        next_fh: AtomicU64::new(1),
        open: Mutex::new(HashMap::new()),
    };
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::RO,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::FSName("floe".into()),
        MountOption::Subtype("floe".into()),
    ];
    let mounting = proto::child::mounting();
    let session = fuser::spawn_mount(fs, &dir, &config);
    drop(mounting);
    match session {
        Ok(session) => Ok(Mounted {
            session: Some(session),
            dir,
        }),
        Err(e) => {
            let _ = fs::remove_dir(&dir);
            Err(format!("cannot mount {}: {e}", dir.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::sync::Condvar;
    use std::time::Instant;

    fn entry(name: &str, size: u64, dir: bool) -> Entry {
        Entry {
            name: name.into(),
            size,
            dir,
            meta: FileMeta::default(),
        }
    }

    fn byte(index: usize, at: u64) -> u8 {
        (at.wrapping_mul(31).wrapping_add(index as u64 * 7) % 251) as u8
    }

    fn content(index: usize, size: u64) -> Vec<u8> {
        (0..size).map(|at| byte(index, at)).collect()
    }

    /// How much of each file has come, and whether the copy failed.
    #[derive(Default)]
    struct State {
        come: Vec<u64>,
        failed: bool,
    }

    /// Hands out the bytes of `content` as a feeder makes them come.
    struct FakeStream {
        entries: Vec<Entry>,
        state: Mutex<State>,
        changed: Condvar,
        /// Opens (`None`) and closes (with how far reads went), by entry.
        opens: Mutex<Vec<(usize, Option<u64>)>>,
    }

    impl FakeStream {
        fn new(entries: Vec<Entry>) -> Arc<FakeStream> {
            let come = vec![0; entries.len()];
            Arc::new(FakeStream {
                entries,
                state: Mutex::new(State {
                    come,
                    failed: false,
                }),
                changed: Condvar::new(),
                opens: Mutex::new(Vec::new()),
            })
        }

        fn set(&self, index: usize, come: u64) {
            lock(&self.state).come[index] = come;
            self.changed.notify_all();
        }

        fn fail(&self) {
            lock(&self.state).failed = true;
            self.changed.notify_all();
        }

        fn come(&self, index: usize) -> u64 {
            lock(&self.state).come[index]
        }

        /// Makes entry `index` come in ten steps over half a second, or
        /// fail after `fail_after` steps.
        fn feed(
            self: &Arc<Self>,
            index: usize,
            fail_after: Option<usize>,
        ) -> thread::JoinHandle<()> {
            let me = self.clone();
            thread::spawn(move || {
                let size = me.entries[index].size;
                for step in 1..=10u64 {
                    thread::sleep(Duration::from_millis(50));
                    if fail_after.is_some_and(|f| step as usize > f) {
                        me.fail();
                        return;
                    }
                    me.set(index, size * step / 10);
                }
            })
        }
    }

    impl Stream for FakeStream {
        fn entries(&self) -> Vec<Entry> {
            self.entries.clone()
        }

        fn read_at(&self, index: usize, offset: u64, buf: &mut [u8]) -> Result<usize, StreamError> {
            let size = self.entries[index].size;
            if offset >= size {
                return Ok(0);
            }
            let mut st = lock(&self.state);
            while st.come[index] <= offset && !st.failed {
                st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.come[index] <= offset {
                return Err(StreamError("copy failed".into()));
            }
            let n = ((st.come[index] - offset) as usize).min(buf.len());
            for (k, b) in buf[..n].iter_mut().enumerate() {
                *b = byte(index, offset + k as u64);
            }
            Ok(n)
        }

        fn opened(&self, index: usize) {
            lock(&self.opens).push((index, None));
        }

        fn released(&self, index: usize, reach: u64) {
            lock(&self.opens).push((index, Some(reach)));
        }
    }

    #[test]
    fn tree_makes_up_missing_folders_and_refuses_bad_names() {
        let tree = Tree::build(&[
            entry("a.txt", 3, false),
            entry("d", 0, true),
            entry("d/e/f.bin", 9, false),
        ])
        .unwrap();
        let d = tree.child(1, OsStr::new("d")).unwrap();
        let e = tree.child(d, OsStr::new("e")).unwrap();
        let f = tree.child(e, OsStr::new("f.bin")).unwrap();
        assert_eq!(tree.node(e).unwrap().kind, Kind::Dir);
        assert_eq!(tree.node(f).unwrap().kind, Kind::File { index: 2, size: 9 });
        assert_eq!(tree.node(f).unwrap().parent, e);
        assert_eq!(tree.node(1).unwrap().children.len(), 2);
        assert!(tree.node(0).is_none());
        assert!(tree.node(tree.nodes.len() as u64 + 1).is_none());

        for bad in ["", "a//b", "./a", "a/..", "/a", "a/"] {
            assert!(
                Tree::build(&[entry(bad, 1, false)]).is_err(),
                "{bad:?} let through"
            );
        }
        assert!(Tree::build(&[entry("a", 1, false), entry("a", 1, false)]).is_err());
        assert!(Tree::build(&[entry("a", 1, false), entry("a/b", 1, false)]).is_err());
        assert!(Tree::build(&[entry("a", 0, true), entry("a", 0, true)]).is_ok());
    }

    #[test]
    fn a_folder_is_listed_from_any_place_on() {
        let tree = Tree::build(&[
            entry("d/a", 1, false),
            entry("d/b/c", 1, false),
            entry("e", 1, false),
        ])
        .unwrap();
        let d = tree.child(1, OsStr::new("d")).unwrap();
        let listed = |from| -> Vec<(u64, u64, &OsStr)> {
            tree.listed(d, tree.node(d).unwrap(), from)
                .map(|(at, (ino, name))| (at, ino, name))
                .collect()
        };
        let ino = |name| tree.child(d, OsStr::new(name)).unwrap();
        let all = [
            (0, d, OsStr::new(".")),
            (1, 1, OsStr::new("..")),
            (2, ino("a"), OsStr::new("a")),
            (3, ino("b"), OsStr::new("b")),
        ];
        for from in 0..=all.len() {
            assert_eq!(listed(from as u64), all[from..], "from {from}");
        }
        assert_eq!(listed(i64::MAX as u64), []);
    }

    /// Takes as long as its pages do, not as the whole folder for each: the
    /// kernel asks for a folder of tens of thousands of files in hundreds.
    #[test]
    fn a_large_folder_is_listed_a_page_at_a_time() {
        if !can_mount() {
            return;
        }
        const FILES: usize = 50_000;
        let root = scratch("many");
        let entries = (0..FILES).map(|i| entry(&format!("{i:06}"), 1, false));
        let m = mount(&root, 9, FakeStream::new(entries.collect())).unwrap();
        let at = Instant::now();
        let mut names: Vec<_> = fs::read_dir(m.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        let took = at.elapsed();
        names.sort();
        assert_eq!(names.len(), FILES);
        assert!((0..FILES).all(|i| names[i] == *format!("{i:06}")));
        eprintln!("{FILES} files listed in {took:?}");
        drop(m);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fill_waits_for_the_bytes_and_fails_on_error_or_short_stream() {
        let stream = FakeStream::new(vec![entry("a", 1000, false)]);
        stream.set(0, 1000);
        assert_eq!(
            fill(&*stream, 0, 1000, 990, 64, &|| true).unwrap(),
            content(0, 1000)[990..]
        );
        assert!(
            fill(&*stream, 0, 1000, 1000, 64, &|| true)
                .unwrap()
                .is_empty()
        );

        let stream = FakeStream::new(vec![entry("a", 1000, false)]);
        let feeder = stream.feed(0, None);
        let data = fill(&*stream, 0, 1000, 0, 1000, &|| true).unwrap();
        assert_eq!(data, content(0, 1000));
        assert_eq!(stream.come(0), 1000);
        feeder.join().unwrap();

        let stream = FakeStream::new(vec![entry("a", 1000, false)]);
        let feeder = stream.feed(0, Some(5));
        assert!(fill(&*stream, 0, 1000, 0, 1000, &|| true).is_err());
        feeder.join().unwrap();

        // Says 1000 bytes, has 10.
        let stream = FakeStream::new(vec![entry("a", 10, false)]);
        stream.set(0, 10);
        assert!(fill(&*stream, 0, 1000, 0, 100, &|| true).is_err());
    }

    #[test]
    fn a_process_is_gone_once_it_ended_and_not_while_it_runs() {
        assert!(!gone(0), "not said");
        assert!(!gone(std::process::id()), "this one");
        let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = sleeper.id();
        assert!(!gone(pid), "running");
        sleeper.kill().unwrap();
        // Ended, not yet waited for: a zombie.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gone(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(gone(pid), "a zombie");
        sleeper.wait().unwrap();
        assert!(gone(pid), "waited for");
    }

    /// A folder of its own for one test, under the system's temporary folder.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("floe-stream-fs-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn can_mount() -> bool {
        if Path::new("/dev/fuse").exists() {
            return true;
        }
        eprintln!("no /dev/fuse here: FUSE mount test skipped");
        false
    }

    fn mounted(dir: &Path) -> bool {
        let mounts = fs::read_to_string("/proc/self/mounts").unwrap();
        let dir = dir.to_str().unwrap();
        mounts.lines().any(|l| l.split(' ').nth(1) == Some(dir))
    }

    #[test]
    fn cp_waits_for_a_file_coming_in_while_ls_and_other_files_go_on() {
        if !can_mount() {
            return;
        }
        let root = scratch("wait");
        let out = scratch("wait-out");
        const BIG: u64 = 3 * 1024 * 1024 + 123;
        let stream = FakeStream::new(vec![
            entry("big.bin", BIG, false),
            entry("d", 0, true),
            entry("d/small.txt", 5000, false),
        ]);
        stream.set(2, 5000);
        let m = mount(&root, 0xab, stream.clone()).unwrap();
        let dir = root.join("00000000000000ab");
        assert_eq!(m.path(), dir);
        assert!(mounted(&dir));

        // Full size before a byte has come.
        assert_eq!(fs::metadata(dir.join("big.bin")).unwrap().len(), BIG);
        assert_eq!(stream.come(0), 0);

        let started = Instant::now();
        let feeder = stream.feed(0, None);
        let mut cp = Command::new("cp")
            .arg(dir.join("big.bin"))
            .arg(out.join("big.bin"))
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(100));

        // cp waits in a read; the listing and the other file do not.
        let ls = Command::new("ls").arg("-lR").arg(&dir).output().unwrap();
        assert!(ls.status.success());
        let listing = String::from_utf8_lossy(&ls.stdout);
        assert!(listing.contains(&format!(" {BIG} ")), "{listing}");
        assert!(listing.contains("small.txt"), "{listing}");
        let small = Command::new("cp")
            .arg(dir.join("d/small.txt"))
            .arg(out.join("small.txt"))
            .status()
            .unwrap();
        assert!(small.success());
        assert_eq!(fs::read(out.join("small.txt")).unwrap(), content(2, 5000));
        assert!(stream.come(0) < BIG, "the big file came before ls ran");
        assert_eq!(cp.try_wait().unwrap(), None, "cp did not wait");

        assert!(cp.wait().unwrap().success());
        assert!(started.elapsed() >= Duration::from_millis(500));
        assert_eq!(fs::read(out.join("big.bin")).unwrap(), content(0, BIG));
        feeder.join().unwrap();

        // Read-only.
        assert!(fs::write(dir.join("d/new.txt"), b"x").is_err());
        assert!(
            fs::OpenOptions::new()
                .write(true)
                .open(dir.join("big.bin"))
                .is_err()
        );

        drop(m);
        assert!(!mounted(&dir));
        assert!(!dir.exists());
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn opens_and_closes_are_told_with_how_far_reads_went() {
        if !can_mount() {
            return;
        }
        use std::io::Read;
        let root = scratch("opens");
        const SIZE: u64 = 8 * 1024 * 1024;
        let stream = FakeStream::new(vec![entry("d", 0, true), entry("d/a.bin", SIZE, false)]);
        stream.set(1, SIZE);
        let m = mount(&root, 3, stream.clone()).unwrap();
        let path = m.path().join("d/a.bin");
        // The kernel tells of a close after it returned: waits up to 5 s
        // for `n` opens and closes.
        let opens = |n: usize| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while lock(&stream.opens).len() < n && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            std::mem::take(&mut *lock(&stream.opens))
        };

        let mut f = fs::File::open(&path).unwrap();
        assert_eq!(opens(1), [(1, None)]);
        let mut start = [0u8; 10];
        f.read_exact(&mut start).unwrap();
        drop(f);
        let got = opens(1);
        assert_eq!(got.len(), 1, "{got:?}");
        let (index, reach) = got[0];
        assert_eq!(index, 1);
        // The kernel reads ahead, never to the end of a large file here.
        assert!(reach.is_some_and(|r| (10..SIZE).contains(&r)), "{reach:?}");

        // Opened twice: each close tells its own.
        let a = fs::File::open(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), content(1, SIZE));
        drop(a);
        let got = opens(4);
        assert_eq!(got.len(), 4, "{got:?}");
        assert!(got.contains(&(1, Some(SIZE))), "read to the end: {got:?}");
        assert!(got.contains(&(1, Some(0))), "nothing read: {got:?}");

        // Refused opens tell nothing.
        assert!(fs::OpenOptions::new().write(true).open(&path).is_err());
        assert!(fs::File::open(m.path().join("d/none")).is_err());
        assert_eq!(opens(1), []);

        drop(m);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cp_fails_with_eio_when_the_stream_fails() {
        if !can_mount() {
            return;
        }
        let root = scratch("fail");
        let out = scratch("fail-out");
        const SIZE: u64 = 2 * 1024 * 1024;
        let stream = FakeStream::new(vec![entry("f.bin", SIZE, false)]);
        let m = mount(&root, 7, stream.clone()).unwrap();
        let feeder = stream.feed(0, Some(4));
        let cp = Command::new("cp")
            .arg(m.path().join("f.bin"))
            .arg(out.join("f.bin"))
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        feeder.join().unwrap();
        assert!(!cp.status.success());
        let err = String::from_utf8_lossy(&cp.stderr);
        assert!(err.contains("Input/output error"), "{err}");

        let dir = m.path().to_owned();
        drop(m);
        assert!(!mounted(&dir));
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&out).unwrap();
    }

    /// Mounts 200 times while eight threads start `ls` over and over, and
    /// counts the ones that got a `/dev/fuse` descriptor: some of those
    /// started with `Command::spawn` alone, none of those started through
    /// `proto::child::spawn`. Takes a while: run by hand.
    #[test]
    #[ignore]
    fn no_program_started_through_child_spawn_gets_a_mount_descriptor() {
        use std::sync::atomic::AtomicBool;
        if !can_mount() {
            return;
        }
        let root = scratch("inherit");
        let mut leaked = Vec::new();
        for (round, guarded) in [false, true].into_iter().enumerate() {
            let stop = Arc::new(AtomicBool::new(false));
            let starters: Vec<_> = (0..8)
                .map(|_| {
                    let stop = stop.clone();
                    thread::spawn(move || {
                        let (mut started, mut got) = (0u64, 0u64);
                        while !stop.load(Ordering::Relaxed) {
                            let mut cmd = Command::new("ls");
                            cmd.arg("-l")
                                .arg("/proc/self/fd")
                                .stdin(Stdio::null())
                                .stdout(Stdio::piped())
                                .stderr(Stdio::null());
                            let child = if guarded {
                                proto::child::spawn(&mut cmd)
                            } else {
                                cmd.spawn()
                            };
                            let out = child.unwrap().wait_with_output().unwrap();
                            started += 1;
                            if String::from_utf8_lossy(&out.stdout).contains("/dev/fuse") {
                                got += 1;
                            }
                        }
                        (started, got)
                    })
                })
                .collect();
            for i in 0..200 {
                let stream = FakeStream::new(vec![entry("a", 1, false)]);
                drop(mount(&root, round as u64 * 1000 + i, stream).unwrap());
            }
            stop.store(true, Ordering::Relaxed);
            let (started, got) = starters
                .into_iter()
                .map(|t| t.join().unwrap())
                .fold((0, 0), |(s, g), (s1, g1)| (s + s1, g + g1));
            eprintln!(
                "{}: {got} of {started} programs got /dev/fuse",
                if guarded {
                    "proto::child::spawn"
                } else {
                    "Command::spawn"
                }
            );
            leaked.push(got);
        }
        fs::remove_dir_all(&root).unwrap();
        assert!(leaked[0] > 0, "no leak to catch here");
        assert_eq!(leaked[1], 0);
    }
}
