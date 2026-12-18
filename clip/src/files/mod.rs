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
//! one starts, and folders older than [`STALE_AFTER`] when the program starts
//! ([`clean_stale`]).
//!
//! A newer clipboard change on either side calls off a copy still on its way,
//! so it cannot land on top of what was copied after it.

use std::fs;
use std::io;
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use proto::{Conn, ConnReader, ConnWriter, Msg};

use crate::Formats;

pub mod hdrop;
pub mod list;
mod transfer;

pub use list::{
    Entry, check_name, gnome_copied_files, parse_gnome_copied_files, parse_uri_list, uri_list,
};
pub use transfer::{Incoming, SendEnd, SendError, dir_name, send};

/// A list of local files on the clipboard, as `text/uri-list`.
pub const MIME_FILES: &str = "text/uri-list";
/// Largest copy, all files together.
pub const MAX_TOTAL: u64 = 4 << 30;
/// Most entries (files and folders) in one copy.
pub const MAX_ENTRIES: usize = 100_000;
/// Received folders older than this are removed at start.
pub const STALE_AFTER: Duration = Duration::from_secs(24 * 3600);
const PROGRESS_EVERY: Duration = Duration::from_secs(1);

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

/// Removes the copy folders in `root` (named by [`dir_name`]) last changed
/// more than `age` ago; anything else in `root` stays.
pub fn clean_stale(root: &Path, age: Duration) {
    let Ok(dir) = fs::read_dir(root) else {
        return;
    };
    let now = SystemTime::now();
    for e in dir.flatten() {
        let name = e.file_name();
        let ours = name
            .to_str()
            .is_some_and(|n| n.len() == 16 && n.bytes().all(|b| b.is_ascii_hexdigit()));
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|d| d > age);
        if ours && old && e.file_type().is_ok_and(|t| t.is_dir()) {
            note(&format!("removing old copy {}", e.path().display()));
            transfer::remove_dir(&e.path());
        }
    }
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
    format!("{:.1} MiB", n as f64 / (1024.0 * 1024.0))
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
}

/// Called with every copy that ends. For [`Finished::Received`] it returns
/// true to take the copy, which then does not go on the clipboard; what it
/// returns for the others does not matter. Runs on the channel's threads, so
/// it must not wait for long.
pub type Watcher = Box<dyn Fn(&Finished) -> bool + Send + Sync>;

enum Job {
    Send { id: u64, paths: Vec<PathBuf> },
    Cancel { id: u64 },
}

#[derive(Default)]
struct Out {
    /// Bumped by every new job; a send stops when it moves on.
    generation: u64,
    job: Option<Job>,
    /// The copy being sent.
    active: Option<u64>,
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
    /// Held through a whole attach or detach, so that two at once cannot
    /// each close the channel before and then both put theirs in place,
    /// leaving one running that nothing stops.
    swap: Mutex<()>,
    /// Run by the read thread after writing a piece, before it puts the copy
    /// back: lets a test call the copy off right then.
    #[cfg(test)]
    after_write: Mutex<Option<Box<dyn FnMut() + Send>>>,
}

impl Shared {
    /// Tells the watcher, if any, that a copy ended; true when it took it.
    fn finished(&self, f: &Finished) -> bool {
        let w = lock(&self.watcher).clone();
        w.is_some_and(|w| w(f))
    }
}

/// File copy for one side. Copies go over the file channel last given to
/// [`Files::attach`].
pub struct Files {
    shared: Arc<Shared>,
}

impl Files {
    /// Receives into folders under `root`; `deliver` puts a received copy on
    /// the clipboard.
    pub fn new(root: PathBuf, deliver: Deliver) -> Files {
        Files {
            shared: Arc::new(Shared {
                root,
                deliver,
                out: Mutex::new(Out::default()),
                wake: Condvar::new(),
                incoming: Mutex::new(In::default()),
                chan: Mutex::new(None),
                watcher: Mutex::new(None),
                swap: Mutex::new(()),
                #[cfg(test)]
                after_write: Mutex::new(None),
            }),
        }
    }

    /// Uses `conn`, a file channel whose stream `socket` is a clone of, in
    /// place of the one before (which is closed).
    pub fn attach(&self, conn: Conn, socket: TcpStream) -> io::Result<()> {
        let _swap = lock(&self.shared.swap);
        self.close();
        let (reader, writer) = conn.split();
        let stop = Arc::new(AtomicBool::new(false));
        let r = {
            let (s, stop) = (self.shared.clone(), stop.clone());
            thread::Builder::new()
                .name("files-in".into())
                .spawn(move || read_loop(&s, reader, &stop))?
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
        let queued = lock(&self.shared.out).job.take();
        if let Some(Job::Send { id, .. }) = queued {
            note(&format!("copy {id:016x} not sent: the file channel closed"));
            self.shared.finished(&Finished::SendFailed {
                id,
                why: "the file channel closed".into(),
            });
        }
        self.cancel_incoming();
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
        self.send_as(id, paths).then_some(id)
    }

    /// [`Files::send`] as copy `id`, from [`copy_id`]; false when there is
    /// no file channel.
    pub fn send_as(&self, id: u64, paths: Vec<PathBuf>) -> bool {
        if !self.attached() {
            note("files copied, but there is no file channel to the peer; not sent");
            return false;
        }
        let mut out = lock(&self.shared.out);
        out.generation += 1;
        if let Some(Job::Send { id: old, .. }) = out.job.replace(Job::Send { id, paths }) {
            drop(out);
            self.shared.finished(&Finished::SendFailed {
                id: old,
                why: "replaced by a newer copy".into(),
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

    /// Calls off the copy being sent, if any.
    pub fn cancel_outgoing(&self) {
        let mut out = lock(&self.shared.out);
        let (id, pending) = match (&out.job, out.active) {
            (Some(Job::Send { id, .. }), _) => (*id, true),
            (_, Some(id)) => (id, false),
            _ => return,
        };
        out.generation += 1;
        out.job = Some(Job::Cancel { id });
        drop(out);
        self.shared.wake.notify_all();
        // A copy being sent says so itself when it stops.
        if pending {
            self.shared.finished(&Finished::SendFailed {
                id,
                why: "called off".into(),
            });
        }
    }

    /// Calls off copy `id` if it is the one being sent or about to be.
    pub fn cancel_sending(&self, id: u64) {
        let current = {
            let out = lock(&self.shared.out);
            match (&out.job, out.active) {
                (Some(Job::Send { id, .. }), _) => Some(*id),
                (_, Some(id)) => Some(id),
                _ => None,
            }
        };
        if current == Some(id) {
            self.cancel_outgoing();
        }
    }

    /// Drops the copy being received, if any, with its folder. Returns at
    /// once: the folder is removed on another thread.
    pub fn cancel_incoming(&self) {
        let (id, taken) = {
            let mut st = lock(&self.shared.incoming);
            st.cancels += 1;
            (st.receiving.take(), st.current.take())
        };
        if let Some(id) = id {
            note(&format!("copy {id:016x} called off"));
            self.shared.finished(&Finished::ReceiveFailed {
                id,
                why: "called off".into(),
            });
        }
        // When the read thread has the copy out, it removes the folder itself
        // once it sees `cancels` moved on.
        if let Some(inc) = taken {
            discard(inc);
        }
    }

    /// What of a local clipboard change goes to the peer as `ClipOffer`: a
    /// file list is sent as files here, and `None` returned; anything else
    /// calls off copies on their way (it is newer) and is returned.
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

fn read_loop(s: &Shared, mut reader: ConnReader, stop: &AtomicBool) {
    let mut last_note = Instant::now();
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
            Msg::FileOffer { transfer_id, files } => {
                // Taken out under the lock; removed and made outside it.
                let (old, prev, cancels) = {
                    let mut st = lock(&s.incoming);
                    st.receiving = None;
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
                            why: "replaced by a newer copy".into(),
                        });
                    }
                }
                if files.is_empty() {
                    note(&format!("copy {transfer_id:016x} called off by the peer"));
                    s.finished(&Finished::ReceiveFailed {
                        id: transfer_id,
                        why: "called off by the peer".into(),
                    });
                    continue;
                }
                if let Some(prev) = prev {
                    transfer::remove_dir(&s.root.join(dir_name(prev)));
                }
                match Incoming::start(&s.root, transfer_id, &files) {
                    Ok(inc) => {
                        let mut st = lock(&s.incoming);
                        if st.cancels != cancels {
                            drop(st);
                            note(&format!("copy {transfer_id:016x} called off"));
                            inc.abort();
                            s.finished(&Finished::ReceiveFailed {
                                id: transfer_id,
                                why: "called off".into(),
                            });
                            continue;
                        }
                        let (_, total) = inc.progress();
                        note(&format!(
                            "receiving copy {transfer_id:016x}: {} entries, {}",
                            inc.entries().len(),
                            mib(total)
                        ));
                        st.receiving = Some(transfer_id);
                        st.current = Some(inc);
                        last_note = Instant::now();
                    }
                    Err(e) => {
                        note(&format!("copy {transfer_id:016x} refused: {e}"));
                        s.finished(&Finished::ReceiveFailed {
                            id: transfer_id,
                            why: e,
                        });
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
                let written = inc.push(index, offset, &data);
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
                    Err(e) => {
                        st.receiving = None;
                        drop(st);
                        note(&format!("copy {transfer_id:016x} dropped: {e}"));
                        inc.abort();
                        s.finished(&Finished::ReceiveFailed {
                            id: transfer_id,
                            why: e,
                        });
                    }
                    Ok(()) => {
                        if last_note.elapsed() >= PROGRESS_EVERY {
                            let (got, total) = inc.progress();
                            note(&format!(
                                "copy {transfer_id:016x}: {} of {}",
                                mib(got),
                                mib(total)
                            ));
                            last_note = Instant::now();
                        }
                        st.current = Some(inc);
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
                let finished = inc.finish(sha256);
                let mut st = lock(&s.incoming);
                let called_off = st.cancels != cancels;
                if !called_off {
                    st.receiving = None;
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
                        if taken {
                            note(&format!(
                                "copy {transfer_id:016x} received, SHA-256 matches: {} item(s) dropped",
                                paths.len()
                            ));
                        } else {
                            note(&format!(
                                "copy {transfer_id:016x} received, SHA-256 matches: {} item(s) on the clipboard",
                                paths.len()
                            ));
                            (s.deliver)(vec![(MIME_FILES.to_owned(), uri_list(&paths))]);
                        }
                    }
                    Err(e) => {
                        drop(st);
                        note(&format!("copy {transfer_id:016x} dropped: {e}"));
                        s.finished(&Finished::ReceiveFailed {
                            id: transfer_id,
                            why: e,
                        });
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
        s.finished(&Finished::ReceiveFailed {
            id,
            why: "the file channel closed".into(),
        });
    }
}

fn write_loop(s: &Shared, mut writer: ConnWriter, stop: &AtomicBool) {
    loop {
        let (job, generation) = {
            let mut out = lock(&s.out);
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                if let Some(j) = out.job.take() {
                    break (j, out.generation);
                }
                out = s.wake.wait(out).unwrap_or_else(|e| e.into_inner());
            }
        };
        let r = match job {
            Job::Cancel { id } => writer
                .send(&Msg::FileOffer {
                    transfer_id: id,
                    files: Vec::new(),
                })
                .map_err(|e| e.to_string()),
            Job::Send { id, paths } => {
                lock(&s.out).active = Some(id);
                let r = send_job(s, &mut writer, id, &paths, generation, stop);
                lock(&s.out).active = None;
                r
            }
        };
        if let Err(e) = r {
            if !stop.load(Ordering::Acquire) {
                note(&format!("file channel failed: {e}"));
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
    let failed = |why: String| {
        s.finished(&Finished::SendFailed { id, why });
    };
    let entries = match list::expand(paths) {
        Ok(e) if e.is_empty() => {
            note("nothing to send in the copied files");
            failed("nothing to send".into());
            return Ok(());
        }
        Ok(e) => e,
        Err(e) => {
            note(&format!("copied files not sent: {e}"));
            failed(e.to_string());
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
    let mut last_note = Instant::now();
    let r = send(
        id,
        &entries,
        &mut |m| writer.send(m).map_err(|e| e.to_string()),
        &|| stop.load(Ordering::Acquire) || lock(&s.out).generation != generation,
        &mut |sent| {
            if last_note.elapsed() >= PROGRESS_EVERY {
                note(&format!("copy {id:016x}: {} of {}", mib(sent), mib(total)));
                last_note = Instant::now();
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
            s.finished(&Finished::Sent { id });
            Ok(())
        }
        Ok(SendEnd::Cancelled) => {
            note(&format!("copy {id:016x} called off"));
            failed("called off".into());
            Ok(())
        }
        Err(SendError::Source(e)) => {
            note(&format!("copy {id:016x} called off: {e}"));
            failed(e);
            Ok(())
        }
        Err(SendError::Channel(e)) => {
            failed(format!("file channel failed: {e}"));
            Err(e)
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use proto::Channel;
    use std::net::TcpListener;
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
        let copies = || fs::read_dir(&inbox).map(|d| d.count()).unwrap_or(0);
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
}
