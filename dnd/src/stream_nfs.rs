//! Files still on their way, shown as real files on macOS: the copy of a
//! [`Feed`] served by a read-only NFS version 3 server of its own on
//! 127.0.0.1 and mounted with `mount_nfs`, for the clipboard to carry, and
//! kept mounted until the target is done reading it. The same as
//! `stream_linux` does with FUSE, which macOS does not have.
//!
//! The clipboard carries `<root>/paste/<id>/<name>` ([`PASTE`]), `<root>`
//! being `~/Library/Caches/floe/stream` ([`root`]). macOS lets a user mount
//! NFS without being root and has the client built in, so nothing is to be
//! installed. The server speaks what `mount_nfs` and Finder use: ONC RPC
//! over TCP with record marking (RFC 5531) and AUTH_NONE or AUTH_SYS,
//! MOUNT version 3 (MNT, UMNT, an empty EXPORT) and the NFS version 3 calls
//! that read (RFC 1813); those that write fail with `NFS3ERR_ROFS`.
//!
//! Every entry has its full size from the start. A read gives what came of
//! the file through [`Feed::reader`], to its end as soon as all of the
//! file is in. A read of bytes not in yet is held for
//! [`HOLD`]; when they are still not in, the answer is `NFS3ERR_JUKEBOX`
//! and the client asks again a few seconds later. The mount is soft, so a
//! read held past its time-out would fail instead. A copy that fails, or
//! stops coming for `clip::files::STALL`, fails the read with `NFS3ERR_IO`;
//! the reads of one that comes again go on.
//!
//! NFS has no open and no close: the server never learns that a program
//! stopped reading. Calling off a paste in Finder therefore does not stop
//! the copy coming in; the notification of the copy has a button for that.
//!
//! Only this user gets at the files: the mount is in their home folder, and
//! every file handle holds a random key of the server. The root handle goes
//! to the first MNT that comes while the `mount_nfs` this program started
//! runs, and to no other. Others on this computer can reach the port and
//! see the export's name in the arguments of `mount_nfs`; one that asks
//! first gets the handle, but then the system's MNT is refused, the mount
//! fails and the server stops. Until `mount_nfs` ended well nothing of the
//! files is answered, only what the system asks of the root while it
//! mounts ([`MOUNTING`]), and after it failed no handle names anything. (The
//! system sends MNT from the kernel, not from `mount_nfs`, so who asked
//! cannot be told from the connection.)
//!
//! A mount dropped, or still there when this program exits normally, is
//! unmounted (by force when a plain unmount is refused). The mount is soft
//! with a dead time-out: when this program is killed the system unmounts it
//! by itself within a minute, and the next start unmounts what an earlier
//! run left ([`clear_stale`]). Once the copy is in
//! or failed, the mount goes when nothing was read of it for [`QUIET`]
//! after every file was read to its end or the copy failed, or for
//! [`UNREAD`] when some file was not, and no file of it is open: the
//! system refuses a plain unmount while one is. One held open and unread
//! for [`HOLD_MAX`] is unmounted anyway.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clip::files::Entry;
use clip::files::meta::{self, FileMeta};

use crate::Log;
use crate::stream::{Feed, State};

/// How long nothing is read before a mount whose files were all read goes.
pub const QUIET: Duration = Duration::from_secs(2);
/// How long nothing is read before a mount with files nobody read goes.
pub const UNREAD: Duration = Duration::from_secs(600);
/// How long nothing is read before a mount goes though a file of it is open.
pub const HOLD_MAX: Duration = Duration::from_secs(3600);
/// How long a read of bytes not in yet is held before the client is told
/// to ask again (`NFS3ERR_JUKEBOX`).
pub const HOLD: Duration = Duration::from_secs(5);
/// The folder in [`root`] where copies on the clipboard are mounted.
pub const PASTE: &str = "paste";

/// How often a mount looks whether it can go.
const CHECK: Duration = Duration::from_millis(500);
/// How long a mount waits before trying again when a file of it was open.
const BUSY_RETRY: Duration = Duration::from_secs(5);
/// How often a held read looks whether its bytes came.
const POLL: Duration = Duration::from_millis(50);
/// Most reads held at once; more are told to ask again at once.
const MAX_HELD: usize = 64;
/// Most connections at once. One more takes the place of the oldest that did
/// not show yet that it is the system's ([`PROVE_WITHIN`]); it is closed at
/// once when all did.
const MAX_CONNS: usize = 16;
/// How long a connection has to show that it is the system's before it is
/// closed, so that ones left open by others on this computer do not take up
/// [`MAX_CONNS`]. It shows that by a call with a handle of this server (each
/// carries the server's random key), or by the MNT that got the root
/// handle. The system's own connections are never closed for being quiet:
/// the system did not get a read through on a mount whose quiet connection
/// had been closed (it failed with `ETIMEDOUT`).
const PROVE_WITHIN: Duration = Duration::from_secs(30);
/// Longest RPC message taken.
const MAX_RECORD: usize = 4 << 20;
/// Most bytes one read gives.
const RTMAX: u32 = 1 << 20;
/// Bytes one read is best asked for.
const RTPREF: u32 = 128 << 10;
/// Longest `mount_nfs` and `umount` may take.
const RUN_LIMIT: Duration = Duration::from_secs(20);

const MOUNT_NFS: &str = "/sbin/mount_nfs";
const UMOUNT: &str = "/sbin/umount";
const MOUNT: &str = "/sbin/mount";
const KILL: &str = "/bin/kill";

/// What the exports of mounts are named after: `/floe-<pid>-<token>`.
const EXPORT_PREFIX: &str = "/floe-";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where mounts go: `~/Library/Caches/floe/stream`.
pub fn root() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|h| h.join("Library").join("Caches").join("floe").join("stream"))
}

/// Whether copies can be mounted here (`mount_nfs` is there). The first call
/// clears what an earlier run left in [`root`].
pub fn ready(log: Log) -> bool {
    static CLEARED: Once = Once::new();
    let root = root();
    if let Some(r) = &root {
        CLEARED.call_once(|| clear_stale(r, log));
    }
    root.is_some() && Path::new(MOUNT_NFS).exists()
}

// ---- XDR (RFC 4506) ----

/// The arguments of a call were not what the call takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Garbage;

/// The bytes after `n` bytes of data up to a multiple of four.
fn pad(n: usize) -> usize {
    (4 - n % 4) % 4
}

/// Reads XDR items off the front of a buffer.
struct Dec<'a>(&'a [u8]);

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Garbage> {
        if self.0.len() < n {
            return Err(Garbage);
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn u32(&mut self) -> Result<u32, Garbage> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, Garbage> {
        Ok(u64::from(self.u32()?) << 32 | u64::from(self.u32()?))
    }

    #[cfg(test)]
    fn bool(&mut self) -> Result<bool, Garbage> {
        match self.u32()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Garbage),
        }
    }

    /// `n` bytes of data and their padding.
    fn fixed(&mut self, n: usize) -> Result<&'a [u8], Garbage> {
        let data = self.take(n)?;
        self.take(pad(n))?;
        Ok(data)
    }

    /// Data of a length given first, at most `max` bytes.
    fn opaque(&mut self, max: usize) -> Result<&'a [u8], Garbage> {
        let n = self.u32()? as usize;
        if n > max {
            return Err(Garbage);
        }
        self.fixed(n)
    }
}

/// Writes XDR items.
trait Put {
    fn put_u32(&mut self, v: u32);
    fn put_u64(&mut self, v: u64);
    fn put_bool(&mut self, v: bool);
    /// Data of any length, its length first.
    fn put_opaque(&mut self, data: &[u8]);
}

impl Put for Vec<u8> {
    fn put_u32(&mut self, v: u32) {
        self.extend_from_slice(&v.to_be_bytes());
    }

    fn put_u64(&mut self, v: u64) {
        self.extend_from_slice(&v.to_be_bytes());
    }

    fn put_bool(&mut self, v: bool) {
        self.put_u32(u32::from(v));
    }

    fn put_opaque(&mut self, data: &[u8]) {
        self.put_u32(data.len() as u32);
        self.extend_from_slice(data);
        self.extend_from_slice(&[0; 3][..pad(data.len())]);
    }
}

// ---- ONC RPC (RFC 5531) ----

const RPC_VERSION: u32 = 2;
const MSG_CALL: u32 = 0;
const MSG_REPLY: u32 = 1;
const MSG_ACCEPTED: u32 = 0;
const MSG_DENIED: u32 = 1;
const ACCEPT_SUCCESS: u32 = 0;
const PROG_UNAVAIL: u32 = 1;
const PROG_MISMATCH: u32 = 2;
const PROC_UNAVAIL: u32 = 3;
const GARBAGE_ARGS: u32 = 4;
const RPC_MISMATCH: u32 = 0;
const AUTH_ERROR: u32 = 1;
const AUTH_TOOWEAK: u32 = 5;
const AUTH_NONE: u32 = 0;
const AUTH_SYS: u32 = 1;
const MAX_AUTH: usize = 400;
/// The bit of a record mark that ends a record.
const LAST_FRAGMENT: u32 = 1 << 31;

const PMAP_PROG: u32 = 100_000;
const PMAP_VERSION: u32 = 2;
const NFS_PROG: u32 = 100_003;
const NFS_VERSION: u32 = 3;
const MOUNT_PROG: u32 = 100_005;
const MOUNT_VERSION: u32 = 3;
const IPPROTO_TCP: u32 = 6;

/// A call taken off the wire: `args` are the bytes after its header.
struct Call<'a> {
    xid: u32,
    prog: u32,
    vers: u32,
    proc_: u32,
    args: &'a [u8],
}

/// What a message off the wire is.
enum Msg<'a> {
    Call(Call<'a>),
    /// A call refused before its program saw it: the reply.
    Refused(Vec<u8>),
    /// Not a call: nothing to answer.
    Ignored,
}

fn header(d: &mut Dec) -> Result<(u32, u32, u32, u32), Garbage> {
    let prog = d.u32()?;
    let vers = d.u32()?;
    let proc_ = d.u32()?;
    let flavor = d.u32()?;
    d.opaque(MAX_AUTH)?;
    d.u32()?;
    d.opaque(MAX_AUTH)?;
    Ok((prog, vers, proc_, flavor))
}

fn parse(msg: &[u8]) -> Msg<'_> {
    let mut d = Dec(msg);
    let Ok(xid) = d.u32() else {
        return Msg::Ignored;
    };
    if d.u32() != Ok(MSG_CALL) {
        return Msg::Ignored;
    }
    match d.u32() {
        Ok(RPC_VERSION) => {}
        Ok(_) => return Msg::Refused(denied(xid, &[RPC_MISMATCH, RPC_VERSION, RPC_VERSION])),
        Err(_) => return Msg::Ignored,
    }
    let Ok((prog, vers, proc_, flavor)) = header(&mut d) else {
        return Msg::Refused(accepted(xid, GARBAGE_ARGS));
    };
    if flavor != AUTH_NONE && flavor != AUTH_SYS {
        return Msg::Refused(denied(xid, &[AUTH_ERROR, AUTH_TOOWEAK]));
    }
    Msg::Call(Call {
        xid,
        prog,
        vers,
        proc_,
        args: d.0,
    })
}

/// A reply accepted with `stat`, before what follows it.
fn accepted(xid: u32, stat: u32) -> Vec<u8> {
    let mut m = Vec::with_capacity(128);
    for v in [xid, MSG_REPLY, MSG_ACCEPTED, AUTH_NONE, 0, stat] {
        m.put_u32(v);
    }
    m
}

fn success(xid: u32, body: &[u8]) -> Vec<u8> {
    let mut m = accepted(xid, ACCEPT_SUCCESS);
    m.extend_from_slice(body);
    m
}

fn denied(xid: u32, rest: &[u32]) -> Vec<u8> {
    let mut m = Vec::new();
    for v in [xid, MSG_REPLY, MSG_DENIED] {
        m.put_u32(v);
    }
    for &v in rest {
        m.put_u32(v);
    }
    m
}

/// Reads one record: its fragments joined. An error past `max` bytes. The
/// buffer grows with the bytes that come, not with the length a fragment
/// says it has.
fn read_record(r: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut msg = Vec::new();
    loop {
        let mut mark = [0u8; 4];
        r.read_exact(&mut mark)?;
        let mark = u32::from_be_bytes(mark);
        let len = (mark & !LAST_FRAGMENT) as usize;
        if msg.len() + len > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("RPC record of more than {max} bytes"),
            ));
        }
        let want = msg.len() + len;
        r.by_ref().take(len as u64).read_to_end(&mut msg)?;
        if msg.len() < want {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "RPC record cut short",
            ));
        }
        if mark & LAST_FRAGMENT != 0 {
            return Ok(msg);
        }
    }
}

/// `msg` as one record of one fragment.
fn record(msg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(msg.len() + 4);
    out.put_u32(LAST_FRAGMENT | msg.len() as u32);
    out.extend_from_slice(msg);
    out
}

// ---- NFS version 3 (RFC 1813) ----

const NFS3_OK: u32 = 0;
const NFS3ERR_NOENT: u32 = 2;
const NFS3ERR_IO: u32 = 5;
const NFS3ERR_NOTDIR: u32 = 20;
const NFS3ERR_ISDIR: u32 = 21;
const NFS3ERR_INVAL: u32 = 22;
const NFS3ERR_ROFS: u32 = 30;
const NFS3ERR_STALE: u32 = 70;
const NFS3ERR_BADHANDLE: u32 = 10001;
const NFS3ERR_TOOSMALL: u32 = 10005;
const NFS3ERR_JUKEBOX: u32 = 10008;

const MNT3_OK: u32 = 0;
const MNT3ERR_NOENT: u32 = 2;
const MNT3ERR_ACCES: u32 = 13;
const MNT_PATHLEN: usize = 1024;

const NF3REG: u32 = 1;
const NF3DIR: u32 = 2;

const ACCESS3_READ: u32 = 0x01;
const ACCESS3_LOOKUP: u32 = 0x02;
const ACCESS3_EXECUTE: u32 = 0x20;
const FSF3_HOMOGENEOUS: u32 = 0x08;
/// Longest part of a name, in UTF-16 units as macOS counts it (see
/// `clip::files::check_name`): up to 765 bytes.
const NAME_MAX: usize = 255;
/// Longest file handle a client may send (NFS3_FHSIZE).
const FHSIZE: usize = 64;

const NFSPROC3_NULL: u32 = 0;
const NFSPROC3_GETATTR: u32 = 1;
const NFSPROC3_LOOKUP: u32 = 3;
const NFSPROC3_ACCESS: u32 = 4;
const NFSPROC3_READLINK: u32 = 5;
const NFSPROC3_READ: u32 = 6;
const NFSPROC3_READDIR: u32 = 16;
const NFSPROC3_READDIRPLUS: u32 = 17;
const NFSPROC3_FSSTAT: u32 = 18;
const NFSPROC3_FSINFO: u32 = 19;
const NFSPROC3_PATHCONF: u32 = 20;

/// The bytes of an empty answer after `NFS3ERR_ROFS` to a call that writes:
/// absent attributes (one `wcc_data` is two of them).
fn rofs_rest(proc_: u32) -> Option<usize> {
    match proc_ {
        // SETATTR, WRITE, CREATE, MKDIR, SYMLINK, MKNOD, REMOVE, RMDIR, COMMIT
        2 | 7..=13 | 21 => Some(8),
        // RENAME: two wcc_data.
        14 => Some(16),
        // LINK: post_op_attr and wcc_data.
        15 => Some(12),
        _ => None,
    }
}

/// A file handle: the server's key, the copy id and the node, 20 bytes.
const HANDLE_LEN: usize = 20;

fn handle(key: u64, id: u64, node: u32) -> [u8; HANDLE_LEN] {
    let mut h = [0u8; HANDLE_LEN];
    h[..8].copy_from_slice(&key.to_be_bytes());
    h[8..16].copy_from_slice(&id.to_be_bytes());
    h[16..].copy_from_slice(&node.to_be_bytes());
    h
}

/// The node of handle `fh` of the server with `key` serving copy `id` with
/// `nodes` nodes, or the NFS error for it.
fn node_of(fh: &[u8], key: u64, id: u64, nodes: usize) -> Result<u32, u32> {
    if fh.len() != HANDLE_LEN {
        return Err(NFS3ERR_BADHANDLE);
    }
    let mut d = Dec(fh);
    let (k, i, n) = (d.u64(), d.u64(), d.u32());
    match (k, i, n) {
        (Ok(k), Ok(i), Ok(n)) if k == key && i == id && (n as usize) < nodes => Ok(n),
        _ => Err(NFS3ERR_STALE),
    }
}

// ---- The files ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File { index: usize, size: u64 },
}

#[derive(Debug)]
struct Node {
    name: String,
    parent: u32,
    kind: Kind,
    meta: FileMeta,
    children: Vec<u32>,
    /// The children by name.
    by_name: HashMap<String, u32>,
}

/// The entries as a tree; node 0 is the mount's own folder.
#[derive(Debug)]
struct Tree {
    nodes: Vec<Node>,
}

impl Tree {
    /// Builds the tree of `entries`. Folders that are not listed but hold a
    /// listed entry are made up; a name with an empty, `.` or `..` part, or
    /// one listed twice, is refused.
    fn build(entries: &[Entry]) -> Result<Tree, String> {
        let mut tree = Tree {
            nodes: vec![Node {
                name: String::new(),
                parent: 0,
                kind: Kind::Dir,
                meta: FileMeta::default(),
                children: Vec::new(),
                by_name: HashMap::new(),
            }],
        };
        for (index, e) in entries.iter().enumerate() {
            let parts: Vec<&str> = e.name.split('/').collect();
            if let Some(p) = parts.iter().find(|p| {
                p.is_empty()
                    || **p == "."
                    || **p == ".."
                    || p.contains('\0')
                    || p.encode_utf16().count() > NAME_MAX
            }) {
                return Err(format!("{:?}: part {p:?} not allowed", e.name));
            }
            let (last, dirs) = parts.split_last().expect("split gives one part at least");
            let mut parent = 0;
            for part in dirs {
                parent = tree.dir_in(parent, part, &e.name)?;
            }
            let n = if e.dir {
                tree.dir_in(parent, last, &e.name)?
            } else {
                if tree.child(parent, last).is_some() {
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
            tree.nodes[n as usize].meta = e.meta;
        }
        Ok(tree)
    }

    fn dir_in(&mut self, parent: u32, name: &str, full: &str) -> Result<u32, String> {
        match self.child(parent, name) {
            Some(n) if self.kind(n) == Kind::Dir => Ok(n),
            Some(_) => Err(format!("{full:?}: {name:?} is a file")),
            None => Ok(self.add(parent, name, Kind::Dir)),
        }
    }

    fn add(&mut self, parent: u32, name: &str, kind: Kind) -> u32 {
        let n = self.nodes.len() as u32;
        self.nodes.push(Node {
            name: name.into(),
            parent,
            kind,
            meta: FileMeta::default(),
            children: Vec::new(),
            by_name: HashMap::new(),
        });
        let p = &mut self.nodes[parent as usize];
        p.children.push(n);
        p.by_name.insert(name.into(), n);
        n
    }

    fn kind(&self, n: u32) -> Kind {
        self.nodes[n as usize].kind
    }

    fn child(&self, parent: u32, name: &str) -> Option<u32> {
        self.nodes[parent as usize].by_name.get(name).copied()
    }
}

/// What has come of a file: what a read can give now.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Have {
    /// The copy is coming; `upto` bytes of the file are on disk.
    Coming { upto: u64 },
    /// The copy is in and checked.
    Done,
    /// The copy is not coming: why.
    Failed(String),
}

/// What to answer a read of `count` bytes at `offset` of a file of `size`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Plan {
    /// `len` bytes from `offset`; `eof` when they end the file.
    Give {
        len: u32,
        eof: bool,
    },
    /// Nothing is there yet: wait for it.
    Hold,
    Fail,
}

/// What is in goes, the end of the file as soon as all of it is in, as
/// [`crate::stream::Reader`] gives it.
fn plan_read(offset: u64, count: u32, size: u64, have: &Have) -> Plan {
    let open = match have {
        Have::Failed(_) => return Plan::Fail,
        Have::Done => size,
        Have::Coming { upto } => (*upto).min(size),
    };
    if offset < open {
        let len = (open - offset).min(u64::from(count)) as u32;
        return Plan::Give {
            len,
            eof: offset + u64::from(len) >= size,
        };
    }
    if offset >= size || matches!(have, Have::Done) {
        return Plan::Give { len: 0, eof: true };
    }
    Plan::Hold
}

/// The bytes of the files of a copy.
trait Source: Send + Sync {
    /// What has come of entry `index`; does not wait.
    fn have(&self, index: usize) -> Have;
    /// Reads `len` bytes of entry `index` at `offset`, which [`Source::have`]
    /// said are there.
    fn read(&self, index: usize, offset: u64, len: usize) -> io::Result<Vec<u8>>;
    /// A target began reading the copy.
    fn read_begins(&self) {}
}

/// The files of a [`Feed`] as a [`Source`].
struct FeedSource {
    feed: Arc<Feed>,
    /// [`Feed::checked`], another in tests.
    checked: fn(&Feed) -> io::Result<bool>,
}

impl FeedSource {
    fn new(feed: Arc<Feed>) -> Arc<FeedSource> {
        Arc::new(FeedSource {
            feed,
            checked: Feed::checked,
        })
    }
}

impl Source for FeedSource {
    fn have(&self, index: usize) -> Have {
        // One that stopped coming fails only until it comes again.
        match (self.checked)(&self.feed) {
            Ok(true) => Have::Done,
            Err(why) => Have::Failed(why.to_string()),
            Ok(false) => {
                let upto = self
                    .feed
                    .entries()
                    .get(index)
                    .and_then(|e| fs::metadata(self.feed.path(e)).ok())
                    .map_or(0, |m| m.len());
                Have::Coming { upto }
            }
        }
    }

    fn read(&self, index: usize, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut r = self.feed.reader(index)?;
        r.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0; len];
        let mut got = 0;
        while got < len {
            let n = r.read(&mut buf[got..])?;
            if n == 0 {
                break;
            }
            got += n;
        }
        buf.truncate(got);
        Ok(buf)
    }

    fn read_begins(&self) {
        self.feed.read_begins();
    }
}

// ---- The server ----

/// What the target did with a mount.
#[derive(Debug, Clone)]
struct Seen {
    /// When a read was answered last (or the mount was made).
    last: Instant,
    /// Reads not answered yet.
    reading: usize,
    /// Per entry: read to its end once (folders and empty files from the
    /// start: nothing reads them).
    ended: Vec<bool>,
}

/// A read whose bytes are not in yet.
#[derive(Debug, Clone)]
struct Held {
    xid: u32,
    node: u32,
    index: usize,
    size: u64,
    offset: u64,
    count: u32,
    since: Instant,
}

/// What to do with a message.
enum Out {
    Reply(Vec<u8>),
    /// A read to answer once its bytes came or it was held long enough.
    Hold(Held),
    Nothing,
}

/// The answer of a program to a call.
enum Answer {
    Body(Vec<u8>),
    Hold(Held),
}

/// Why a program did not answer a call.
enum Refusal {
    Garbage,
    NoProc,
}

impl From<Garbage> for Refusal {
    fn from(_: Garbage) -> Refusal {
        Refusal::Garbage
    }
}

/// Every NFS call is answered: the mount is made (or none is made, in
/// tests).
const OPEN: u8 = 0;
/// `mount_nfs` runs: who took the root handle is not known yet, as the one
/// MNT answered may have been someone else's. Only what the system asks of
/// the root while it mounts is answered (`GETATTR`, `ACCESS`, `FSINFO`,
/// `PATHCONF`, and `FSSTAT` with no sizes or counts), nothing of the files;
/// the rest is told to ask again (`NFS3ERR_JUKEBOX`).
const MOUNTING: u8 = 1;
/// `mount_nfs` failed: the root handle went to someone else, and no handle
/// names anything (`NFS3ERR_STALE`).
const SHUT: u8 = 2;

/// 16 random bytes.
fn random() -> io::Result<[u8; 16]> {
    let mut b = [0u8; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b)
}

/// An open connection of a [`Server`].
struct Open {
    stream: TcpStream,
    since: Instant,
    /// It showed that it is the system's ([`PROVE_WITHIN`]).
    proven: bool,
}

/// The NFS and MOUNT server of one copy.
struct Server {
    key: u64,
    id: u64,
    /// The path `mount_nfs` asks for: `/floe-<pid>-<token>`.
    export: String,
    tree: Tree,
    source: Arc<dyn Source>,
    uid: u32,
    gid: u32,
    time: (u32, u32),
    hold: Duration,
    /// [`PROVE_WITHIN`], or shorter in tests.
    prove_within: Duration,
    port: AtomicU16,
    /// Set while `mount_nfs` runs, until an MNT takes the root handle: one
    /// MNT gets it, once.
    mnt_open: AtomicBool,
    /// Which NFS calls are answered: [`OPEN`], [`MOUNTING`] or [`SHUT`].
    phase: AtomicU8,
    seen: Mutex<Seen>,
    held: AtomicUsize,
    stop: AtomicBool,
    /// The open connections, by number.
    conns: Mutex<HashMap<u64, Open>>,
    next_conn: AtomicU64,
    listener: Mutex<Option<JoinHandle<()>>>,
}

impl Server {
    fn new(
        id: u64,
        entries: &[Entry],
        source: Arc<dyn Source>,
        owner: (u32, u32),
        hold: Duration,
    ) -> Result<Server, String> {
        let tree = Tree::build(entries)?;
        let r = random().map_err(|e| format!("no random bytes: {e}"))?;
        let key = u64::from_be_bytes(r[..8].try_into().expect("8 bytes"));
        let token = u64::from_be_bytes(r[8..].try_into().expect("8 bytes"));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Ok(Server {
            key,
            id,
            export: format!("{EXPORT_PREFIX}{}-{token:016x}", std::process::id()),
            tree,
            source,
            uid: owner.0,
            gid: owner.1,
            time: (now.as_secs() as u32, now.subsec_nanos()),
            hold,
            prove_within: PROVE_WITHIN,
            port: AtomicU16::new(0),
            mnt_open: AtomicBool::new(false),
            phase: AtomicU8::new(OPEN),
            seen: Mutex::new(Seen {
                last: Instant::now(),
                reading: 0,
                ended: entries.iter().map(|e| e.dir || e.size == 0).collect(),
            }),
            held: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            conns: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(0),
            listener: Mutex::new(None),
        })
    }

    fn handle_of(&self, node: u32) -> [u8; HANDLE_LEN] {
        handle(self.key, self.id, node)
    }

    fn node(&self, fh: &[u8]) -> Result<u32, u32> {
        node_of(fh, self.key, self.id, self.tree.nodes.len())
    }

    /// Answers one message.
    fn handle(&self, msg: &[u8]) -> Out {
        let call = match parse(msg) {
            Msg::Call(c) => c,
            Msg::Refused(r) => return Out::Reply(r),
            Msg::Ignored => return Out::Nothing,
        };
        let xid = call.xid;
        let want = match call.prog {
            PMAP_PROG => PMAP_VERSION,
            MOUNT_PROG => MOUNT_VERSION,
            NFS_PROG => NFS_VERSION,
            _ => return Out::Reply(accepted(xid, PROG_UNAVAIL)),
        };
        if call.vers != want {
            let mut r = accepted(xid, PROG_MISMATCH);
            r.put_u32(want);
            r.put_u32(want);
            return Out::Reply(r);
        }
        let mut args = Dec(call.args);
        let answer = match call.prog {
            PMAP_PROG => self.pmap(call.proc_, &mut args),
            MOUNT_PROG => self.mount(call.proc_, &mut args),
            _ => self.nfs(xid, call.proc_, &mut args),
        };
        match answer {
            Ok(Answer::Body(b)) => Out::Reply(success(xid, &b)),
            Ok(Answer::Hold(h)) => Out::Hold(h),
            Err(Refusal::Garbage) => Out::Reply(accepted(xid, GARBAGE_ARGS)),
            Err(Refusal::NoProc) => Out::Reply(accepted(xid, PROC_UNAVAIL)),
        }
    }

    /// The port mapper, for a client that asks it where the others are.
    fn pmap(&self, proc_: u32, args: &mut Dec) -> Result<Answer, Refusal> {
        match proc_ {
            0 => Ok(Answer::Body(Vec::new())),
            // GETPORT
            3 => {
                let (prog, _vers, prot) = (args.u32()?, args.u32()?, args.u32()?);
                args.u32()?;
                let ours = (prog == NFS_PROG || prog == MOUNT_PROG) && prot == IPPROTO_TCP;
                let mut b = Vec::new();
                b.put_u32(if ours {
                    u32::from(self.port.load(Ordering::SeqCst))
                } else {
                    0
                });
                Ok(Answer::Body(b))
            }
            _ => Err(Refusal::NoProc),
        }
    }

    fn mount(&self, proc_: u32, args: &mut Dec) -> Result<Answer, Refusal> {
        let mut b = Vec::new();
        match proc_ {
            // NULL, UMNTALL
            0 | 4 => {}
            // MNT
            1 => {
                let path = args.opaque(MNT_PATHLEN)?;
                if path != self.export.as_bytes() {
                    b.put_u32(MNT3ERR_NOENT);
                } else if !self.mnt_open.swap(false, Ordering::SeqCst) {
                    b.put_u32(MNT3ERR_ACCES);
                } else {
                    b.put_u32(MNT3_OK);
                    b.put_opaque(&self.handle_of(0));
                    b.put_u32(2);
                    b.put_u32(AUTH_NONE);
                    b.put_u32(AUTH_SYS);
                }
            }
            // DUMP, EXPORT: nothing listed.
            2 | 5 => b.put_bool(false),
            // UMNT
            3 => {
                args.opaque(MNT_PATHLEN)?;
            }
            _ => return Err(Refusal::NoProc),
        }
        Ok(Answer::Body(b))
    }

    /// The attributes of `node`. A file that may be run at its source may be
    /// here once the copy is checked. NFS has no time before 1970 or after
    /// 2106: what was changed last then says the time of the mount.
    fn attr(&self, out: &mut Vec<u8>, node: u32) {
        let meta = self.tree.nodes[node as usize].meta;
        let (ty, mode, nlink, size) = match self.tree.kind(node) {
            Kind::Dir => (NF3DIR, 0o755, 2, 4096),
            Kind::File { index, size } => {
                let exec = meta.exec == Some(true) && self.source.have(index) == Have::Done;
                let mode = if exec { meta::runnable(0o644) } else { 0o644 };
                (NF3REG, mode, 1, size)
            }
        };
        for v in [ty, mode, nlink, self.uid, self.gid] {
            out.put_u32(v);
        }
        out.put_u64(size);
        out.put_u64(size);
        out.put_u32(0);
        out.put_u32(0);
        out.put_u64(self.id);
        out.put_u64(u64::from(node) + 1);
        let modified = meta
            .modified
            .and_then(|(secs, nanos)| Some((u32::try_from(secs).ok()?, nanos)));
        for (secs, nanos) in [self.time, modified.unwrap_or(self.time), self.time] {
            out.put_u32(secs);
            out.put_u32(nanos);
        }
    }

    /// `post_op_attr`: the attributes of `node`, when known.
    fn post_attr(&self, out: &mut Vec<u8>, node: Option<u32>) {
        out.put_bool(node.is_some());
        if let Some(n) = node {
            self.attr(out, n);
        }
    }

    /// `status` and the attributes of `node`: what most calls answer on a
    /// failure.
    fn fail(&self, status: u32, node: Option<u32>) -> Vec<u8> {
        let mut b = Vec::new();
        b.put_u32(status);
        self.post_attr(&mut b, node);
        b
    }

    /// `NFS3_OK` and the attributes of `node`.
    fn ok(&self, node: u32) -> Vec<u8> {
        self.fail(NFS3_OK, Some(node))
    }

    fn nfs(&self, xid: u32, proc_: u32, args: &mut Dec) -> Result<Answer, Refusal> {
        if proc_ == NFSPROC3_NULL {
            return Ok(Answer::Body(Vec::new()));
        }
        if let Some(rest) = rofs_rest(proc_) {
            let mut b = Vec::new();
            b.put_u32(NFS3ERR_ROFS);
            b.resize(4 + rest, 0);
            return Ok(Answer::Body(b));
        }
        if !matches!(
            proc_,
            NFSPROC3_GETATTR
                | NFSPROC3_LOOKUP
                | NFSPROC3_ACCESS
                | NFSPROC3_READLINK
                | NFSPROC3_READ
                | NFSPROC3_READDIR
                | NFSPROC3_READDIRPLUS
                | NFSPROC3_FSSTAT
                | NFSPROC3_FSINFO
                | NFSPROC3_PATHCONF
        ) {
            return Err(Refusal::NoProc);
        }
        let fh = args.opaque(FHSIZE)?;
        let node = match self.phase.load(Ordering::SeqCst) {
            SHUT => Err(NFS3ERR_STALE),
            phase => self.node(fh).and_then(|n| {
                let asked_while_mounting = n == 0
                    && matches!(
                        proc_,
                        NFSPROC3_GETATTR
                            | NFSPROC3_ACCESS
                            | NFSPROC3_FSINFO
                            | NFSPROC3_PATHCONF
                            | NFSPROC3_FSSTAT
                    );
                if phase == MOUNTING && !asked_while_mounting {
                    Err(NFS3ERR_JUKEBOX)
                } else {
                    Ok(n)
                }
            }),
        };
        let node = match node {
            Ok(n) => n,
            Err(status) if proc_ == NFSPROC3_GETATTR => {
                let mut b = Vec::new();
                b.put_u32(status);
                return Ok(Answer::Body(b));
            }
            Err(status) => return Ok(Answer::Body(self.fail(status, None))),
        };
        let body = match proc_ {
            NFSPROC3_GETATTR => {
                let mut b = Vec::new();
                b.put_u32(NFS3_OK);
                self.attr(&mut b, node);
                b
            }
            NFSPROC3_LOOKUP => self.lookup(node, args.opaque(MNT_PATHLEN)?),
            NFSPROC3_ACCESS => {
                let want = args.u32()?;
                let allowed = match self.tree.kind(node) {
                    Kind::Dir => ACCESS3_READ | ACCESS3_LOOKUP | ACCESS3_EXECUTE,
                    Kind::File { .. } => ACCESS3_READ,
                };
                let mut b = self.ok(node);
                b.put_u32(want & allowed);
                b
            }
            NFSPROC3_READLINK => self.fail(NFS3ERR_INVAL, Some(node)),
            NFSPROC3_READ => {
                let (offset, count) = (args.u64()?, args.u32()?);
                return Ok(self.read(xid, node, offset, count));
            }
            NFSPROC3_READDIR => {
                let cookie = args.u64()?;
                args.fixed(8)?;
                let count = args.u32()?;
                self.readdir(node, cookie, count, false)
            }
            NFSPROC3_READDIRPLUS => {
                let cookie = args.u64()?;
                args.fixed(8)?;
                let (_dircount, maxcount) = (args.u32()?, args.u32()?);
                self.readdir(node, cookie, maxcount, true)
            }
            NFSPROC3_FSSTAT => {
                // While mounting it says nothing of the copy.
                let (total, files) = if self.phase.load(Ordering::SeqCst) == MOUNTING {
                    (0, 0)
                } else {
                    let total = self
                        .tree
                        .nodes
                        .iter()
                        .map(|n| match n.kind {
                            Kind::File { size, .. } => size,
                            Kind::Dir => 0,
                        })
                        .sum();
                    (total, self.tree.nodes.len() as u64)
                };
                let mut b = self.ok(node);
                for v in [total, 0, 0, files, 0, 0] {
                    b.put_u64(v);
                }
                b.put_u32(0);
                b
            }
            NFSPROC3_FSINFO => {
                let mut b = self.ok(node);
                for v in [RTMAX, RTPREF, 4096, RTPREF, RTPREF, 4096, RTPREF] {
                    b.put_u32(v);
                }
                b.put_u64(u64::MAX);
                b.put_u32(0);
                b.put_u32(1);
                b.put_u32(FSF3_HOMOGENEOUS);
                b
            }
            _ => {
                // PATHCONF
                let mut b = self.ok(node);
                b.put_u32(1);
                b.put_u32(NAME_MAX as u32);
                for v in [true, true, false, true] {
                    b.put_bool(v);
                }
                b
            }
        };
        Ok(Answer::Body(body))
    }

    fn lookup(&self, dir: u32, name: &[u8]) -> Vec<u8> {
        if self.tree.kind(dir) != Kind::Dir {
            return self.fail(NFS3ERR_NOTDIR, Some(dir));
        }
        let found = match name {
            b"." => Some(dir),
            b".." => Some(self.tree.nodes[dir as usize].parent),
            _ => std::str::from_utf8(name)
                .ok()
                .and_then(|n| self.tree.child(dir, n)),
        };
        let Some(n) = found else {
            return self.fail(NFS3ERR_NOENT, Some(dir));
        };
        let mut b = Vec::new();
        b.put_u32(NFS3_OK);
        b.put_opaque(&self.handle_of(n));
        self.post_attr(&mut b, Some(n));
        self.post_attr(&mut b, Some(dir));
        b
    }

    /// READDIR, or READDIRPLUS when `plus`: the entries of `dir` after
    /// `cookie` that fit in `count` bytes. The cookie of an entry is its
    /// place in the listing, `.` and `..` first, plus one.
    fn readdir(&self, dir: u32, cookie: u64, count: u32, plus: bool) -> Vec<u8> {
        if self.tree.kind(dir) != Kind::Dir {
            return self.fail(NFS3ERR_NOTDIR, Some(dir));
        }
        let node = &self.tree.nodes[dir as usize];
        // Asked for a page at a time: only what is on this one is looked at.
        let listed = |at: usize| match at {
            0 => (dir, "."),
            1 => (node.parent, ".."),
            _ => {
                let c = node.children[at - 2];
                (c, self.tree.nodes[c as usize].name.as_str())
            }
        };
        let len = node.children.len() + 2;
        let mut b = self.ok(dir);
        b.extend_from_slice(&[0; 8]);
        let start = usize::try_from(cookie).map_or(len, |c| c.min(len));
        let mut at = start;
        while at < len {
            let (n, name) = listed(at);
            let mut e = Vec::new();
            e.put_bool(true);
            e.put_u64(u64::from(n) + 1);
            e.put_opaque(name.as_bytes());
            e.put_u64(at as u64 + 1);
            if plus {
                self.post_attr(&mut e, Some(n));
                e.put_bool(true);
                e.put_opaque(&self.handle_of(n));
            }
            // The end of the list and eof after it.
            if b.len() + e.len() + 8 > count as usize {
                break;
            }
            b.extend_from_slice(&e);
            at += 1;
        }
        if at == start && at < len {
            return self.fail(NFS3ERR_TOOSMALL, Some(dir));
        }
        b.put_bool(false);
        b.put_bool(at == len);
        b
    }

    fn read(&self, xid: u32, node: u32, offset: u64, count: u32) -> Answer {
        let Kind::File { index, size } = self.tree.kind(node) else {
            return Answer::Body(self.fail(NFS3ERR_ISDIR, Some(node)));
        };
        self.source.read_begins();
        lock(&self.seen).reading += 1;
        let held = Held {
            xid,
            node,
            index,
            size,
            offset,
            count: count.min(RTMAX),
            since: Instant::now(),
        };
        match self.try_read(&held) {
            Some(body) => {
                self.answered();
                Answer::Body(body)
            }
            None => Answer::Hold(held),
        }
    }

    /// The answer to read `h`, unless its bytes are still to come.
    fn try_read(&self, h: &Held) -> Option<Vec<u8>> {
        let have = self.source.have(h.index);
        let (len, eof) = match plan_read(h.offset, h.count, h.size, &have) {
            Plan::Hold => return None,
            Plan::Fail => return Some(self.fail(NFS3ERR_IO, Some(h.node))),
            Plan::Give { len, eof } => (len as usize, eof),
        };
        let data = match self.source.read(h.index, h.offset, len) {
            Ok(d) if d.len() == len => d,
            _ => return Some(self.fail(NFS3ERR_IO, Some(h.node))),
        };
        if eof {
            lock(&self.seen).ended[h.index] = true;
        }
        let mut b = self.ok(h.node);
        b.put_u32(data.len() as u32);
        b.put_bool(eof);
        b.put_opaque(&data);
        Some(b)
    }

    /// A read was answered.
    fn answered(&self) {
        let mut seen = lock(&self.seen);
        seen.reading = seen.reading.saturating_sub(1);
        seen.last = Instant::now();
    }

    /// Listens on 127.0.0.1, on a port of the system's choosing, on a
    /// thread of its own.
    fn start(self: &Arc<Self>) -> io::Result<SocketAddr> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let addr = listener.local_addr()?;
        self.port.store(addr.port(), Ordering::SeqCst);
        let me = self.clone();
        thread::Builder::new()
            .name("stream-nfs-unproven".into())
            .spawn(move || me.close_unproven())?;
        let me = self.clone();
        let t = thread::Builder::new()
            .name("stream-nfs".into())
            .spawn(move || me.accept(listener))?;
        *lock(&self.listener) = Some(t);
        Ok(addr)
    }

    fn accept(self: Arc<Self>, listener: TcpListener) {
        for conn in listener.incoming() {
            let conn = match conn {
                Ok(c) => c,
                Err(_) if self.stop.load(Ordering::SeqCst) => break,
                Err(_) => {
                    // Out of descriptors, say: the client tries again.
                    thread::sleep(POLL);
                    continue;
                }
            };
            let Ok(kept) = conn.try_clone() else {
                continue;
            };
            let n = self.next_conn.fetch_add(1, Ordering::SeqCst);
            {
                let mut conns = lock(&self.conns);
                if self.stop.load(Ordering::SeqCst) {
                    break;
                }
                if conns.len() >= MAX_CONNS {
                    // The oldest has the lowest number.
                    let oldest = conns.iter().filter(|(_, c)| !c.proven).map(|(n, _)| *n);
                    let Some(gone) = oldest.min().and_then(|n| conns.remove(&n)) else {
                        // Dropping it closes it.
                        continue;
                    };
                    // Its thread then ends.
                    let _ = gone.stream.shutdown(Shutdown::Both);
                }
                conns.insert(
                    n,
                    Open {
                        stream: kept,
                        since: Instant::now(),
                        proven: false,
                    },
                );
            }
            let _ = conn.set_nodelay(true);
            let me = self.clone();
            let spawned = thread::Builder::new()
                .name("stream-nfs-conn".into())
                .spawn(move || me.serve(conn, n));
            if spawned.is_err() {
                lock(&self.conns).remove(&n);
            }
        }
    }

    /// Answers the calls of connection `n` until it closes.
    fn serve(self: Arc<Self>, conn: TcpStream, n: u64) {
        if let Ok(w) = conn.try_clone() {
            self.serve_on(BufReader::new(conn), Arc::new(Mutex::new(w)), n);
        }
        if let Some(c) = lock(&self.conns).remove(&n) {
            let _ = c.stream.shutdown(Shutdown::Both);
        }
    }

    fn serve_on(
        self: &Arc<Self>,
        mut r: BufReader<TcpStream>,
        writer: Arc<Mutex<TcpStream>>,
        n: u64,
    ) {
        let mut proven = false;
        while let Ok(msg) = read_record(&mut r, MAX_RECORD) {
            let could_mount = self.mnt_open.load(Ordering::SeqCst);
            let out = self.handle(&msg);
            if !proven
                && (self.has_handle(&msg) || could_mount && !self.mnt_open.load(Ordering::SeqCst))
            {
                proven = true;
                if let Some(c) = lock(&self.conns).get_mut(&n) {
                    c.proven = true;
                }
            }
            match out {
                Out::Reply(m) => {
                    if send(&writer, &m).is_err() {
                        break;
                    }
                }
                Out::Hold(h) => self.wait_for(h, writer.clone()),
                Out::Nothing => {}
            }
        }
    }

    /// Answers read `h` once its bytes came, or with `NFS3ERR_JUKEBOX` once
    /// it was held for [`Server::hold`], on a thread of its own.
    fn wait_for(self: &Arc<Self>, h: Held, writer: Arc<Mutex<TcpStream>>) {
        let jukebox =
            |me: &Server, h: &Held| success(h.xid, &me.fail(NFS3ERR_JUKEBOX, Some(h.node)));
        if self.held.fetch_add(1, Ordering::SeqCst) >= MAX_HELD {
            self.held.fetch_sub(1, Ordering::SeqCst);
            self.answered();
            let _ = send(&writer, &jukebox(self, &h));
            return;
        }
        let me = self.clone();
        let w = writer.clone();
        let h2 = h.clone();
        let spawned = thread::Builder::new()
            .name("stream-nfs-hold".into())
            .spawn(move || {
                let reply = loop {
                    thread::sleep(POLL);
                    if me.stop.load(Ordering::SeqCst) {
                        break None;
                    }
                    if let Some(body) = me.try_read(&h2) {
                        break Some(success(h2.xid, &body));
                    }
                    if h2.since.elapsed() >= me.hold {
                        break Some(jukebox(&me, &h2));
                    }
                };
                me.held.fetch_sub(1, Ordering::SeqCst);
                me.answered();
                if let Some(r) = reply {
                    let _ = send(&w, &r);
                }
            });
        if spawned.is_err() {
            self.held.fetch_sub(1, Ordering::SeqCst);
            self.answered();
            let _ = send(&writer, &jukebox(self, &h));
        }
    }

    /// Whether `msg` is an NFS call with a handle of this server.
    fn has_handle(&self, msg: &[u8]) -> bool {
        let Msg::Call(c) = parse(msg) else {
            return false;
        };
        c.prog == NFS_PROG
            && c.vers == NFS_VERSION
            && c.proc_ != NFSPROC3_NULL
            && Dec(c.args)
                .opaque(FHSIZE)
                .is_ok_and(|fh| self.node(fh).is_ok())
    }

    /// Closes the connections that did not show in time that they are the
    /// system's ([`PROVE_WITHIN`]), until the server stops; on a thread of
    /// its own.
    fn close_unproven(self: Arc<Self>) {
        let every = (self.prove_within / 4).min(Duration::from_secs(1));
        while !self.stop.load(Ordering::SeqCst) {
            thread::sleep(every);
            for c in lock(&self.conns).values() {
                if !c.proven && c.since.elapsed() >= self.prove_within {
                    // Its thread then ends and takes it away.
                    let _ = c.stream.shutdown(Shutdown::Both);
                }
            }
        }
    }

    /// Closes every connection and stops listening.
    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        for (_, c) in lock(&self.conns).drain() {
            let _ = c.stream.shutdown(Shutdown::Both);
        }
        let Some(t) = lock(&self.listener).take() else {
            return;
        };
        let port = self.port.load(Ordering::SeqCst);
        // Wakes the listener, which then sees it is to stop.
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            Duration::from_secs(1),
        );
        let _ = t.join();
    }
}

fn send(w: &Mutex<TcpStream>, msg: &[u8]) -> io::Result<()> {
    lock(w).write_all(&record(msg))
}

// ---- Mounting ----

/// Why a command did not do its work.
#[derive(Debug)]
enum Failed {
    /// It ran and failed: its words.
    Refused(String),
    /// It did not run.
    CannotRun(String),
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failed::Refused(s) | Failed::CannotRun(s) => f.write_str(s),
        }
    }
}

/// Runs `cmd`, for up to [`RUN_LIMIT`].
fn run(mut cmd: Command) -> Result<(), Failed> {
    let name = format!("{:?}", cmd.get_program());
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Failed::CannotRun(format!("cannot run {name}: {e}")))?;
    let deadline = Instant::now() + RUN_LIMIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                // One stuck in the kernel does not end at once: waited for
                // on a thread of its own.
                let _ = thread::Builder::new()
                    .name("stream-helper".into())
                    .spawn(move || child.wait());
                return Err(Failed::Refused(format!(
                    "{name} did not end in {} s",
                    RUN_LIMIT.as_secs()
                )));
            }
            Err(e) => return Err(Failed::CannotRun(format!("{name}: {e}"))),
        }
    };
    if status.success() {
        return Ok(());
    }
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    Err(Failed::Refused(format!("{name}: {status}: {}", err.trim())))
}

/// The options of a mount of the server on `port`: read-only, out of
/// Finder's sidebar, soft so that reads fail rather than hang when this
/// program is gone, and unmounted by the system 30 s after that. JUKEBOX
/// answers are not taken for a server that stopped answering.
fn mount_options(port: u16) -> String {
    format!(
        "rdonly,nobrowse,noexec,nolocks,vers=3,tcp,port={port},mountport={port},\
         rsize=131072,actimeo=120,soft,intr,timeo=20,retrans=3,deadtimeout=30,mutejukebox"
    )
}

/// Mounts `server` on `dir` with `mount_nfs`; one MNT is answered while it
/// runs.
fn mount_nfs(server: &Server, dir: &Path) -> Result<(), String> {
    let port = server.port.load(Ordering::SeqCst);
    let mut cmd = Command::new(MOUNT_NFS);
    cmd.arg("-o")
        .arg(mount_options(port))
        .arg(format!("127.0.0.1:{}", server.export))
        .arg(dir);
    server.mnt_open.store(true, Ordering::SeqCst);
    let r = run(cmd);
    server.mnt_open.store(false, Ordering::SeqCst);
    r.map_err(|e| e.to_string())
}

/// Unmounts `dir`: whatever is open in it when `force`, else only when
/// nothing is.
///
/// What counts is that the mount is off, not how `umount` ended: it refuses
/// to take off one already gone.
fn unmount(dir: &Path, force: bool) -> Result<(), Failed> {
    let mut cmd = Command::new(UMOUNT);
    if force {
        cmd.arg("-f");
    }
    cmd.arg(dir);
    match run(cmd) {
        Err(Failed::Refused(_)) if !is_mounted(dir) => Ok(()),
        r => r,
    }
}

/// What `mount` lists; it asks no server for it.
fn list_mounts() -> io::Result<String> {
    let out = Command::new(MOUNT)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether a mount is on `dir`; yes when that cannot be told.
fn is_mounted(dir: &Path) -> bool {
    // `dir` itself is not asked: its server may not answer.
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return true;
    };
    let Ok(parent) = fs::canonicalize(parent) else {
        return true;
    };
    let dir = parent.join(name);
    list_mounts().map_or(true, |l| {
        l.is_empty() || parse_mounts(&l).iter().any(|(_, d)| *d == dir)
    })
}

/// Unmounts `dir`, by force when a plain unmount is refused.
fn unmount_gently(dir: &Path) -> Result<(), Failed> {
    match unmount(dir, false) {
        Err(Failed::Refused(_)) => unmount(dir, true),
        r => r,
    }
}

/// The folders mounted by this program, to unmount at its exit.
static LIVE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

unsafe extern "C" {
    fn atexit(f: extern "C" fn()) -> std::ffi::c_int;
}

/// Unmounts what is still mounted when the program exits normally. Runs
/// from `exit`, the servers still answering on their threads.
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
        let _ = unmount_gently(&dir);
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

/// `dir` is not mounted any more.
fn unmounted_now(dir: &Path) {
    lock(&LIVE).retain(|d| d != dir);
}

/// Whether `name` is that of a mount's folder.
fn mount_name(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The NFS mounts that `mount` lists: (what is mounted, where).
fn parse_mounts(text: &str) -> Vec<(String, PathBuf)> {
    text.lines()
        .filter_map(|l| {
            let (source, rest) = l.split_once(" on ")?;
            let open = rest.rfind(" (")?;
            if !rest.ends_with(')') || !rest[open + 2..].starts_with("nfs") {
                return None;
            }
            Some((source.to_owned(), PathBuf::from(&rest[..open])))
        })
        .collect()
}

/// The process that made the mount of `source`, when it is one of ours.
fn export_pid(source: &str) -> Option<u32> {
    let rest = source
        .strip_prefix("127.0.0.1:")?
        .strip_prefix(EXPORT_PREFIX)?;
    let (pid, token) = rest.split_once('-')?;
    if !mount_name(token) {
        return None;
    }
    pid.parse().ok()
}

fn alive(pid: u32) -> bool {
    Command::new(KILL)
        .arg("-0")
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Unmounts the mounts in `root` and in its [`PASTE`] whose program is gone
/// and removes their folders, and the empty folders of mounts gone already.
/// Those of a program still running stay.
pub fn clear_stale(root: &Path, log: Log) {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
    let paste = root.join(PASTE);
    let listed = list_mounts().unwrap_or_default();
    for (source, dir) in parse_mounts(&listed) {
        let ours = dir.parent().is_some_and(|p| p == root || p == paste)
            && dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(mount_name);
        let Some(pid) = export_pid(&source).filter(|_| ours) else {
            continue;
        };
        if pid == std::process::id() || alive(pid) {
            continue;
        }
        log(format_args!(
            "unmounting {}, left by a run gone",
            dir.display()
        ));
        if let Err(e) = unmount(&dir, true) {
            log(format_args!("cannot unmount {}: {e}", dir.display()));
        }
        let _ = fs::remove_dir(&dir);
    }
    for folder in [&root, &paste] {
        let Ok(list) = fs::read_dir(folder) else {
            continue;
        };
        for e in list.flatten() {
            if e.file_name().to_str().is_some_and(mount_name) {
                // Empty when nothing is mounted there; a live mount refuses.
                let _ = fs::remove_dir(e.path());
            }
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

/// The files of a [`Feed`] mounted for the clipboard: see the module
/// comment. Dropping it unmounts them at once: by force when a file of it
/// is open.
pub struct Mount {
    server: Arc<Server>,
    feed: Arc<Feed>,
    dir: PathBuf,
    paths: Vec<PathBuf>,
    mounted: bool,
}

impl Mount {
    /// Mounts the copy of `feed` under [`root`]; `paths` are the top-level
    /// entries the clipboard carries, in `feed.dir()`.
    pub fn new(paths: &[PathBuf], feed: Arc<Feed>) -> Result<Mount, String> {
        let root = root().ok_or("no folder to mount in: HOME is not set")?;
        Mount::at(&root, paths, feed)
    }

    /// [`Mount::new`] under `root` in place of [`root`].
    pub fn at(root: &Path, paths: &[PathBuf], feed: Arc<Feed>) -> Result<Mount, String> {
        Mount::at_with(root, paths, feed, PROVE_WITHIN)
    }

    /// [`Mount::at`], giving connections `prove_within` (see
    /// [`PROVE_WITHIN`]).
    fn at_with(
        root: &Path,
        paths: &[PathBuf],
        feed: Arc<Feed>,
        prove_within: Duration,
    ) -> Result<Mount, String> {
        let names = top_names(paths, &feed)?;
        let dir = root.join(format!("{:016x}", feed.id()));
        fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        let made = fs::metadata(&dir)
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))
            .and_then(|meta| {
                let source = FeedSource::new(feed.clone());
                let mut server = Server::new(
                    feed.id(),
                    feed.entries(),
                    source,
                    (meta.uid(), meta.gid()),
                    HOLD,
                )?;
                server.prove_within = prove_within;
                Ok(server)
            });
        let server = match made {
            Ok(m) => m,
            Err(e) => {
                let _ = fs::remove_dir(&dir);
                return Err(e);
            }
        };
        let mut m = Mount {
            server: Arc::new(server),
            feed,
            paths: names.iter().map(|n| dir.join(n)).collect(),
            dir,
            mounted: false,
        };
        // Dropping `m` on an error stops the server and removes the folder.
        m.server.phase.store(MOUNTING, Ordering::SeqCst);
        let addr = m
            .server
            .start()
            .map_err(|e| format!("cannot serve NFS: {e}"))?;
        debug_assert_eq!(addr.port(), m.server.port.load(Ordering::SeqCst));
        if let Err(e) = mount_nfs(&m.server, &m.dir) {
            m.server.phase.store(SHUT, Ordering::SeqCst);
            return Err(format!("cannot mount {}: {e}", m.dir.display()));
        }
        m.server.phase.store(OPEN, Ordering::SeqCst);
        m.mounted = true;
        mounted_now(&m.dir);
        Ok(m)
    }

    /// Where the clipboard's entries are in the mount.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Keeps the mount until the target is done with it, on a thread of
    /// its own.
    pub fn keep(self, log: Log) {
        let dir = self.dir.clone();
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

    fn watch(mut self, t: Times, log: Log) {
        let dir = self.dir.clone();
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
            let what = next(failed, &lock(&self.server.seen), ended, now, &t);
            match what {
                Next::Wait => {}
                Next::Unmount if now < retry => {}
                Next::Unmount => match unmount(&dir, false) {
                    Ok(()) => {
                        self.mounted = false;
                        break;
                    }
                    Err(Failed::Refused(e)) => {
                        if !refused {
                            log(format_args!("{} still in use, kept: {e}", dir.display()));
                            refused = true;
                        }
                        retry = now + t.busy_retry;
                    }
                    Err(e @ Failed::CannotRun(_)) => {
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
        // Unmounts when not unmounted yet, by force if refused, and removes
        // the folder.
        drop(self);
        log(format_args!("{} unmounted", dir.display()));
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        // Before the server goes: the system asks it while unmounting.
        if self.mounted {
            let _ = unmount_gently(&self.dir);
        }
        unmounted_now(&self.dir);
        self.server.stop();
        let _ = fs::remove_dir(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// A folder removed again when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            static N: AtomicU64 = AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "floe-nfs-test-{tag}-{}-{}",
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

    fn file(name: &str, size: u64) -> Entry {
        Entry {
            name: name.into(),
            size,
            dir: false,
            src: None,
            meta: Default::default(),
        }
    }

    fn folder(name: &str) -> Entry {
        Entry {
            name: name.into(),
            size: 0,
            dir: true,
            src: None,
            meta: Default::default(),
        }
    }

    fn data(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| ((i % 251) as u8).wrapping_add(seed))
            .collect()
    }

    /// A copy whose bytes and state the test sets.
    struct FakeSource {
        bodies: Vec<Vec<u8>>,
        have: Mutex<Vec<Have>>,
        begun: AtomicBool,
    }

    impl FakeSource {
        fn new(bodies: Vec<Vec<u8>>) -> Arc<FakeSource> {
            let have = vec![Have::Coming { upto: 0 }; bodies.len()];
            Arc::new(FakeSource {
                bodies,
                have: Mutex::new(have),
                begun: AtomicBool::new(false),
            })
        }

        fn set(&self, index: usize, have: Have) {
            lock(&self.have)[index] = have;
        }
    }

    impl Source for FakeSource {
        fn have(&self, index: usize) -> Have {
            lock(&self.have)[index].clone()
        }

        fn read(&self, index: usize, offset: u64, len: usize) -> io::Result<Vec<u8>> {
            let b = &self.bodies[index];
            let at = offset as usize;
            Ok(b[at..(at + len).min(b.len())].to_vec())
        }

        fn read_begins(&self) {
            self.begun.store(true, Ordering::SeqCst);
        }
    }

    /// A call of `proc_` of `prog`/`vers` with AUTH_SYS and `args`.
    fn call(xid: u32, prog: u32, vers: u32, proc_: u32, args: &[u8]) -> Vec<u8> {
        let mut m = Vec::new();
        for v in [xid, MSG_CALL, RPC_VERSION, prog, vers, proc_, AUTH_SYS] {
            m.put_u32(v);
        }
        let mut cred = Vec::new();
        cred.put_u32(7);
        cred.put_opaque(b"mac");
        for v in [501, 20, 1, 20] {
            cred.put_u32(v);
        }
        m.put_opaque(&cred);
        m.put_u32(AUTH_NONE);
        m.put_opaque(&[]);
        m.extend_from_slice(args);
        m
    }

    /// The reply to `xid` accepted with `stat`: what follows.
    fn accepted_body(reply: &[u8], xid: u32, stat: u32) -> Vec<u8> {
        let mut d = Dec(reply);
        assert_eq!(d.u32(), Ok(xid));
        assert_eq!(d.u32(), Ok(MSG_REPLY));
        assert_eq!(d.u32(), Ok(MSG_ACCEPTED));
        assert_eq!(d.u32(), Ok(AUTH_NONE));
        assert_eq!(d.opaque(MAX_AUTH), Ok(&[][..]));
        assert_eq!(d.u32(), Ok(stat));
        d.0.to_vec()
    }

    fn reply(out: Out) -> Vec<u8> {
        match out {
            Out::Reply(r) => r,
            Out::Hold(h) => panic!("held {h:?}"),
            Out::Nothing => panic!("no reply"),
        }
    }

    fn body(s: &Server, xid: u32, prog: u32, vers: u32, proc_: u32, args: &[u8]) -> Vec<u8> {
        accepted_body(
            &reply(s.handle(&call(xid, prog, vers, proc_, args))),
            xid,
            ACCEPT_SUCCESS,
        )
    }

    fn nfs(s: &Server, proc_: u32, args: &[u8]) -> Vec<u8> {
        body(s, 9, NFS_PROG, NFS_VERSION, proc_, args)
    }

    fn fh_args(fh: &[u8], rest: &[u8]) -> Vec<u8> {
        let mut a = Vec::new();
        a.put_opaque(fh);
        a.extend_from_slice(rest);
        a
    }

    /// The attributes of a `post_op_attr`: (type, mode, size, fileid).
    fn read_attr(d: &mut Dec) -> Option<(u32, u32, u64, u64)> {
        if !d.bool().unwrap() {
            return None;
        }
        let (ty, mode) = (d.u32().unwrap(), d.u32().unwrap());
        for _ in 0..3 {
            d.u32().unwrap();
        }
        let size = d.u64().unwrap();
        d.u64().unwrap();
        d.u64().unwrap();
        d.u64().unwrap();
        let fileid = d.u64().unwrap();
        for _ in 0..6 {
            d.u32().unwrap();
        }
        Some((ty, mode, size, fileid))
    }

    fn server(entries: &[Entry], source: Arc<dyn Source>) -> Server {
        Server::new(0x2a, entries, source, (501, 20), Duration::from_millis(300)).unwrap()
    }

    /// The handle of `name` in the folder of handle `dir`.
    fn lookup(s: &Server, dir: &[u8], name: &str) -> Result<Vec<u8>, u32> {
        let mut rest = Vec::new();
        rest.put_opaque(name.as_bytes());
        let b = nfs(s, NFSPROC3_LOOKUP, &fh_args(dir, &rest));
        let mut d = Dec(&b);
        match d.u32().unwrap() {
            NFS3_OK => Ok(d.opaque(FHSIZE).unwrap().to_vec()),
            e => Err(e),
        }
    }

    /// A READ: (status, data, eof), or `None` when held.
    fn read(s: &Server, fh: &[u8], offset: u64, count: u32) -> Option<(u32, Vec<u8>, bool)> {
        let mut rest = Vec::new();
        rest.put_u64(offset);
        rest.put_u32(count);
        match s.handle(&call(
            5,
            NFS_PROG,
            NFS_VERSION,
            NFSPROC3_READ,
            &fh_args(fh, &rest),
        )) {
            Out::Hold(_) => None,
            out => Some(read_reply(&accepted_body(&reply(out), 5, ACCEPT_SUCCESS))),
        }
    }

    fn read_reply(b: &[u8]) -> (u32, Vec<u8>, bool) {
        let mut d = Dec(b);
        let status = d.u32().unwrap();
        read_attr(&mut d);
        if status != NFS3_OK {
            return (status, Vec::new(), false);
        }
        let n = d.u32().unwrap();
        let eof = d.bool().unwrap();
        let data = d.opaque(RTMAX as usize).unwrap().to_vec();
        assert_eq!(n as usize, data.len());
        (status, data, eof)
    }

    #[test]
    fn xdr_reads_what_it_writes_and_refuses_what_is_short_or_too_long() {
        let mut b = Vec::new();
        b.put_u32(7);
        b.put_u64(0x0102_0304_0506_0708);
        b.put_bool(true);
        b.put_opaque(b"abcde");
        b.put_opaque(b"");
        assert_eq!(b.len(), 4 + 8 + 4 + 4 + 8 + 4);
        assert_eq!(&b[20..28], b"abcde\0\0\0");
        let mut d = Dec(&b);
        assert_eq!(d.u32(), Ok(7));
        assert_eq!(d.u64(), Ok(0x0102_0304_0506_0708));
        assert_eq!(d.bool(), Ok(true));
        assert_eq!(d.opaque(5), Ok(&b"abcde"[..]));
        assert_eq!(d.opaque(5), Ok(&b""[..]));
        assert_eq!(d.u32(), Err(Garbage), "nothing left");

        let mut d = Dec(&b[16..]);
        assert_eq!(d.opaque(4), Err(Garbage), "longer than allowed");
        assert_eq!(Dec(&b[16..22]).opaque(5), Err(Garbage), "cut short");
        assert_eq!(Dec(&[0, 0, 0, 2]).bool(), Err(Garbage));
        assert_eq!(Dec(&[0, 0, 1]).u32(), Err(Garbage));
    }

    #[test]
    fn a_record_of_fragments_is_joined_and_one_too_long_refused() {
        let mut wire = Vec::new();
        wire.put_u32(3);
        wire.extend_from_slice(b"abc");
        wire.put_u32(LAST_FRAGMENT | 2);
        wire.extend_from_slice(b"de");
        wire.extend_from_slice(&record(b"next"));
        let mut r = &wire[..];
        assert_eq!(read_record(&mut r, 100).unwrap(), b"abcde");
        assert_eq!(read_record(&mut r, 100).unwrap(), b"next");
        assert!(read_record(&mut r, 100).is_err(), "the end");

        let mut r = &wire[..];
        assert_eq!(
            read_record(&mut r, 4).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut r = &record(b"short")[..7];
        assert!(read_record(&mut r, 100).is_err(), "cut short");
        // Says 4 MiB, sends 3 bytes.
        let mut wire = Vec::new();
        wire.put_u32(LAST_FRAGMENT | (4 << 20));
        wire.extend_from_slice(b"abc");
        let mut r = &wire[..];
        assert_eq!(
            read_record(&mut r, MAX_RECORD).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn calls_are_refused_for_a_wrong_version_flavor_or_program() {
        let s = server(&[file("a", 1)], FakeSource::new(vec![vec![1]]));
        // RPC version 3.
        let mut m = call(1, NFS_PROG, 3, 0, &[]);
        m[8..12].copy_from_slice(&3u32.to_be_bytes());
        let mut want = Vec::new();
        for v in [1, MSG_REPLY, MSG_DENIED, RPC_MISMATCH, 2, 2] {
            want.put_u32(v);
        }
        assert_eq!(reply(s.handle(&m)), want);
        // RPCSEC_GSS.
        let mut m = call(2, NFS_PROG, 3, 0, &[]);
        m[24..28].copy_from_slice(&6u32.to_be_bytes());
        let mut want = Vec::new();
        for v in [2, MSG_REPLY, MSG_DENIED, AUTH_ERROR, AUTH_TOOWEAK] {
            want.put_u32(v);
        }
        assert_eq!(reply(s.handle(&m)), want);
        // A reply, and bytes that are no message: no answer.
        assert!(matches!(s.handle(&success(3, &[])), Out::Nothing));
        assert!(matches!(s.handle(&[1, 2]), Out::Nothing));
        // Cut in the header.
        let m = call(4, NFS_PROG, 3, 0, &[]);
        accepted_body(&reply(s.handle(&m[..30])), 4, GARBAGE_ARGS);

        accepted_body(
            &reply(s.handle(&call(5, 100_021, 4, 0, &[]))),
            5,
            PROG_UNAVAIL,
        );
        let b = accepted_body(
            &reply(s.handle(&call(6, NFS_PROG, 4, 0, &[]))),
            6,
            PROG_MISMATCH,
        );
        assert_eq!(b, [0, 0, 0, 3, 0, 0, 0, 3]);
        accepted_body(
            &reply(s.handle(&call(7, NFS_PROG, 3, 22, &[]))),
            7,
            PROC_UNAVAIL,
        );
        accepted_body(
            &reply(s.handle(&call(8, NFS_PROG, 3, 1, &[0, 0]))),
            8,
            GARBAGE_ARGS,
        );
        assert!(body(&s, 9, NFS_PROG, 3, NFSPROC3_NULL, &[]).is_empty());
        assert!(body(&s, 10, MOUNT_PROG, 3, 0, &[]).is_empty());
    }

    #[test]
    fn mnt_gives_the_root_only_for_the_export_once_while_mounting() {
        let s = server(&[file("a", 1)], FakeSource::new(vec![vec![1]]));
        let mnt = |path: &str| {
            let mut a = Vec::new();
            a.put_opaque(path.as_bytes());
            body(&s, 1, MOUNT_PROG, MOUNT_VERSION, 1, &a)
        };
        assert!(
            s.export
                .starts_with(&format!("/floe-{}-", std::process::id()))
        );
        assert_eq!(
            export_pid(&format!("127.0.0.1:{}", s.export)),
            Some(std::process::id())
        );
        assert_eq!(mnt(&s.export), MNT3ERR_ACCES.to_be_bytes(), "not mounting");
        s.mnt_open.store(true, Ordering::SeqCst);
        assert_eq!(mnt("/"), MNT3ERR_NOENT.to_be_bytes());
        let b = mnt(&s.export);
        let mut d = Dec(&b);
        assert_eq!(d.u32(), Ok(MNT3_OK));
        assert_eq!(d.opaque(FHSIZE), Ok(&s.handle_of(0)[..]));
        assert_eq!(d.u32(), Ok(2));
        assert_eq!((d.u32(), d.u32()), (Ok(AUTH_NONE), Ok(AUTH_SYS)));
        assert_eq!(mnt(&s.export), MNT3ERR_ACCES.to_be_bytes(), "given once");
        assert!(!s.mnt_open.load(Ordering::SeqCst));
        // EXPORT lists nothing; UMNT takes its path.
        assert_eq!(body(&s, 2, MOUNT_PROG, 3, 5, &[]), [0, 0, 0, 0]);
        let mut a = Vec::new();
        a.put_opaque(s.export.as_bytes());
        assert!(body(&s, 3, MOUNT_PROG, 3, 3, &a).is_empty());
        // The port mapper points at this port for NFS and MOUNT over TCP.
        s.port.store(2049, Ordering::SeqCst);
        let getport = |prog: u32, prot: u32| {
            let mut a = Vec::new();
            for v in [prog, 3, prot, 0] {
                a.put_u32(v);
            }
            body(&s, 4, PMAP_PROG, 2, 3, &a)
        };
        assert_eq!(getport(MOUNT_PROG, IPPROTO_TCP), 2049u32.to_be_bytes());
        assert_eq!(getport(NFS_PROG, 17), [0; 4]);
        assert_eq!(getport(100_021, IPPROTO_TCP), [0; 4]);
    }

    #[test]
    fn while_mounting_only_the_root_is_answered_and_after_a_failed_mount_nothing() {
        let body = data(1000, 4);
        let src = FakeSource::new(vec![body.clone()]);
        src.set(0, Have::Done);
        let s = server(&[file("a.bin", 1000)], src);
        let root = s.handle_of(0);
        let fa = s.handle_of(1);
        let status = |b: Vec<u8>| u32::from_be_bytes(b[..4].try_into().unwrap());
        let mut name = Vec::new();
        name.put_opaque(b"a.bin");

        s.phase.store(MOUNTING, Ordering::SeqCst);
        assert_eq!(
            status(nfs(&s, NFSPROC3_GETATTR, &fh_args(&root, &[]))),
            NFS3_OK
        );
        assert_eq!(
            status(nfs(&s, NFSPROC3_FSINFO, &fh_args(&root, &[]))),
            NFS3_OK
        );
        assert_eq!(
            status(nfs(&s, NFSPROC3_PATHCONF, &fh_args(&root, &[]))),
            NFS3_OK
        );
        assert_eq!(
            status(nfs(
                &s,
                NFSPROC3_ACCESS,
                &fh_args(&root, &1u32.to_be_bytes())
            )),
            NFS3_OK
        );
        for (proc_, fh, rest) in [
            (NFSPROC3_LOOKUP, &root, name.clone()),
            (
                NFSPROC3_READDIR,
                &root,
                readdir_args(&[], 0, &[4096])[4..].to_vec(),
            ),
            (NFSPROC3_GETATTR, &fa, Vec::new()),
        ] {
            let b = nfs(&s, proc_, &fh_args(fh, &rest));
            assert_eq!(status(b), NFS3ERR_JUKEBOX, "proc {proc_}");
        }
        assert_eq!(
            read(&s, &fa, 0, 100),
            Some((NFS3ERR_JUKEBOX, Vec::new(), false)),
            "no bytes"
        );
        let fsstat = || {
            let b = nfs(&s, NFSPROC3_FSSTAT, &fh_args(&root, &[]));
            let mut d = Dec(&b);
            assert_eq!(d.u32(), Ok(NFS3_OK));
            read_attr(&mut d).unwrap();
            let total = d.u64().unwrap();
            d.u64().unwrap();
            d.u64().unwrap();
            (total, d.u64().unwrap())
        };
        assert_eq!(fsstat(), (0, 0), "no sizes while mounting");

        s.phase.store(SHUT, Ordering::SeqCst);
        assert_eq!(
            status(nfs(&s, NFSPROC3_GETATTR, &fh_args(&root, &[]))),
            NFS3ERR_STALE
        );
        assert_eq!(
            read(&s, &fa, 0, 100),
            Some((NFS3ERR_STALE, Vec::new(), false))
        );
        assert!(nfs(&s, NFSPROC3_NULL, &[]).is_empty());

        s.phase.store(OPEN, Ordering::SeqCst);
        assert_eq!(
            read(&s, &fa, 0, 100),
            Some((NFS3_OK, body[..100].to_vec(), false))
        );
        assert_eq!(fsstat(), (1000, 2));
    }

    #[test]
    fn handles_carry_the_key_and_others_are_bad_or_stale() {
        let h = handle(0xfeed, 0x2a, 3);
        assert_eq!(h.len(), HANDLE_LEN);
        assert_eq!(node_of(&h, 0xfeed, 0x2a, 4), Ok(3));
        assert_eq!(
            node_of(&h, 0xfeed, 0x2a, 3),
            Err(NFS3ERR_STALE),
            "no node 3"
        );
        assert_eq!(
            node_of(&h, 0xbeef, 0x2a, 4),
            Err(NFS3ERR_STALE),
            "other key"
        );
        assert_eq!(
            node_of(&h, 0xfeed, 0x2b, 4),
            Err(NFS3ERR_STALE),
            "other copy"
        );
        assert_eq!(node_of(&h[..19], 0xfeed, 0x2a, 4), Err(NFS3ERR_BADHANDLE));

        let s = server(&[file("a", 1)], FakeSource::new(vec![vec![1]]));
        let other = handle(s.key ^ 1, s.id, 0);
        let b = nfs(&s, NFSPROC3_GETATTR, &fh_args(&other, &[]));
        assert_eq!(b, NFS3ERR_STALE.to_be_bytes());
        let b = nfs(&s, NFSPROC3_ACCESS, &fh_args(&[1, 2, 3], &[0, 0, 0, 1]));
        assert_eq!(
            b,
            [0, 0, 0x27, 0x11, 0, 0, 0, 0],
            "BADHANDLE, no attributes"
        );
    }

    #[test]
    fn the_tree_makes_up_missing_folders_and_refuses_bad_names() {
        let tree = Tree::build(&[file("a.txt", 3), folder("d"), file("d/e/f.bin", 9)]).unwrap();
        let d = tree.child(0, "d").unwrap();
        let e = tree.child(d, "e").unwrap();
        let f = tree.child(e, "f.bin").unwrap();
        assert_eq!(tree.kind(e), Kind::Dir);
        assert_eq!(tree.kind(f), Kind::File { index: 2, size: 9 });
        assert_eq!(tree.nodes[f as usize].parent, e);
        assert_eq!(tree.nodes[0].children.len(), 2);
        for bad in ["", "a//b", "./a", "a/..", "/a", "a/"] {
            assert!(Tree::build(&[file(bad, 1)]).is_err(), "{bad:?} let through");
        }
        assert!(
            Tree::build(&[file(&"x".repeat(256), 1)]).is_err(),
            "too long"
        );
        // A part counts in UTF-16 units, as a copy names it on macOS:
        // 255 Hangul syllables are 765 bytes.
        assert!(Tree::build(&[file(&"\u{d55c}".repeat(255), 1)]).is_ok());
        assert!(Tree::build(&[file(&"\u{d55c}".repeat(256), 1)]).is_err());
        assert!(Tree::build(&[file("a", 1), file("a", 1)]).is_err());
        assert!(Tree::build(&[file("a", 1), file("a/b", 1)]).is_err());
        assert!(Tree::build(&[folder("a"), folder("a")]).is_ok());
    }

    #[test]
    fn a_read_gives_what_came_to_the_end_of_the_file_and_fails_with_the_copy() {
        const S: u64 = 3 * 64 * 1024;
        let coming = |upto| Have::Coming { upto };
        let cases = [
            // (offset, count, have, plan)
            (0, 100, coming(0), Plan::Hold),
            (
                0,
                100,
                coming(40),
                Plan::Give {
                    len: 40,
                    eof: false,
                },
            ),
            (
                10,
                100,
                coming(40),
                Plan::Give {
                    len: 30,
                    eof: false,
                },
            ),
            (40, 100, coming(40), Plan::Hold),
            (
                0,
                100,
                coming(S),
                Plan::Give {
                    len: 100,
                    eof: false,
                },
            ),
            // All of the file in, the copy not checked yet: its end goes.
            (S - 10, 100, coming(S), Plan::Give { len: 10, eof: true }),
            (S, 100, coming(S), Plan::Give { len: 0, eof: true }),
            (
                S - 10,
                100,
                coming(S - 5),
                Plan::Give { len: 5, eof: false },
            ),
            (S - 5, 100, coming(S - 5), Plan::Hold),
            (S - 10, 100, Have::Done, Plan::Give { len: 10, eof: true }),
            (
                S - 100,
                100,
                Have::Done,
                Plan::Give {
                    len: 100,
                    eof: true,
                },
            ),
            (
                S - 101,
                100,
                Have::Done,
                Plan::Give {
                    len: 100,
                    eof: false,
                },
            ),
            (S, 100, Have::Done, Plan::Give { len: 0, eof: true }),
            (S + 5, 100, Have::Done, Plan::Give { len: 0, eof: true }),
            (0, 100, Have::Failed("x".into()), Plan::Fail),
        ];
        for (i, (offset, count, have, want)) in cases.into_iter().enumerate() {
            assert_eq!(plan_read(offset, count, S, &have), want, "case {i}");
        }
        // A small file all in, and an empty one: to the end at once.
        assert_eq!(
            plan_read(0, 100, 10, &coming(10)),
            Plan::Give { len: 10, eof: true }
        );
        assert_eq!(
            plan_read(0, 100, 0, &coming(0)),
            Plan::Give { len: 0, eof: true }
        );
        assert_eq!(
            plan_read(0, 100, 0, &Have::Done),
            Plan::Give { len: 0, eof: true }
        );
    }

    #[test]
    fn attributes_say_when_a_file_was_changed_and_that_it_runs_once_checked() {
        let with = |name: &str, modified, exec| Entry {
            meta: FileMeta { modified, exec },
            ..file(name, 1)
        };
        let entries = [
            with("run", Some((1_000_000_000, 5)), Some(true)),
            with("old", Some((-1, 5)), Some(false)),
            with("far", Some((1 << 32, 5)), None),
        ];
        let src = FakeSource::new(vec![vec![0]; 3]);
        let s = server(&entries, src.clone());
        // The mode, the time of the last read and of the last change.
        let attr = |name: &str| {
            let fh = lookup(&s, &s.handle_of(0), name).unwrap();
            let b = nfs(&s, NFSPROC3_GETATTR, &fh_args(&fh, &[]));
            let words: Vec<u32> = b
                .chunks(4)
                .map(|c| u32::from_be_bytes(c.try_into().unwrap()))
                .collect();
            let n = words.len();
            (
                words[2],
                (words[n - 6], words[n - 5]),
                (words[n - 4], words[n - 3]),
            )
        };
        src.set(0, Have::Coming { upto: 1 });
        assert_eq!(attr("run"), (0o644, s.time, (1_000_000_000, 5)));
        src.set(0, Have::Done);
        assert_eq!(attr("run").0, meta::runnable(0o644));
        src.set(1, Have::Done);
        assert_eq!(attr("old"), (0o644, s.time, s.time));
        assert_eq!(attr("far"), (0o644, s.time, s.time));
    }

    #[test]
    fn lookup_getattr_access_and_reads_of_a_tree() {
        let a = data(65_536 + 1000, 1);
        let b = data(65_536 + 500, 2);
        let entries = [
            file("a.bin", a.len() as u64),
            folder("d"),
            file("d/b.bin", b.len() as u64),
        ];
        let src = FakeSource::new(vec![a.clone(), Vec::new(), b.clone()]);
        let s = server(&entries, src.clone());
        let root = s.handle_of(0);
        let fa = lookup(&s, &root, "a.bin").unwrap();
        let d = lookup(&s, &root, "d").unwrap();
        let fb = lookup(&s, &d, "b.bin").unwrap();
        assert_eq!(lookup(&s, &d, ".."), Ok(root.to_vec()));
        assert_eq!(lookup(&s, &d, "."), Ok(d.clone()));
        assert_eq!(lookup(&s, &root, "b.bin"), Err(NFS3ERR_NOENT));
        assert_eq!(lookup(&s, &fa, "x"), Err(NFS3ERR_NOTDIR));

        let g = nfs(&s, NFSPROC3_GETATTR, &fh_args(&fb, &[]));
        let mut dec = Dec(&g);
        assert_eq!(dec.u32(), Ok(NFS3_OK));
        let mut with_flag = vec![0, 0, 0, 1];
        with_flag.extend_from_slice(dec.0);
        let attr = read_attr(&mut Dec(&with_flag)).unwrap();
        assert_eq!(attr, (NF3REG, 0o644, b.len() as u64, 4));
        let g = nfs(&s, NFSPROC3_GETATTR, &fh_args(&d, &[]));
        assert_eq!(&g[..12], [0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0x01, 0xed]);

        let access = |fh: &[u8]| {
            let b = nfs(&s, NFSPROC3_ACCESS, &fh_args(fh, &0x3fu32.to_be_bytes()));
            u32::from_be_bytes(b[b.len() - 4..].try_into().unwrap())
        };
        assert_eq!(access(&fa), ACCESS3_READ);
        assert_eq!(access(&d), ACCESS3_READ | ACCESS3_LOOKUP | ACCESS3_EXECUTE);

        // Nothing came yet: held; the read tells the copy it is read.
        assert_eq!(read(&s, &fa, 0, 100), None);
        assert!(src.begun.load(Ordering::SeqCst));
        assert_eq!(lock(&s.seen).reading, 1, "held");
        s.answered();
        src.set(0, Have::Coming { upto: 600 });
        src.set(
            2,
            Have::Coming {
                upto: b.len() as u64,
            },
        );
        assert_eq!(
            read(&s, &fa, 0, 100),
            Some((NFS3_OK, a[..100].to_vec(), false))
        );
        assert_eq!(
            read(&s, &fa, 550, 100),
            Some((NFS3_OK, a[550..600].to_vec(), false))
        );
        assert_eq!(read(&s, &fa, 600, 100), None, "not in yet");
        s.answered();
        // All of a file in, the copy not checked yet: to its end.
        let (st, got, eof) = read(&s, &fb, 0, 100_000).unwrap();
        assert_eq!((st, eof), (NFS3_OK, true));
        assert!(got == b, "the whole file");
        assert_eq!(lock(&s.seen).ended, vec![false, true, true]);
        assert_eq!(lock(&s.seen).reading, 0);
        src.set(0, Have::Failed("SHA-256 does not match".into()));
        assert_eq!(read(&s, &fa, 0, 100), Some((NFS3ERR_IO, Vec::new(), false)));
        assert_eq!(
            read(&s, &d, 0, 100),
            Some((NFS3ERR_ISDIR, Vec::new(), false))
        );

        // Writes are refused, with no attributes.
        let mut wcc = NFS3ERR_ROFS.to_be_bytes().to_vec();
        wcc.extend_from_slice(&[0; 8]);
        for p in [2, 7, 8, 9, 12, 13, 21] {
            assert_eq!(nfs(&s, p, &fh_args(&fa, &[])), wcc, "proc {p}");
        }
        assert_eq!(nfs(&s, 14, &[]).len(), 4 + 16);
        assert_eq!(nfs(&s, 15, &[]).len(), 4 + 12);
    }

    /// The (fileid, name, cookie, handle) of a READDIR(PLUS) answer, and eof.
    fn listing(b: &[u8], plus: bool) -> (Vec<(u64, String, u64, Option<Vec<u8>>)>, bool) {
        let mut d = Dec(b);
        assert_eq!(d.u32(), Ok(NFS3_OK));
        read_attr(&mut d).unwrap();
        d.fixed(8).unwrap();
        let mut out = Vec::new();
        while d.bool().unwrap() {
            let id = d.u64().unwrap();
            let name = String::from_utf8(d.opaque(NAME_MAX).unwrap().to_vec()).unwrap();
            let cookie = d.u64().unwrap();
            let fh = plus.then(|| {
                read_attr(&mut d).unwrap();
                assert!(d.bool().unwrap());
                d.opaque(FHSIZE).unwrap().to_vec()
            });
            out.push((id, name, cookie, fh));
        }
        let eof = d.bool().unwrap();
        assert!(d.0.is_empty());
        (out, eof)
    }

    fn readdir_args(fh: &[u8], cookie: u64, counts: &[u32]) -> Vec<u8> {
        let mut rest = Vec::new();
        rest.put_u64(cookie);
        rest.extend_from_slice(&[0; 8]);
        for &c in counts {
            rest.put_u32(c);
        }
        fh_args(fh, &rest)
    }

    #[test]
    fn readdir_lists_in_pages_by_cookie() {
        let names: Vec<String> = (0..30).map(|i| format!("file-{i:02}.bin")).collect();
        let entries: Vec<Entry> = names.iter().map(|n| file(n, 5)).collect();
        let s = server(&entries, FakeSource::new(vec![vec![0; 5]; 30]));
        let root = s.handle_of(0);

        let b = nfs(&s, NFSPROC3_READDIR, &readdir_args(&root, 0, &[1 << 16]));
        let (all, eof) = listing(&b, false);
        assert!(eof);
        assert_eq!(all.len(), 32);
        assert_eq!((all[0].0, all[0].1.as_str()), (1, "."));
        assert_eq!((all[1].0, all[1].1.as_str()), (1, ".."));
        assert_eq!(
            (all[2].0, all[2].1.as_str(), all[2].2),
            (2, "file-00.bin", 3)
        );

        // Small pages, each taking up after the cookie of the last.
        let mut got = Vec::new();
        let mut cookie = 0;
        let mut pages = 0;
        loop {
            let b = nfs(&s, NFSPROC3_READDIR, &readdir_args(&root, cookie, &[400]));
            assert!(b.len() <= 400, "{} bytes", b.len());
            let (page, eof) = listing(&b, false);
            assert!(!page.is_empty());
            cookie = page.last().unwrap().2;
            got.extend(page);
            pages += 1;
            if eof {
                break;
            }
        }
        assert!(pages > 3, "{pages} pages");
        assert_eq!(got, all);
        // Too small for one entry.
        let b = nfs(&s, NFSPROC3_READDIR, &readdir_args(&root, 0, &[100]));
        assert_eq!(b[..4], NFS3ERR_TOOSMALL.to_be_bytes());
        // Past the end.
        let b = nfs(&s, NFSPROC3_READDIR, &readdir_args(&root, 99, &[4096]));
        assert_eq!(listing(&b, false), (Vec::new(), true));

        let b = nfs(
            &s,
            NFSPROC3_READDIRPLUS,
            &readdir_args(&root, 2, &[512, 1 << 16]),
        );
        let (plus, eof) = listing(&b, true);
        assert!(eof);
        assert_eq!(plus.len(), 30);
        let f = plus.iter().find(|e| e.1 == "file-07.bin").unwrap();
        assert_eq!(f.3.as_deref(), Some(&s.handle_of(8)[..]));
        assert_eq!(lookup(&s, &root, "file-07.bin").ok(), f.3);
    }

    #[test]
    fn fsinfo_fsstat_and_pathconf_answer() {
        let s = server(
            &[file("a", 10), file("b", 20)],
            FakeSource::new(vec![vec![]; 2]),
        );
        let root = s.handle_of(0);
        let b = nfs(&s, NFSPROC3_FSINFO, &fh_args(&root, &[]));
        let mut d = Dec(&b);
        assert_eq!(d.u32(), Ok(NFS3_OK));
        read_attr(&mut d).unwrap();
        assert_eq!((d.u32(), d.u32()), (Ok(RTMAX), Ok(RTPREF)));
        let b = nfs(&s, NFSPROC3_FSSTAT, &fh_args(&root, &[]));
        let mut d = Dec(&b);
        assert_eq!(d.u32(), Ok(NFS3_OK));
        read_attr(&mut d).unwrap();
        assert_eq!(d.u64(), Ok(30), "bytes in all");
        let b = nfs(&s, NFSPROC3_PATHCONF, &fh_args(&root, &[]));
        let mut d = Dec(&b);
        assert_eq!(d.u32(), Ok(NFS3_OK));
        read_attr(&mut d).unwrap();
        assert_eq!((d.u32(), d.u32()), (Ok(1), Ok(255)));
        let b = nfs(&s, NFSPROC3_READLINK, &fh_args(&root, &[]));
        assert_eq!(b[..4], NFS3ERR_INVAL.to_be_bytes());
    }

    /// A copy folder `<t>/000000000000002a` and a feed of `entries` into it.
    fn copy(t: &TempDir, entries: Vec<Entry>) -> Arc<Feed> {
        let dir = t.0.join("000000000000002a");
        fs::create_dir_all(&dir).unwrap();
        Feed::new(42, dir, Arc::from(entries))
    }

    /// An RPC client over TCP, for one call at a time.
    struct Client(TcpStream);

    impl Client {
        fn call(&mut self, xid: u32, proc_: u32, args: &[u8]) -> Vec<u8> {
            let m = call(xid, NFS_PROG, NFS_VERSION, proc_, args);
            self.0.write_all(&record(&m)).unwrap();
            let r = read_record(&mut self.0, MAX_RECORD).unwrap();
            accepted_body(&r, xid, ACCEPT_SUCCESS)
        }
    }

    #[test]
    fn over_tcp_a_feed_is_read_as_it_comes_the_client_asked_again_and_the_tail_checked() {
        let t = TempDir::new("tcp");
        let body = data(300_000, 3);
        let feed = copy(
            &t,
            vec![file("a.bin", body.len() as u64), file("b.bin", 10)],
        );
        let source = FeedSource::new(feed.clone());
        let hold = Duration::from_secs(2);
        let s = Arc::new(Server::new(42, feed.entries(), source.clone(), (501, 20), hold).unwrap());
        let addr = s.start().unwrap();
        let mut c = Client(TcpStream::connect(addr).unwrap());
        c.0.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut rest = Vec::new();
        rest.put_opaque(b"a.bin");
        let b = c.call(1, NFSPROC3_LOOKUP, &fh_args(&s.handle_of(0), &rest));
        let fh = Dec(&b[4..]).opaque(FHSIZE).unwrap().to_vec();
        let read_at = |c: &mut Client, xid: u32, offset: u64| {
            let mut rest = Vec::new();
            rest.put_u64(offset);
            rest.put_u32(64 << 10);
            read_reply(&c.call(xid, NFSPROC3_READ, &fh_args(&fh, &rest)))
        };

        // Nothing there: held, then "ask again".
        let started = Instant::now();
        assert_eq!(read_at(&mut c, 2, 0).0, NFS3ERR_JUKEBOX);
        assert!(started.elapsed() >= hold);
        assert!(feed.reading(), "a paste reads it");

        // Bytes that come while the read is held are given at once.
        let writer = {
            let (feed, body, s) = (feed.clone(), body.clone(), s.clone());
            thread::spawn(move || {
                assert!(soon(|| s.held.load(Ordering::SeqCst) == 1), "held");
                fs::write(feed.dir().join("a.bin"), &body[..100_000]).unwrap();
                feed.progress();
            })
        };
        let started = Instant::now();
        let (st, got, eof) = read_at(&mut c, 3, 0);
        assert!(started.elapsed() < hold, "not held to the end");
        writer.join().unwrap();
        assert_eq!((st, eof), (NFS3_OK, false));
        assert!(!got.is_empty() && got == body[..got.len()]);

        // Every byte on disk: all of it goes, its end too, before the check.
        fs::write(feed.dir().join("a.bin"), &body).unwrap();
        let mut all = got;
        let mut eof = false;
        while !eof {
            let (st, got, end) = read_at(&mut c, 4, all.len() as u64);
            assert_eq!(st, NFS3_OK);
            all.extend(got);
            eof = end;
        }
        assert!(all == body, "same bytes");
        assert_eq!(feed.state(), State::Coming);
        fs::write(feed.dir().join("b.bin"), b"0123456789").unwrap();
        feed.done();
        assert!(feed.wait().is_ok(), "in, checked");
        assert_eq!(lock(&s.seen).ended, vec![true, false]);
        assert_eq!(lock(&s.seen).reading, 0);

        s.stop();
        let mut buf = [0u8; 1];
        assert!(matches!(c.0.read(&mut buf), Ok(0) | Err(_)), "closed");
        // Stopping waits for the listening thread, which holds the listener;
        // a connection to its port could reach another test's server by then.
        assert!(lock(&s.listener).is_none(), "no more listening");
    }

    /// Waits up to 10 s for `f`.
    fn soon(f: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        f()
    }

    #[test]
    fn closed_connections_go_and_more_than_the_most_are_closed_at_once() {
        let s = Arc::new(server(&[file("a", 1)], FakeSource::new(vec![vec![1]])));
        let addr = s.start().unwrap();
        let open = |n: usize| -> Vec<Client> {
            (0..n)
                .map(|_| {
                    let c = TcpStream::connect(addr).unwrap();
                    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                    Client(c)
                })
                .collect()
        };
        let mut first = open(MAX_CONNS);
        assert!(soon(|| lock(&s.conns).len() == MAX_CONNS));
        // They show that they are the system's: none of them gives way.
        let root = fh_args(&s.handle_of(0), &[]);
        for c in &mut first {
            assert!(!c.call(9, NFSPROC3_GETATTR, &root).is_empty());
        }
        let mut over = open(1).pop().unwrap();
        let mut buf = [0u8; 1];
        let got = over.0.read(&mut buf);
        assert!(
            match &got {
                Ok(n) => *n == 0,
                Err(e) => !matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ),
            },
            "closed at once: {got:?}"
        );
        assert_eq!(lock(&s.conns).len(), MAX_CONNS);
        assert!(
            first[0].call(1, NFSPROC3_NULL, &[]).is_empty(),
            "the others go on"
        );
        first.truncate(MAX_CONNS - 5);
        assert!(
            soon(|| lock(&s.conns).len() == MAX_CONNS - 5),
            "{} left",
            lock(&s.conns).len()
        );
        let mut again = open(1).pop().unwrap();
        assert!(again.call(2, NFSPROC3_NULL, &[]).is_empty(), "room again");
        assert_eq!(lock(&s.conns).len(), MAX_CONNS - 4);
        s.stop();
        assert!(lock(&s.conns).is_empty());
    }

    /// Others on this computer that keep opening connections do not keep the
    /// system from the mount.
    #[test]
    fn one_more_takes_the_place_of_the_oldest_that_showed_nothing() {
        let s = Arc::new(server(&[file("a", 1)], FakeSource::new(vec![vec![1]])));
        let addr = s.start().unwrap();
        let connect = || {
            let c = TcpStream::connect(addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            Client(c)
        };
        let root = fh_args(&s.handle_of(0), &[]);
        let mut system = connect();
        assert!(!system.call(1, NFSPROC3_GETATTR, &root).is_empty());
        let mut others: Vec<Client> = (1..MAX_CONNS).map(|_| connect()).collect();
        assert!(soon(|| lock(&s.conns).len() == MAX_CONNS));
        let mut again = connect();
        assert!(!again.call(2, NFSPROC3_GETATTR, &root).is_empty());
        assert_eq!(lock(&s.conns).len(), MAX_CONNS);
        let mut buf = [0u8; 1];
        assert!(matches!(others[0].0.read(&mut buf), Ok(0) | Err(_)));
        assert!(others[1].call(3, NFSPROC3_NULL, &[]).is_empty(), "stays");
        assert!(!system.call(4, NFSPROC3_GETATTR, &root).is_empty());
        s.stop();
    }

    #[test]
    fn a_connection_that_shows_no_handle_in_time_is_closed() {
        let mut s = server(&[file("a", 1)], FakeSource::new(vec![vec![1]]));
        s.prove_within = Duration::from_millis(1500);
        let s = Arc::new(s);
        let addr = s.start().unwrap();
        let connect = || {
            let c = TcpStream::connect(addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            Client(c)
        };
        let (mut quiet, mut pinging, mut system) = (connect(), connect(), connect());
        let status = |b: Vec<u8>| u32::from_be_bytes(b[..4].try_into().unwrap());
        let root = s.handle_of(0);
        let wrong = handle(s.key ^ 1, s.id, 0);
        assert_eq!(
            status(system.call(1, NFSPROC3_GETATTR, &fh_args(&wrong, &[]))),
            NFS3ERR_STALE
        );
        assert_eq!(
            status(system.call(2, NFSPROC3_GETATTR, &fh_args(&root, &[]))),
            NFS3_OK
        );
        let started = Instant::now();
        let mut xid = 3;
        while started.elapsed() < Duration::from_millis(3000) {
            let _ = pinging
                .0
                .write_all(&record(&call(xid, NFS_PROG, 3, 0, &[])));
            xid += 1;
            thread::sleep(Duration::from_millis(100));
        }
        let closed = |c: &mut Client| {
            let mut buf = vec![0u8; 4096];
            loop {
                match c.0.read(&mut buf) {
                    Ok(0) => return true,
                    Ok(_) => continue,
                    Err(e) => {
                        return !matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        );
                    }
                }
            }
        };
        assert!(closed(&mut quiet), "quiet");
        assert!(closed(&mut pinging), "NULL calls show nothing");
        assert!(soon(|| lock(&s.conns).len() == 1));
        assert_eq!(
            status(system.call(xid, NFSPROC3_GETATTR, &fh_args(&root, &[]))),
            NFS3_OK,
            "the system's stays"
        );
        s.stop();
    }

    #[test]
    fn over_tcp_one_that_took_the_mnt_first_reads_nothing() {
        let t = TempDir::new("tcp-rogue");
        let body = data(300_000, 8);
        let feed = copy(&t, vec![file("a.bin", body.len() as u64)]);
        fs::write(feed.dir().join("a.bin"), &body).unwrap();
        feed.done();
        let source = FeedSource::new(feed.clone());
        let s = Arc::new(
            Server::new(
                42,
                feed.entries(),
                source,
                (501, 20),
                Duration::from_millis(300),
            )
            .unwrap(),
        );
        s.phase.store(MOUNTING, Ordering::SeqCst);
        let addr = s.start().unwrap();
        s.mnt_open.store(true, Ordering::SeqCst);
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut a = Vec::new();
        a.put_opaque(s.export.as_bytes());
        c.write_all(&record(&call(1, MOUNT_PROG, MOUNT_VERSION, 1, &a)))
            .unwrap();
        let b = accepted_body(&read_record(&mut c, MAX_RECORD).unwrap(), 1, ACCEPT_SUCCESS);
        let mut d = Dec(&b);
        assert_eq!(d.u32(), Ok(MNT3_OK), "it took the root handle");
        let root = d.opaque(FHSIZE).unwrap().to_vec();
        let mut c = Client(c);
        let mut name = Vec::new();
        name.put_opaque(b"a.bin");
        let lookup = |c: &mut Client, xid| {
            let b = c.call(xid, NFSPROC3_LOOKUP, &fh_args(&root, &name));
            u32::from_be_bytes(b[..4].try_into().unwrap())
        };
        let read_at = |c: &mut Client, xid| {
            let mut rest = Vec::new();
            rest.put_u64(0);
            rest.put_u32(4096);
            read_reply(&c.call(xid, NFSPROC3_READ, &fh_args(&s.handle_of(1), &rest)))
        };
        // While mounting: no names, no bytes.
        assert_eq!(lookup(&mut c, 2), NFS3ERR_JUKEBOX);
        assert_eq!(read_at(&mut c, 3), (NFS3ERR_JUKEBOX, Vec::new(), false));
        // The system's MNT was refused: the mount failed.
        s.phase.store(SHUT, Ordering::SeqCst);
        assert_eq!(lookup(&mut c, 4), NFS3ERR_STALE);
        assert_eq!(read_at(&mut c, 5), (NFS3ERR_STALE, Vec::new(), false));
        s.stop();
    }

    #[test]
    fn over_tcp_a_failed_copy_fails_the_held_read_with_io() {
        let t = TempDir::new("tcp-fail");
        let feed = copy(&t, vec![file("a.bin", 200_000)]);
        fs::write(feed.dir().join("a.bin"), data(1000, 1)).unwrap();
        let source = FeedSource::new(feed.clone());
        let s = Arc::new(
            Server::new(
                42,
                feed.entries(),
                source.clone(),
                (501, 20),
                Duration::from_secs(10),
            )
            .unwrap(),
        );
        let addr = s.start().unwrap();
        let mut c = Client(TcpStream::connect(addr).unwrap());
        c.0.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut rest = Vec::new();
        rest.put_u64(1000);
        rest.put_u32(4096);
        let failing = {
            let feed = feed.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(200));
                feed.fail("called off");
            })
        };
        let (st, _, _) = read_reply(&c.call(1, NFSPROC3_READ, &fh_args(&s.handle_of(1), &rest)));
        failing.join().unwrap();
        assert_eq!(st, NFS3ERR_IO);
        assert!(feed.wait().is_err(), "failed");
        s.stop();
    }

    #[test]
    fn a_copy_that_comes_again_after_it_stopped_is_read_on() {
        static STOPPED: AtomicBool = AtomicBool::new(true);
        let t = TempDir::new("again");
        let feed = copy(&t, vec![file("a.bin", 3000)]);
        fs::write(feed.dir().join("a.bin"), data(1000, 1)).unwrap();
        let source = FeedSource {
            feed: feed.clone(),
            checked: |feed| match STOPPED.load(Ordering::SeqCst) {
                true => Err(io::ErrorKind::TimedOut.into()),
                false => feed.checked(),
            },
        };
        assert!(matches!(source.have(0), Have::Failed(_)));
        STOPPED.store(false, Ordering::SeqCst);
        assert_eq!(source.have(0), Have::Coming { upto: 1000 });
        feed.done();
        assert_eq!(source.have(0), Have::Done);
    }

    #[test]
    #[ignore = "waits for clip::files::STALL"]
    fn over_tcp_a_copy_that_comes_again_after_a_minute_is_read_on() {
        let t = TempDir::new("tcp-again");
        let body = data(2000, 1);
        let feed = copy(&t, vec![file("a.bin", 2000)]);
        fs::write(feed.dir().join("a.bin"), &body[..1000]).unwrap();
        let source = FeedSource::new(feed.clone());
        let hold = Duration::from_secs(1);
        let s = Arc::new(Server::new(42, feed.entries(), source, (501, 20), hold).unwrap());
        let addr = s.start().unwrap();
        thread::sleep(clip::files::STALL + Duration::from_secs(1));
        let mut c = Client(TcpStream::connect(addr).unwrap());
        c.0.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut rest = Vec::new();
        rest.put_u64(1000);
        rest.put_u32(4096);
        let args = fh_args(&s.handle_of(1), &rest);
        let (st, _, _) = read_reply(&c.call(1, NFSPROC3_READ, &args));
        assert_eq!(st, NFS3ERR_IO, "stopped");
        fs::write(feed.dir().join("a.bin"), &body).unwrap();
        feed.progress();
        let (st, got, _) = read_reply(&c.call(2, NFSPROC3_READ, &args));
        assert_eq!(st, NFS3_OK, "came again");
        assert!(got == body[1000..]);
        s.stop();
    }

    #[test]
    fn a_mount_goes_when_read_or_failed_and_quiet_or_unread_long_enough() {
        let t = Times {
            check: Duration::from_millis(20),
            quiet: Duration::from_millis(300),
            unread: Duration::from_secs(30),
            hold_max: Duration::from_secs(60),
            busy_retry: Duration::from_millis(100),
        };
        let t0 = Instant::now();
        let s = |reading: usize, last_ms: u64, ended: &[bool]| Seen {
            last: t0 + Duration::from_millis(last_ms),
            reading,
            ended: ended.to_vec(),
        };
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let ended = at(1000);
        let all = [true, true];
        let some = [true, false];
        let cases = [
            (false, s(0, 0, &all), at(1100), Next::Wait),
            (false, s(0, 0, &all), at(1300), Next::Unmount),
            (false, s(0, 1200, &all), at(1400), Next::Wait),
            (false, s(1, 0, &all), at(9000), Next::Wait),
            (false, s(0, 0, &some), at(30_999), Next::Wait),
            (false, s(0, 0, &some), at(31_000), Next::Unmount),
            (true, s(0, 0, &some), at(1300), Next::Unmount),
            (false, s(0, 0, &some), at(61_000), Next::LetGo),
        ];
        for (i, (failed, seen, now, want)) in cases.into_iter().enumerate() {
            assert_eq!(next(failed, &seen, ended, now, &t), want, "case {i}");
        }
    }

    #[test]
    fn mounts_of_runs_gone_are_told_from_the_mount_list() {
        let list = "\
/dev/disk3s1s1 on / (apfs, sealed, local, read-only, journaled)
127.0.0.1:/floe-4242-00112233445566aa on /Users/a b/Library/Caches/floe/stream/paste/000000000000002a (nfs, nodev, nosuid, read-only, noexec, mounted by ab)
127.0.0.1:/ on /Users/runner/mnt-a (nfs, nodev, nosuid, mounted by runner)
map auto_home on /System/Volumes/Data/home (autofs, automounted, nobrowse)";
        let got = parse_mounts(list);
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0],
            (
                "127.0.0.1:/floe-4242-00112233445566aa".to_owned(),
                PathBuf::from("/Users/a b/Library/Caches/floe/stream/paste/000000000000002a")
            )
        );
        assert_eq!(export_pid(&got[0].0), Some(4242));
        assert_eq!(export_pid(&got[1].0), None, "not Floe's");
        assert_eq!(export_pid("127.0.0.1:/floe-12-xyz"), None);
        assert_eq!(export_pid("10.0.0.1:/floe-12-00112233445566aa"), None);
        assert!(alive(std::process::id()));
        assert!(mount_options(2049).contains("port=2049,mountport=2049"));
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

    /// Mounting for real: macOS only.
    #[cfg(target_os = "macos")]
    mod mac {
        use super::*;
        use std::fmt;
        use std::fs::OpenOptions;
        use std::io::BufRead;

        fn quiet(_: fmt::Arguments<'_>) {}

        const SHORT: Times = Times {
            check: Duration::from_millis(20),
            quiet: Duration::from_millis(300),
            unread: Duration::from_secs(30),
            hold_max: Duration::from_secs(60),
            busy_retry: Duration::from_millis(100),
        };

        fn mounted(dir: &Path) -> bool {
            let dir = fs::canonicalize(dir.parent().unwrap())
                .unwrap()
                .join(dir.file_name().unwrap());
            let out = Command::new(MOUNT).output().unwrap();
            parse_mounts(&String::from_utf8_lossy(&out.stdout))
                .iter()
                .any(|(_, d)| *d == dir)
        }

        fn until(f: impl Fn() -> bool, limit: Duration) -> bool {
            let deadline = Instant::now() + limit;
            while Instant::now() < deadline {
                if f() {
                    return true;
                }
                thread::sleep(Duration::from_millis(50));
            }
            f()
        }

        /// Writes `body` into `path` at about `rate` bytes a second,
        /// telling `feed` of each piece.
        fn write_slowly(feed: &Feed, path: &Path, body: &[u8], rate: usize) {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .unwrap();
            let piece = (rate / 10).max(1);
            for p in body.chunks(piece) {
                f.write_all(p).unwrap();
                feed.progress();
                thread::sleep(Duration::from_millis(100));
            }
        }

        #[test]
        fn names_past_255_bytes_but_not_255_utf16_units_are_read_through_the_mount() {
            let t = TempDir::new("mount-long");
            let names = [
                format!("{}.txt", "\u{d55c}".repeat(100)),
                "\u{d55c}".repeat(255),
            ];
            let bodies = [data(5000, 4), data(70_000, 5)];
            let feed = copy(
                &t,
                names
                    .iter()
                    .zip(&bodies)
                    .map(|(n, b)| file(n, b.len() as u64))
                    .collect(),
            );
            for (n, b) in names.iter().zip(&bodies) {
                fs::write(feed.dir().join(n), b).unwrap();
            }
            feed.done();
            let root = t.0.join("stream");
            let tops: Vec<PathBuf> = names.iter().map(|n| feed.dir().join(n)).collect();
            let m = Mount::at(&root, &tops, feed.clone()).unwrap();
            let dir = root.join("000000000000002a");
            let mut listed: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            listed.sort();
            let mut want = names.to_vec();
            want.sort();
            assert_eq!(listed, want);
            for (p, b) in m.paths().iter().zip(&bodies) {
                assert!(fs::read(p).unwrap() == *b, "{}", p.display());
            }
            drop(m);
            assert!(until(|| !mounted(&dir), Duration::from_secs(10)));
        }

        #[test]
        fn cp_copies_the_files_as_they_come_and_the_mount_goes_once_they_are_read() {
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
            assert!(fs::write(dir.join("d/new.txt"), b"x").is_err(), "read-only");

            let mut cp = Command::new("cp")
                .arg("-R")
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
                    write_slowly(&feed, &d.join("big.bin"), &big, 2 << 20);
                    fs::write(d.join("empty"), b"").unwrap();
                    write_slowly(&feed, &feed.dir().join("small.txt"), &small, 1 << 20);
                    written_tx.send(()).unwrap();
                    thread::sleep(Duration::from_secs(1));
                    feed.done();
                })
            };
            let keeper = m.spawn(SHORT, quiet).unwrap();
            thread::sleep(Duration::from_millis(300));
            assert_eq!(cp.try_wait().unwrap(), None, "cp waits for the files");
            written.recv().unwrap();
            assert!(cp.wait().unwrap().success());
            writer.join().unwrap();
            assert!(fs::read(out.join("d/big.bin")).unwrap() == big, "big");
            assert_eq!(fs::read(out.join("small.txt")).unwrap(), small);
            assert_eq!(fs::read(out.join("d/empty")).unwrap(), b"");

            assert!(until(|| keeper.is_finished(), Duration::from_secs(30)));
            keeper.join().unwrap();
            assert!(!mounted(&dir));
            assert!(!dir.exists());
        }

        #[test]
        fn a_mount_taken_off_by_another_goes_with_its_folder() {
            let t = TempDir::new("mount-off");
            let feed = copy(&t, vec![file("a.bin", 5)]);
            fs::write(feed.dir().join("a.bin"), b"abcde").unwrap();
            feed.done();
            let path = feed.dir().join("a.bin");
            let m = Mount::at(&t.0.join("stream"), &[path], feed).unwrap();
            let dir = m.dir.clone();
            assert!(!is_mounted(&t.0), "a folder");
            assert!(mounted(&dir) && is_mounted(&dir));
            assert_eq!(fs::read(&m.paths()[0]).unwrap(), b"abcde");
            let umount = Command::new(UMOUNT).arg("-f").arg(&dir).status();
            assert!(umount.unwrap().success());
            assert!(!mounted(&dir) && !is_mounted(&dir));
            // Taken for one in use, it would stay for `hold_max`.
            let keeper = m.spawn(SHORT, quiet).unwrap();
            assert!(until(|| keeper.is_finished(), Duration::from_secs(20)));
            assert!(!dir.exists());
        }

        #[test]
        fn the_systems_connection_stays_while_quiet_and_others_are_closed() {
            let t = TempDir::new("mount-quiet");
            let (a, b) = (data(5000, 3), data(7000, 4));
            let feed = copy(
                &t,
                vec![file("a.bin", a.len() as u64), file("b.bin", b.len() as u64)],
            );
            fs::write(feed.dir().join("a.bin"), &a).unwrap();
            fs::write(feed.dir().join("b.bin"), &b).unwrap();
            feed.done();
            let root = t.0.join("stream");
            let within = Duration::from_secs(1);
            let paths = [feed.dir().join("a.bin"), feed.dir().join("b.bin")];
            let m = Mount::at_with(&root, &paths, feed.clone(), within).unwrap();
            assert_eq!(fs::read(&m.paths()[0]).unwrap(), a);
            let port = m.server.port.load(Ordering::SeqCst);
            let mut other = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            other
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            thread::sleep(within * 4);
            let got = other.read(&mut [0u8; 1]);
            assert!(matches!(got, Ok(0)), "another's is closed: {got:?}");
            assert!(
                lock(&m.server.conns).values().any(|c| c.proven),
                "the system's is open"
            );
            let started = Instant::now();
            assert_eq!(fs::read(&m.paths()[1]).unwrap(), b);
            assert!(started.elapsed() < Duration::from_secs(5));
            let dir = m.paths()[0].parent().unwrap().to_owned();
            drop(m);
            assert!(!mounted(&dir));
        }

        #[test]
        fn cp_fails_when_the_copy_fails_before_the_file_is_in() {
            let t = TempDir::new("mount-bad");
            let body = data(1024 * 1024, 5);
            let half = body.len() / 2;
            let feed = copy(&t, vec![file("a.bin", body.len() as u64)]);
            fs::write(feed.dir().join("a.bin"), &body[..half]).unwrap();
            let root = t.0.join("stream");
            let m = Mount::at(&root, &[feed.dir().join("a.bin")], feed.clone()).unwrap();
            let path = m.paths()[0].clone();
            let dir = path.parent().unwrap().to_owned();
            let failing = {
                let feed = feed.clone();
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(500));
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
            assert!(!cp.status.success(), "cp went through");
            let out = fs::metadata(t.0.join("out.bin")).map_or(0, |m| m.len());
            assert!(out <= half as u64, "{out} bytes out");
            drop(m);
            assert!(!mounted(&dir));
            assert!(!dir.exists());
        }

        /// Run by `a_mount_left_by_a_run_gone_is_cleared`, and by the CI
        /// check of a server that goes away, in a process of its own:
        /// mounts in `FLOE_NFS_TEST_ROOT` a file of `FLOE_NFS_TEST_SIZE`
        /// bytes (10 by default) coming at `FLOE_NFS_TEST_RATE` bytes a
        /// second (all at once by default), and waits to be killed; with
        /// `FLOE_NFS_TEST_DONE`, the copy is checked once that file is
        /// there, and the mount goes once read; with `FLOE_NFS_TEST_EXIT`,
        /// the program exits (`std::process::exit`), the mount kept.
        #[test]
        #[ignore]
        fn mount_and_wait_to_be_killed() {
            let Some(root) = std::env::var_os("FLOE_NFS_TEST_ROOT") else {
                return;
            };
            let env = |name: &str| {
                std::env::var(name)
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
            };
            let size = env("FLOE_NFS_TEST_SIZE").unwrap_or(10);
            let rate = env("FLOE_NFS_TEST_RATE");
            let done = std::env::var_os("FLOE_NFS_TEST_DONE").map(PathBuf::from);
            let root = PathBuf::from(root);
            let dir = root.with_file_name("000000000000002a");
            fs::create_dir_all(&dir).unwrap();
            let body: Vec<u8> = (0..size).map(|i| (i * 31 + 7) as u8).collect();
            let feed = Feed::new(42, dir.clone(), Arc::from(vec![file("a.bin", size as u64)]));
            let m = Mount::at(&root, &[dir.join("a.bin")], feed.clone()).unwrap();
            println!("mounted {}", m.paths()[0].display());
            std::io::stdout().flush().unwrap();
            match rate {
                Some(r) => write_slowly(&feed, &dir.join("a.bin"), &body, r),
                None => fs::write(dir.join("a.bin"), &body).unwrap(),
            }
            println!("written");
            std::io::stdout().flush().unwrap();
            if std::env::var_os("FLOE_NFS_TEST_EXIT").is_some() {
                // Kept past the exit, as one the clipboard holds would be.
                std::mem::forget(m);
                std::process::exit(0);
            }
            if let Some(done) = done {
                while !done.exists() {
                    thread::sleep(Duration::from_millis(50));
                }
                feed.done();
                println!("checked");
                std::io::stdout().flush().unwrap();
                let keeper = m.spawn(SHORT, quiet).unwrap();
                keeper.join().unwrap();
                println!("unmounted");
                return;
            }
            thread::sleep(Duration::from_secs(600));
        }

        #[test]
        fn the_mount_fails_when_another_took_the_root_handle_first() {
            let t = TempDir::new("mount-taken");
            let dir = t.0.join("000000000000002a");
            fs::create_dir_all(&dir).unwrap();
            let meta = fs::metadata(&dir).unwrap();
            let s = Arc::new(
                Server::new(
                    42,
                    &[file("a", 1)],
                    FakeSource::new(vec![vec![1]]),
                    (meta.uid(), meta.gid()),
                    HOLD,
                )
                .unwrap(),
            );
            let addr = s.start().unwrap();
            // Someone that read the export off `ps` asks first.
            s.mnt_open.store(true, Ordering::SeqCst);
            let mut c = TcpStream::connect(addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut a = Vec::new();
            a.put_opaque(s.export.as_bytes());
            c.write_all(&record(&call(1, MOUNT_PROG, MOUNT_VERSION, 1, &a)))
                .unwrap();
            let r = read_record(&mut c, MAX_RECORD).unwrap();
            assert_eq!(
                accepted_body(&r, 1, ACCEPT_SUCCESS)[..4],
                MNT3_OK.to_be_bytes()
            );
            // The system's MNT, then, is refused: no mount.
            let mut cmd = Command::new(MOUNT_NFS);
            cmd.arg("-o")
                .arg(mount_options(addr.port()))
                .arg(format!("127.0.0.1:{}", s.export))
                .arg(&dir);
            let e = run(cmd).unwrap_err().to_string();
            assert!(e.contains("Permission denied"), "{e}");
            assert!(!mounted(&dir));
            s.stop();
        }

        #[test]
        fn a_mount_goes_when_the_program_exits() {
            let t = TempDir::new("mount-exit");
            let root = t.0.join("stream");
            fs::create_dir_all(root.join(PASTE)).unwrap();
            let out = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "stream_nfs::tests::mac::mount_and_wait_to_be_killed",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("FLOE_NFS_TEST_ROOT", root.join(PASTE))
                .env("FLOE_NFS_TEST_EXIT", "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{text}");
            assert!(text.contains("written"), "{text}");
            let dir = root.join(PASTE).join("000000000000002a");
            assert!(!mounted(&dir), "unmounted at the exit");
            assert!(!dir.exists());
        }

        #[test]
        fn a_mount_left_by_a_run_gone_is_cleared() {
            let t = TempDir::new("mount-stale");
            let root = t.0.join("stream");
            fs::create_dir_all(root.join(PASTE).join("00000000000000ff")).unwrap();
            fs::create_dir_all(root.join("keep-me")).unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "stream_nfs::tests::mac::mount_and_wait_to_be_killed",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("FLOE_NFS_TEST_ROOT", root.join(PASTE))
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            let up = lines.any(|l| l.is_ok_and(|l| l.contains("written")));
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(up, "the child mounted");
            let dir = root.join(PASTE).join("000000000000002a");
            assert!(mounted(&dir), "left mounted");

            let live = TempDir::new("mount-live");
            let d = live.0.join("000000000000002b");
            fs::create_dir_all(&d).unwrap();
            let feed = Feed::new(43, d.clone(), Arc::from(vec![file("a.bin", 1)]));
            let m = Mount::at(&root.join(PASTE), &[d.join("a.bin")], feed).unwrap();
            let live_dir = root.join(PASTE).join("000000000000002b");

            clear_stale(&root, quiet);
            assert!(!mounted(&dir), "the dead mount went");
            assert!(!dir.exists());
            assert!(
                !root.join(PASTE).join("00000000000000ff").exists(),
                "an empty folder went"
            );
            assert!(root.join("keep-me").exists(), "not a mount's name");
            assert!(mounted(&live_dir), "a live mount stays");
            drop(m);
            assert!(!mounted(&live_dir));
        }
    }

    /// A copy of many files side by side, as when a folder's files are all
    /// selected rather than the folder, is not looked through once per file.
    #[test]
    fn many_files_side_by_side_are_found_at_once() {
        let t = TempDir::new("many");
        let entries: Vec<_> = (0..60_000).map(|i| file(&format!("f{i}"), 1)).collect();
        let feed = Feed::new(42, t.0.join("000000000000002a"), entries.into());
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
