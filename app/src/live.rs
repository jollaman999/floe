//! What a running server or client is doing, for the settings window: its
//! link state, the priority its input threads got, the other side's Floe
//! version and the file copies going, looked at every second and kept in a
//! small file: written when any of it changed, else only marked as still
//! right by the time it was changed. The file holds no words of a language:
//! the window reading it says the state in its own.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use proto::prio::{PrioOutcome, Via};
use proto::status::{Failure, LinkState, Mismatch, Rate, Snapshot, Status};

use crate::i18n::Lang;

/// A status line older than this is from a server or client that is gone.
const STALE: Duration = Duration::from_secs(3);

/// The user's own folder for the status file and the one-instance locks
/// ([`lock`]), which other users can neither read nor take: the runtime
/// folder (`XDG_RUNTIME_DIR`), else the user's cache folder
/// (`~/Library/Caches/floe` on macOS, `$XDG_CACHE_HOME/floe` or
/// `~/.cache/floe` elsewhere), never the shared `/tmp`; on Windows the
/// temporary folder, which is the user's own.
pub fn dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return Some(std::env::temp_dir());
    #[cfg(not(windows))]
    {
        let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
        dir_of(
            env("XDG_RUNTIME_DIR"),
            env("XDG_CACHE_HOME"),
            env("HOME"),
            cfg!(target_os = "macos"),
        )
    }
}

/// [`dir`] from `XDG_RUNTIME_DIR`, `XDG_CACHE_HOME` and `HOME`; relative
/// ones are not taken.
#[cfg(any(not(windows), test))]
fn dir_of(
    runtime: Option<PathBuf>,
    cache: Option<PathBuf>,
    home: Option<PathBuf>,
    mac: bool,
) -> Option<PathBuf> {
    let abs = |p: Option<PathBuf>| p.filter(|p| p.is_absolute());
    if let Some(r) = abs(runtime) {
        return Some(r);
    }
    let home = abs(home);
    if mac {
        return home.map(|h| h.join("Library/Caches/floe"));
    }
    abs(cache)
        .or_else(|| home.map(|h| h.join(".cache")))
        .map(|c| c.join("floe"))
}

/// Makes `dir`, if it is not there, for this user alone (0700 on Unix).
fn make_dir(dir: &Path) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

/// Opens `path` to write, made if it is not there with only this user
/// allowed to read and write it (0600 on Unix); with `truncate`, emptied.
fn open_private(path: &Path, truncate: bool) -> io::Result<File> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).truncate(truncate);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)
}

/// Writes `bytes` as the file at `path`, which only this user may read
/// ([`open_private`]): into one beside it first, which then takes its place,
/// so that one reading it sees what was there or `bytes`, never an empty
/// file. Not waited for the disk: what is written here is of a running Floe.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let new = path.with_extension("new");
    let written = open_private(&new, true)
        .and_then(|mut f| io::Write::write_all(&mut f, bytes))
        .and_then(|()| put_in(&new, path));
    if written.is_err() {
        let _ = fs::remove_file(&new);
    }
    written
}

/// Moves `new` to `path`, over the file there. Windows refuses that while a
/// program has the one there open without letting it be moved (a virus
/// scanner looking at it): tried again for a moment.
fn put_in(new: &Path, path: &Path) -> io::Result<()> {
    let mut tries = 0;
    loop {
        match fs::rename(new, path) {
            Err(e)
                if cfg!(windows) && !matches!(e.kind(), io::ErrorKind::NotFound) && tries < 5 =>
            {
                tries += 1;
                thread::sleep(Duration::from_millis(20));
            }
            r => return r,
        }
    }
}

/// Has the file at `path` hold `text` and its time say now, by which it is
/// told from one left behind ([`STALE`]). Written only when it holds
/// something else: its folder may be on a disk.
fn keep(path: &Path, text: &str) -> io::Result<()> {
    let marked = || {
        let f = fs::OpenOptions::new().write(true).open(path)?;
        f.set_modified(SystemTime::now())
    };
    if fs::read(path).is_ok_and(|had| had == text.as_bytes()) && marked().is_ok() {
        return Ok(());
    }
    write_private(path, text.as_bytes())
}

/// Opens the log file at `path` to add to it, made with its folder when they
/// are not there, for this user alone (0700 and 0600 on Unix): it names the
/// other computers and the files copied. Those an earlier Floe made open to
/// others are narrowed; a folder that is a link is left as it is.
pub fn open_log(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        let _ = make_dir(dir);
        #[cfg(unix)]
        if fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            narrow(dir, 0o700);
        }
    }
    let mut o = fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let f = o.open(path)?;
    #[cfg(unix)]
    if f.metadata().is_ok_and(|m| m.is_file()) {
        narrow(path, 0o600);
    }
    Ok(f)
}

/// Gives `path` the permissions `mode` when others have any on it.
#[cfg(unix)]
fn narrow(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
}

/// Takes the lock `name`, a file in [`dir`], trying for `wait`: `Ok(None)`
/// while another process holds it. It is let go of when the [`Held`] is
/// dropped or the process ends, and programs this one starts do not keep it.
pub fn lock(name: &str, wait: Duration) -> io::Result<Option<Held>> {
    let dir = dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no folder of the user's own: set XDG_RUNTIME_DIR or HOME",
        )
    })?;
    lock_in(&dir, name, wait)
}

/// [`lock`] in `dir`. Uninstalling takes the files of the locks away
/// ([`forget_locks`]): one opened just before that is not the lock any more,
/// which the next to come makes anew, so what was locked is looked at again.
pub fn lock_in(dir: &Path, name: &str, wait: Duration) -> io::Result<Option<Held>> {
    let path = dir.join(name);
    lock_with(wait, || make_dir(dir), || open_private(&path, false))
}

/// [`lock_in`], the folder of the lock made with `make` and its file opened
/// with `open`. One found gone is opened again for as long as the first
/// time, however long it was waited for before.
fn lock_with(
    wait: Duration,
    make: impl Fn() -> io::Result<()>,
    open: impl Fn() -> io::Result<File>,
) -> io::Result<Option<Held>> {
    let until = Instant::now() + wait;
    loop {
        let f = open_lock(Instant::now() + GOING_WAIT, &make, &open)?;
        loop {
            match f.try_lock() {
                Ok(()) if gone(&f)? => break,
                Ok(()) => return Ok(Some(Held(f))),
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
            if Instant::now() >= until {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// How long [`lock_in`] tries again to open a lock whose file or folder is
/// just being taken away.
const GOING_WAIT: Duration = Duration::from_secs(1);

/// Makes the folder of a lock with `make` and opens its file with `open`,
/// both again until `until` while one is just being taken away.
fn open_lock(
    until: Instant,
    make: impl Fn() -> io::Result<()>,
    open: impl Fn() -> io::Result<File>,
) -> io::Result<File> {
    loop {
        let made = make().map_err(|e| (is_going(&e), e));
        let opened =
            made.and_then(|()| open().map_err(|e| (is_going(&e) || is_going_on_mac(&e), e)));
        match opened {
            Ok(f) => return Ok(f),
            Err((true, _)) if Instant::now() < until => {}
            Err((_, e)) => return Err(e),
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Whether opening a lock failed with `e` as its folder went just as it was
/// made or right after, or, on Windows, as its file goes but is still open
/// somewhere.
fn is_going(e: &io::Error) -> bool {
    use io::ErrorKind::{AlreadyExists, NotFound, PermissionDenied};
    matches!(e.kind(), NotFound | AlreadyExists) || cfg!(windows) && e.kind() == PermissionDenied
}

/// Whether opening the file of a lock failed with `e` as macOS has it fail
/// now and then, as an invalid argument (EINVAL), while its folder is being
/// taken away. Not for making the folder, which does not fail so.
fn is_going_on_mac(e: &io::Error) -> bool {
    cfg!(target_os = "macos") && e.raw_os_error() == Some(22)
}

/// Whether the file `f` was taken away since it was opened.
fn gone(f: &File) -> io::Result<bool> {
    #[cfg(unix)]
    return Ok(std::os::unix::fs::MetadataExt::nlink(&f.metadata()?) == 0);
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
        };
        // SAFETY: plain data; zero is a valid value of every field.
        let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: a handle alive for the call and a buffer of the size given.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                std::os::windows::io::AsRawHandle::as_raw_handle(f),
                FileStandardInfo,
                (&raw mut info).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.NumberOfLinks == 0 || info.DeletePending != 0)
    }
}

/// How long [`forget_locks`] waits for a lock to be let go of: a window
/// closes a moment after the server or client that quit asked it to.
const FORGET_WAIT: Duration = Duration::from_secs(2);

/// Takes away the files of the locks in `dir`, `locks` naming each with the
/// files its holder keeps beside it, for uninstalling: not those of a lock
/// another Floe holds. Each goes while it is held here, so nobody takes it
/// meanwhile, and one who opened it before looks again ([`lock_in`]).
pub fn forget_locks(dir: &Path, locks: &[(&str, &[&str])]) -> io::Result<()> {
    let until = Instant::now() + FORGET_WAIT;
    let mut failed = Ok(());
    for (name, beside) in locks {
        let r = forget_lock(dir, name, beside, until);
        failed = failed.and(r);
    }
    failed
}

fn forget_lock(dir: &Path, name: &str, beside: &[&str], until: Instant) -> io::Result<()> {
    let there = |r: io::Result<()>| match r {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    };
    // Made when it is not there: what is beside it may be there alone.
    if !dir.is_dir() {
        return Ok(());
    }
    let wait = until.saturating_duration_since(Instant::now());
    let Some(held) = lock_in(dir, name, wait)? else {
        return Ok(());
    };
    let mut failed = Ok(());
    for f in beside {
        failed = failed.and(there(fs::remove_file(dir.join(f))));
    }
    failed = failed.and(there(fs::remove_file(dir.join(name))));
    drop(held);
    failed
}

/// A lock taken with [`lock`], let go of when dropped. It is unlocked before
/// its file is closed: a program being started from another thread holds a
/// copy of the descriptor from its fork until its exec, and closing alone
/// would leave the lock held until then.
pub struct Held(File);

impl Held {
    /// The locked file.
    #[cfg(test)]
    pub fn file(&self) -> &File {
        &self.0
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The status file's name.
pub const STATUS_NAME: &str = "floe-status";

/// The status file, in [`dir`].
fn path() -> Option<PathBuf> {
    dir().map(|d| d.join(STATUS_NAME))
}

/// Where a server or client started again after a settings change writes
/// its output.
pub fn log_path() -> PathBuf {
    #[cfg(windows)]
    let dir = std::env::var_os("LOCALAPPDATA")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("floe");
    #[cfg(not(windows))]
    let dir = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map_or_else(std::env::temp_dir, PathBuf::from)
                .join(".local/state")
        })
        .join("floe");
    dir.join("floe.log")
}

/// How often the status file is looked after ([`keep`]).
const EVERY: Duration = Duration::from_secs(1);
/// Longest wait in [`Publisher::stop`] for the writing thread.
const STOP_WAIT: Duration = Duration::from_secs(1);

/// The thread that writes the status file; [`Publisher::stop`] ends it.
pub struct Publisher {
    /// Dropped to wake the writing thread and end it.
    stop: Option<mpsc::Sender<()>>,
    /// Disconnected once the thread is done writing.
    done: Option<mpsc::Receiver<()>>,
}

impl Publisher {
    /// Ends the writing thread, waiting a moment at most: after this no
    /// write comes, so [`clear`] can remove the file for good.
    pub fn stop(self) {
        drop(self.stop);
        if let Some(done) = self.done {
            let _ = done.recv_timeout(STOP_WAIT);
        }
    }
}

/// Keeps the status of `role` in its file until [`Publisher::stop`]: a
/// quit that only runs the server or client again with new settings must
/// not take the status away. [`clear`] removes it as the process ends.
pub fn publish(role: tray::Role, status: Arc<Status>) -> Publisher {
    match path() {
        Some(path) => publish_to(path, role, status),
        None => {
            eprintln!("floe: no status for the settings window: set XDG_RUNTIME_DIR or HOME");
            Publisher {
                stop: None,
                done: None,
            }
        }
    }
}

fn publish_to(path: PathBuf, role: tray::Role, status: Arc<Status>) -> Publisher {
    let (stop, stopped) = mpsc::channel::<()>();
    let (done_tx, done) = mpsc::channel::<()>();
    if let Some(dir) = path.parent() {
        let _ = make_dir(dir);
    }
    let started = thread::Builder::new().name("live".into()).spawn(move || {
        // Dropped as the thread ends, which `Publisher::stop` waits for.
        let _done = done_tx;
        loop {
            let snap = status.snapshot();
            let prio = proto::prio::encode(&proto::prio::threads());
            let copies = clip::files::copies_going();
            let text = status_text(role, &snap, &prio, copies) + &screens_line(&status.screens());
            let _ = keep(&path, &text);
            if stopped.recv_timeout(EVERY) != Err(mpsc::RecvTimeoutError::Timeout) {
                break;
            }
        }
    });
    Publisher {
        stop: Some(stop),
        done: started.is_ok().then_some(done),
    }
}

/// The line of the status file after the copies going: each client's
/// monitors as the server last saw them, `name<TAB>monitors` pairs, the
/// monitors as `x,y,w,h` with a space between. A Floe from before reads
/// no further than the copies.
fn screens_line(screens: &[(String, Vec<proto::Monitor>)]) -> String {
    let pairs: Vec<String> = screens
        .iter()
        .map(|(name, list)| {
            let list: Vec<String> = list
                .iter()
                .map(|m| format!("{},{},{},{}", m.x, m.y, m.w, m.h))
                .collect();
            format!("{}\t{}", field(name).replace('\t', " "), list.join(" "))
        })
        .collect();
    format!("{}\n", pairs.join("\t"))
}

/// The clients' monitors of the whole status file `text`, as
/// [`screens_line`] wrote them; none from a file without them. A monitor
/// that does not read is left out.
fn screens_of(text: &str) -> Vec<(String, Vec<proto::Monitor>)> {
    let Some(line) = text.lines().nth(7) else {
        return Vec::new();
    };
    let fields: Vec<&str> = line.split('\t').collect();
    fields
        .chunks_exact(2)
        .map(|p| {
            let list = p[1]
                .split(' ')
                .filter_map(|m| {
                    let mut n = m.split(',');
                    let mon = proto::Monitor {
                        x: n.next()?.parse().ok()?,
                        y: n.next()?.parse().ok()?,
                        w: n.next()?.parse().ok()?,
                        h: n.next()?.parse().ok()?,
                    };
                    n.next().is_none().then_some(mon)
                })
                .collect();
            (p[0].to_string(), list)
        })
        .collect()
}

/// Each client's monitors as the running server last saw them, by name;
/// none when no server runs here.
pub fn client_screens() -> Vec<(String, Vec<proto::Monitor>)> {
    read_raw().map(|t| screens_of(&t)).unwrap_or_default()
}

/// Removes the status file, as the process ends.
pub fn clear() {
    if let Some(path) = path() {
        let _ = fs::remove_file(path);
    }
}

/// The whole status file for `role` in state `s`, with the input threads'
/// priority line `prio`: the role (`server` or `client`), the link
/// ([`link_line`]), the other end, the priority, then [`versions_lines`],
/// then the number of file copies going (`copies`).
fn status_text(role: tray::Role, s: &Snapshot, prio: &str, copies: usize) -> String {
    let role = match role {
        tray::Role::Server => "server",
        tray::Role::Client => "client",
    };
    format!(
        "{role}\n{}\n{}\n{prio}\n{}\n{copies}\n",
        link_line(s),
        field(&s.peer),
        versions_lines(s)
    )
}

/// The link state of `s` as one line of codes, not words:
/// `state<TAB>rate<TAB>why<TAB>error`.
fn link_line(s: &Snapshot) -> String {
    let state = match s.state {
        LinkState::Waiting => "waiting",
        LinkState::Connecting => "connecting",
        LinkState::Connected => "connected",
        LinkState::Error => "error",
    };
    let rate = match s.rate {
        Rate::Unknown => String::new(),
        Rate::Live(hz) => format!("live {hz}"),
        Rate::Last(hz) => format!("last {hz}"),
    };
    let why = FAILURES
        .iter()
        .find(|(f, _)| *f == s.failure)
        .map_or("", |(_, code)| code);
    format!("{state}\t{rate}\t{why}\t{}", field(&s.error))
}

/// Each [`Failure`] but `Other` and its code in the status file.
const FAILURES: [(Failure, &str); 10] = [
    (Failure::Refused, "refused"),
    (Failure::TimedOut, "timed-out"),
    (Failure::Unreachable, "unreachable"),
    (Failure::Closed, "closed"),
    (Failure::SecretMismatch, "secret-mismatch"),
    (Failure::NotFloe, "not-floe"),
    (Failure::ServerChanged, "server-changed"),
    (Failure::NeedsAccess, "needs-access"),
    (Failure::NeedsAccessInput, "needs-access-input"),
    (Failure::PortForbidden, "port-forbidden"),
];

/// The state of the whole status file `text`, as [`status_text`] wrote it;
/// `None` for a file of another form.
fn snapshot_of(text: &str) -> Option<Snapshot> {
    let mut lines = text.lines().skip(1);
    let mut link = lines.next()?.splitn(4, '\t');
    let peer = lines.next().unwrap_or_default().to_string();
    let state = match link.next()? {
        "waiting" => LinkState::Waiting,
        "connecting" => LinkState::Connecting,
        "connected" => LinkState::Connected,
        "error" => LinkState::Error,
        _ => return None,
    };
    // The file is read trimmed: the tabs of empty fields can be gone.
    let rate = match link.next().unwrap_or_default().split_once(' ') {
        Some(("live", hz)) => Rate::Live(hz.parse().ok()?),
        Some(("last", hz)) => Rate::Last(hz.parse().ok()?),
        _ => Rate::Unknown,
    };
    let why = link.next().unwrap_or_default();
    let failure = FAILURES
        .iter()
        .find(|(_, code)| *code == why)
        .map_or(Failure::Other, |(f, _)| *f);
    let error = link.next().unwrap_or_default().to_string();
    Some(Snapshot {
        state,
        peer,
        error,
        failure,
        rate,
        mismatch: versions_of(text).mismatch,
        peer_apps: Vec::new(),
    })
}

/// What the settings and info windows show of the running server or client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    /// `server` or `client`.
    pub role: String,
    /// State and rate, or what went wrong.
    pub status: String,
    /// The other end, when known.
    pub peer: Option<String>,
    /// The error in full, as the log has it, when `status` says it in
    /// other words.
    pub detail: Option<String>,
    /// The state and the other end for a window title, short, the other
    /// end named once, without the rate.
    pub title: String,
}

/// The running server or client, if one runs, in the words of `lang`.
pub fn read_running(lang: Lang) -> Option<Running> {
    running_of(&read_raw()?, lang)
}

/// [`read_running`] of the whole status file `text`.
fn running_of(text: &str, lang: Lang) -> Option<Running> {
    let mut lines = text.lines();
    let role = lines.next()?.to_string();
    let Some(snap) = snapshot_of(text) else {
        // Written by a Floe from before the state was written as codes.
        let status = lines.next()?.to_string();
        let peer = lines.next().filter(|p| !p.is_empty()).map(str::to_string);
        return Some(Running {
            title: joined(&status, peer.as_deref()),
            role,
            status,
            peer,
            detail: None,
        });
    };
    let as_role = if role == "server" {
        tray::Role::Server
    } else {
        tray::Role::Client
    };
    let labels = crate::settings_ui::tray_labels_in(lang);
    let view = tray::View::in_labels(as_role, &snap, &labels);
    let short = if as_role == tray::Role::Client
        && snap.state == LinkState::Error
        && snap.mismatch.is_none()
    {
        crate::settings_ui::cannot_connect(snap.failure, lang)
    } else {
        None
    };
    let status = view.status_line.clone();
    let steady = tray::View::in_labels(
        as_role,
        &Snapshot {
            rate: Rate::Unknown,
            ..snap.clone()
        },
        &labels,
    );
    let title = match short {
        Some(s) if snap.peer.is_empty() => s,
        Some(s) => format!("{s} \u{b7} {}", snap.peer),
        None => joined(&steady.status_line, steady.peer_line.as_deref()),
    };
    // The error in full when the state says it in other words or cut.
    let detail = (snap.state == LinkState::Error)
        .then(|| said_in(&snap.error, &snap.peer, lang))
        .filter(|e| !e.is_empty() && *e != status);
    Some(Running {
        role,
        status,
        peer: view.peer_line,
        detail,
        title,
    })
}

/// `error`, as the client said it could not connect to `peer`, with the
/// words before what the system said in `lang`; any other error as it is.
fn said_in(error: &str, peer: &str, lang: Lang) -> String {
    match proto::status::cannot_connect_why(error, peer) {
        Some(why) if !peer.is_empty() => crate::error_text::E::CannotConnect.fill(lang, peer, why),
        _ => error.to_string(),
    }
}

/// `status`, and `peer` after it when there is one.
fn joined(status: &str, peer: Option<&str>) -> String {
    match peer {
        Some(p) => format!("{status} \u{b7} {p}"),
        None => status.to_string(),
    }
}

/// The role (`server` or `client`) of the running one, if one runs.
pub fn running_role() -> Option<String> {
    Some(read_raw()?.lines().next()?.to_string())
}

/// The file copies the running one has going, which quitting or starting
/// it again would cut off; 0 when none runs.
pub fn copies_going() -> usize {
    read_raw().map_or(0, |t| copies_of(&t))
}

/// The copies going of the whole status file `text`; 0 for one written by
/// a Floe from before they were written.
fn copies_of(text: &str) -> usize {
    text.lines()
        .nth(6)
        .and_then(|l| l.trim().parse().ok())
        .unwrap_or(0)
}

/// The info window's line on the input threads' priority: its label and
/// value in `lang`, if a server or client runs and raised any. Threads
/// with the same outcome share a line.
pub fn input_threads(lang: Lang) -> Option<(&'static str, String)> {
    let text = read_raw()?;
    input_threads_of(text.lines().nth(3)?, lang)
}

/// [`input_threads`] for the line of the status file `line`.
fn input_threads_of(line: &str, lang: Lang) -> Option<(&'static str, String)> {
    let threads = proto::prio::decode(line);
    let mut groups: Vec<(Vec<String>, PrioOutcome)> = Vec::new();
    for (name, o) in threads {
        match groups.iter_mut().find(|(_, g)| *g == o) {
            Some((names, _)) => names.push(name),
            None => groups.push((vec![name], o)),
        }
    }
    let value = match groups.as_slice() {
        [] => return None,
        [(_, o)] => outcome_text(o, lang),
        _ => groups
            .iter()
            .map(|(names, o)| format!("{}: {}", names.join(", "), outcome_text(o, lang)))
            .collect::<Vec<_>>()
            .join("\n"),
    };
    Some((words(lang)[0], value))
}

/// "Input threads", "realtime", "normal" and "highest" in `lang`.
fn words(lang: Lang) -> [&'static str; 4] {
    match lang {
        Lang::En => ["Input threads", "realtime", "normal", "highest"],
        Lang::Ko => ["입력 스레드", "실시간", "보통", "가장 높음"],
        Lang::Ja => ["入力スレッド", "リアルタイム", "通常", "最高"],
        Lang::ZhCn => ["输入线程", "实时", "普通", "最高"],
        Lang::ZhTw => ["輸入執行緒", "即時", "一般", "最高"],
        Lang::De => ["Eingabe-Threads", "Echtzeit", "normal", "höchste"],
        Lang::Fr => ["Threads d'entrée", "temps réel", "normale", "la plus haute"],
        Lang::Es => ["Hilos de entrada", "tiempo real", "normal", "la más alta"],
    }
}

/// One outcome as the info window shows it. Error texts stay as the
/// system gave them.
fn outcome_text(o: &PrioOutcome, lang: Lang) -> String {
    let [_, realtime, normal, highest] = words(lang);
    match o {
        PrioOutcome::Realtime { priority } => format!("{realtime} (SCHED_RR {priority}, rtkit)"),
        PrioOutcome::Nice { nice, via, .. } => match via {
            Via::Rtkit => format!("nice {nice} (rtkit)"),
            Via::Setpriority => format!("nice {nice}"),
        },
        PrioOutcome::Highest => format!("{highest} (THREAD_PRIORITY_HIGHEST)"),
        PrioOutcome::TimeCritical => "THREAD_PRIORITY_TIME_CRITICAL".to_string(),
        PrioOutcome::UserInteractive => "QoS user-interactive".to_string(),
        PrioOutcome::Normal { reason } if reason.is_empty() => normal.to_string(),
        PrioOutcome::Normal { reason } => format!("{normal} ({reason})"),
    }
}

/// What the running server or client knows of the other side's Floe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Versions {
    /// A peer refused for another protocol version.
    pub mismatch: Option<Mismatch>,
    /// Each connected peer and its Floe version.
    pub peers: Vec<(String, String)>,
}

/// [`Versions`] of the running server or client; empty if none runs.
pub fn versions() -> Versions {
    read_raw().map(|t| versions_of(&t)).unwrap_or_default()
}

/// A name or version as one field of a status file line.
fn field(s: &str) -> String {
    s.replace(|c: char| c.is_control(), " ")
}

/// The two lines of the status file after the priority: the mismatch as
/// `theirs<TAB>peer`, and the peers as `who<TAB>version` pairs.
fn versions_lines(s: &Snapshot) -> String {
    let mismatch = s
        .mismatch
        .as_ref()
        .map(|m| format!("{}\t{}", m.theirs, field(&m.peer)))
        .unwrap_or_default();
    let peers: Vec<String> = s
        .peer_apps
        .iter()
        .map(|(who, v)| format!("{}\t{}", field(who), field(v)))
        .collect();
    format!("{mismatch}\n{}", peers.join("\t"))
}

/// [`Versions`] from the whole status file `text`.
fn versions_of(text: &str) -> Versions {
    let mut lines = text.lines().skip(4);
    let mismatch = lines.next().and_then(|l| {
        let (theirs, peer) = l.split_once('\t')?;
        Some(Mismatch {
            peer: peer.to_string(),
            theirs: theirs.parse().ok()?,
        })
    });
    let fields: Vec<&str> = lines
        .next()
        .filter(|l| !l.is_empty())
        .map(|l| l.split('\t').collect())
        .unwrap_or_default();
    let peers = fields
        .chunks_exact(2)
        .map(|p| (p[0].to_string(), p[1].to_string()))
        .collect();
    Versions { mismatch, peers }
}

fn read_raw() -> Option<String> {
    read_fresh(&path()?)
}

/// What the status file at `path` holds, trimmed; `None` when a server or
/// client that is gone left it, or there is none. One of a Floe that empties
/// the file before it writes it, as those before this one do, is read again
/// a moment later when it was empty: taken for none running, it would have
/// an update cut off the copies going.
fn read_fresh(path: &Path) -> Option<String> {
    for _ in 0..5 {
        let fresh = fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age < STALE);
        if !fresh {
            return None;
        }
        match fs::read_to_string(path) {
            Ok(s) if !s.trim().is_empty() => return Some(s.trim().to_string()),
            _ => thread::sleep(Duration::from_millis(2)),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_write_comes_after_stop() {
        let dir = std::env::temp_dir().join(format!("floe-live-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("floe-status");
        let p = publish_to(path.clone(), tray::Role::Server, Arc::new(Status::new()));
        let mut tries = 0;
        while !path.exists() && tries < 100 {
            thread::sleep(Duration::from_millis(10));
            tries += 1;
        }
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("server\n"), "{text:?}");
        assert_eq!(text.lines().count(), 8, "{text:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        }
        let at = std::time::Instant::now();
        p.stop();
        assert!(at.elapsed() < STOP_WAIT, "{:?}", at.elapsed());
        fs::remove_file(&path).unwrap();
        // Longer than the thread waits between writes.
        thread::sleep(EVERY + Duration::from_millis(300));
        let back = path.exists();
        fs::remove_dir(&dir).unwrap();
        assert!(!back, "the status file was written again after stop");
    }

    /// A folder of its own for one test, empty.
    fn folder(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("floe-live-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_reader_never_sees_the_file_half_written() {
        let dir = folder("whole");
        let path = dir.join("floe-status");
        let texts: Vec<String> = (3..5)
            .map(|n| status_text(tray::Role::Server, &Status::new().snapshot(), "", n))
            .collect();
        keep(&path, &texts[0]).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (done, at, of) = (stop.clone(), path.clone(), texts.clone());
        let writer = thread::spawn(move || {
            for text in of.iter().cycle() {
                if done.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let _ = keep(&at, text);
            }
        });
        let until = Instant::now() + Duration::from_millis(500);
        let (mut reads, mut wrong) = (0, 0);
        while Instant::now() < until {
            // On Windows a file being replaced can refuse to open.
            if let Ok(text) = fs::read_to_string(&path) {
                reads += 1;
                wrong += usize::from(!texts.contains(&text));
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
        let left: Vec<_> = fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "{left:?}");
        fs::remove_dir_all(&dir).unwrap();
        assert!(reads > 0);
        assert_eq!(wrong, 0, "of {reads} reads");
    }

    #[test]
    fn an_unchanged_state_is_marked_and_not_written_again() {
        let dir = folder("same");
        let path = dir.join("floe-status");
        let old = SystemTime::now() - Duration::from_secs(60);
        let age = || {
            let at = fs::metadata(&path).unwrap().modified().unwrap();
            SystemTime::now().duration_since(at).unwrap()
        };
        let set_old = || {
            let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.set_modified(old).unwrap();
        };
        keep(&path, "one\n").unwrap();
        // Another name of the very file: what is written goes to a new one.
        let same = dir.join("same");
        fs::hard_link(&path, &same).unwrap();
        set_old();
        assert_eq!(read_fresh(&path), None, "left behind");
        keep(&path, "one\n").unwrap();
        assert!(age() < STALE, "{:?}", age());
        assert_eq!(read_fresh(&path).as_deref(), Some("one"));
        let marked = fs::metadata(&same).unwrap().modified().unwrap();
        assert!(marked > old, "written again");
        // Changed: written, and what another program put there as well.
        for text in ["two\n", "three\n"] {
            keep(&path, text).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
            assert!(age() < STALE);
            fs::write(&path, "theirs").unwrap();
            keep(&path, text).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        assert_eq!(fs::read_to_string(&same).unwrap(), "one\n");
        fs::remove_file(&path).unwrap();
        keep(&path, "back\n").unwrap();
        assert_eq!(read_fresh(&path).as_deref(), Some("back"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_an_older_floe_is_writing_is_read_again() {
        let dir = folder("older");
        let path = dir.join("floe-status");
        // Emptied, and written a moment after the read began. More than one
        // go: under load the writer can come late.
        let read = (0..50).any(|_| {
            fs::write(&path, "").unwrap();
            let (begins, begun) = mpsc::channel();
            let at = path.clone();
            let writer = thread::spawn(move || {
                begun.recv().unwrap();
                thread::sleep(Duration::from_millis(1));
                fs::write(at, "server\n").unwrap();
            });
            begins.send(()).unwrap();
            let read = read_fresh(&path);
            writer.join().unwrap();
            read.as_deref() == Some("server")
        });
        // One that stays empty is none.
        fs::write(&path, "").unwrap();
        let empty = read_fresh(&path);
        fs::remove_dir_all(&dir).unwrap();
        assert!(read);
        assert_eq!(empty, None);
    }

    #[test]
    fn the_status_file_holds_codes_not_words() {
        let dir = std::env::temp_dir().join(format!("floe-live-codes-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("floe-status");
        let status = Arc::new(Status::new());
        status.set_connected("10.0.0.1:24900");
        let p = publish_to(path.clone(), tray::Role::Client, status);
        let mut tries = 0;
        while !path.exists() && tries < 100 {
            thread::sleep(Duration::from_millis(10));
            tries += 1;
        }
        p.stop();
        let text = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&dir).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "client", "{text:?}");
        assert!(lines[1].starts_with("connected\t"), "{text:?}");
        assert_eq!(lines[2], "10.0.0.1:24900", "{text:?}");
    }

    #[test]
    fn the_copies_going_are_read_back_and_none_from_an_older_file() {
        let s = Status::new();
        s.set_connected("desk (10.0.0.2)");
        let text = status_text(tray::Role::Client, &s.snapshot(), "", 3);
        assert_eq!(copies_of(text.trim()), 3);
        assert_eq!(versions_of(text.trim()), versions_of(&text));
        assert_eq!(
            running_of(text.trim(), Lang::En).map(|r| r.role),
            Some("client".into())
        );
        let none = status_text(tray::Role::Server, &Status::new().snapshot(), "", 0);
        assert_eq!(copies_of(none.trim()), 0);
        // A Floe from before wrote six lines, read trimmed.
        let older: Vec<&str> = text.lines().take(6).collect();
        assert_eq!(copies_of(older.join("\n").trim()), 0);
    }

    #[test]
    fn the_clients_monitors_are_read_back_and_none_from_an_older_file() {
        let s = Status::new();
        let m = |x, y, w, h| proto::Monitor { x, y, w, h };
        s.set_screen("mac", &[m(0, 0, 2560, 1440), m(2560, 458, 1512, 982)]);
        s.set_screen("pc", &[m(-1920, 0, 1920, 1080)]);
        let text = status_text(tray::Role::Server, &Status::new().snapshot(), "", 2)
            + &screens_line(&s.screens());
        assert_eq!(screens_of(text.trim()), s.screens());
        // The lines before read as they did.
        assert_eq!(copies_of(text.trim()), 2);
        assert_eq!(
            running_of(text.trim(), Lang::En).map(|r| r.role),
            Some("server".into())
        );
        // None kept: the copies are the last line, read trimmed.
        let none =
            status_text(tray::Role::Server, &Status::new().snapshot(), "", 0) + &screens_line(&[]);
        assert!(screens_of(none.trim()).is_empty());
        assert_eq!(copies_of(none.trim()), 0);
        // A Floe from before wrote seven lines.
        let older: Vec<&str> = text.lines().take(7).collect();
        assert!(screens_of(older.join("\n").trim()).is_empty());
        // A monitor that does not read is left out, the others kept.
        let bad = text.replace("2560,458,1512,982", "2560,458,x,982");
        assert_eq!(screens_of(&bad)[0].1, [m(0, 0, 2560, 1440)]);
    }

    #[test]
    fn the_window_says_the_state_in_its_own_language() {
        let s = Status::new();
        s.set_connected("desk (10.0.0.2)");
        let text = status_text(tray::Role::Server, &s.snapshot(), "", 0);
        let run = |lang| running_of(text.trim(), lang).unwrap();
        assert_eq!(
            run(Lang::En),
            Running {
                role: "server".into(),
                status: "Connected".into(),
                peer: Some("Client: desk (10.0.0.2)".into()),
                detail: None,
                title: "Connected \u{b7} Client: desk (10.0.0.2)".into(),
            }
        );
        assert_eq!(run(Lang::Ko).status, "연결됨");
        assert_eq!(
            run(Lang::Ko).peer.as_deref(),
            Some("클라이언트: desk (10.0.0.2)")
        );

        // Every state and rate comes back as it went.
        let mut snap = s.snapshot();
        for (state, rate) in [
            (LinkState::Waiting, Rate::Unknown),
            (LinkState::Connecting, Rate::Unknown),
            (LinkState::Connected, Rate::Live(1000)),
            (LinkState::Connected, Rate::Last(125)),
        ] {
            snap.state = state;
            snap.rate = rate;
            let text = status_text(tray::Role::Client, &snap, "", 0);
            assert_eq!(snapshot_of(text.trim()), Some(snap.clone()), "{text:?}");
        }

        // The rate is in the info window's state, not in the title.
        snap.state = LinkState::Connected;
        snap.peer = "10.0.0.1:24900".into();
        for (rate, shown) in [(Rate::Live(1000), "1000 Hz"), (Rate::Last(125), "125 Hz")] {
            snap.rate = rate;
            let r = running_of(&status_text(tray::Role::Client, &snap, "", 0), Lang::En).unwrap();
            assert!(r.status.contains(shown), "{r:?}");
            assert_eq!(r.title, "Connected \u{b7} Server: 10.0.0.1:24900", "{r:?}");
        }
        snap.state = LinkState::Error;
        snap.error = "Cannot connect to h:1:\tno".into();
        snap.failure = Failure::ServerChanged;
        snap.rate = Rate::Unknown;
        let back = snapshot_of(status_text(tray::Role::Client, &snap, "", 0).trim()).unwrap();
        assert_eq!(back.error, "Cannot connect to h:1: no");
        assert_eq!(back.failure, Failure::ServerChanged);
        assert_eq!(
            running_of(&status_text(tray::Role::Client, &snap, "", 0), Lang::En)
                .unwrap()
                .status,
            "The server's identity changed: pair again"
        );

        // Nothing after the state: its empty fields went with the trim.
        let waiting = status_text(tray::Role::Server, &Status::new().snapshot(), "", 0);
        assert_eq!(
            running_of(waiting.trim(), Lang::De).unwrap().status,
            "Warte auf den Client"
        );
        // A file of a Floe from before: shown as it is.
        assert_eq!(
            running_of("client\nVerbunden\nServer: h", Lang::En),
            Some(Running {
                role: "client".into(),
                status: "Verbunden".into(),
                peer: Some("Server: h".into()),
                detail: None,
                title: "Verbunden \u{b7} Server: h".into(),
            })
        );
    }

    #[test]
    fn a_failure_to_connect_is_said_in_words_and_given_in_full() {
        let s = Status::new();
        s.set_connecting("10.0.0.1:24900");
        let error =
            "Cannot connect to 10.0.0.1:24900: i/o error: Connection refused (os error 111)";
        for (f, _) in FAILURES {
            s.set_failed(f, error);
            let text = status_text(tray::Role::Client, &s.snapshot(), "", 0);
            assert_eq!(snapshot_of(text.trim()).unwrap().failure, f);
        }
        s.set_failed(Failure::Refused, error);
        let text = status_text(tray::Role::Client, &s.snapshot(), "", 0);
        let ko = running_of(text.trim(), Lang::Ko).unwrap();
        assert_eq!(
            ko.status,
            "10.0.0.1:24900에 연결할 수 없습니다: 그곳에서 연결을 받는 Floe 서버가 없습니다"
        );
        assert_eq!(
            ko.detail.as_deref(),
            Some(
                "10.0.0.1:24900에 연결할 수 없습니다: i/o error: Connection refused (os error 111)"
            )
        );
        assert_eq!(
            running_of(text.trim(), Lang::En).unwrap().detail.as_deref(),
            Some(error)
        );
        for lang in Lang::ALL {
            let r = running_of(text.trim(), lang).unwrap();
            assert!(
                r.status.contains("10.0.0.1:24900"),
                "{lang:?}: {}",
                r.status
            );
            assert!(!r.status.contains("os error"), "{lang:?}: {}", r.status);
        }
        // Another failure: the error is the state, said once, its first
        // words in the window's language.
        s.set_error(error);
        let text = status_text(tray::Role::Client, &s.snapshot(), "", 0);
        let other = running_of(text.trim(), Lang::Ko).unwrap();
        assert_eq!(
            (other.status.as_str(), other.detail),
            (
                "10.0.0.1:24900에 연결할 수 없습니다: i/o error: Connection refused (os error 111)",
                None
            )
        );
        let en = running_of(text.trim(), Lang::En).unwrap();
        assert_eq!((en.status.as_str(), en.detail), (error, None));
        // An error of another form stays as it is.
        s.set_error("bind 0.0.0.0:24900: in use");
        let text = status_text(tray::Role::Server, &s.snapshot(), "", 0);
        assert_eq!(
            running_of(text.trim(), Lang::Ko).unwrap().status,
            "bind 0.0.0.0:24900: in use"
        );
    }

    #[test]
    fn a_port_the_system_forbids_is_said_in_every_language_and_given_in_full() {
        let s = Status::new();
        let error = "cannot receive on 0.0.0.0:24900 (TCP): Permission denied (os error 13)";
        s.set_failed(Failure::PortForbidden, error);
        let text = status_text(tray::Role::Server, &s.snapshot(), "", 0);
        for lang in Lang::ALL {
            let r = running_of(text.trim(), lang).unwrap();
            assert!(!r.status.contains("os error"), "{lang:?}: {r:?}");
            assert!(!r.status.ends_with('\u{2026}'), "cut: {lang:?}: {r:?}");
            assert_eq!(r.detail.as_deref(), Some(error), "{lang:?}");
            assert_eq!(r.title, r.status, "{lang:?}");
        }
        let ko = running_of(text.trim(), Lang::Ko).unwrap();
        assert!(ko.status.contains("포트"), "{ko:?}");
    }

    #[test]
    fn waiting_for_a_permission_is_said_in_the_window_language() {
        let s = Status::new();
        let waited = s.wait_for_permission(
            Failure::NeedsAccessInput,
            "waiting for Accessibility",
            Duration::from_millis(1),
            |prompt| {
                if !prompt {
                    s.request_quit();
                }
                false
            },
        );
        assert!(!waited);
        let text = status_text(tray::Role::Server, &s.snapshot(), "", 0);
        let ko = running_of(text.trim(), Lang::Ko).unwrap();
        assert!(
            ko.status.starts_with("손쉬운 사용 권한을 기다리는 중"),
            "{ko:?}"
        );
        assert!(ko.status.contains("입력 모니터링"), "{ko:?}");
        // A client that cannot connect for another reason: the tray's words
        // before what the system said.
        let c = Status::new();
        c.set_connecting("10.0.0.1:24900");
        c.set_error("Cannot connect to 10.0.0.1:24900: i/o error: Host is down (os error 64)");
        let text = status_text(tray::Role::Client, &c.snapshot(), "", 0);
        assert_eq!(
            running_of(text.trim(), Lang::Ja).unwrap().status,
            "10.0.0.1:24900 に接続できません: i/o error: Host is down (os error 64)"
        );
    }

    #[test]
    fn the_title_says_why_in_a_few_words_and_the_server_once() {
        let addr = "10.0.0.1:24900";
        let s = Status::new();
        s.set_connecting(addr);
        let error =
            "Cannot connect to 10.0.0.1:24900: i/o error: Connection reset by peer (os error 104)";
        let text = |f| {
            s.set_failed(f, error);
            status_text(tray::Role::Client, &s.snapshot(), "", 0)
        };
        let closed = text(Failure::Closed);
        let run = |lang| running_of(closed.trim(), lang).unwrap();
        assert_eq!(
            run(Lang::Ko).title,
            "연결할 수 없음(연결 도중 끊김) \u{b7} 10.0.0.1:24900"
        );
        assert_eq!(
            run(Lang::En).title,
            "Cannot connect (closed while connecting) \u{b7} 10.0.0.1:24900"
        );
        let connecting = FAILURES.iter().filter(|(f, _)| {
            !matches!(
                f,
                Failure::NeedsAccess | Failure::NeedsAccessInput | Failure::PortForbidden
            )
        });
        for &(f, _) in connecting {
            let text = text(f);
            for lang in Lang::ALL {
                let r = running_of(text.trim(), lang).unwrap();
                let shown = format!("{lang:?} {f:?}: {r:?}");
                assert_eq!(r.title.matches(addr).count(), 1, "{shown}");
                assert!(r.title.ends_with(&format!(" \u{b7} {addr}")), "{shown}");
                assert!(!r.title.contains("{why}"), "{shown}");
                assert_ne!(r.title, joined(&r.status, r.peer.as_deref()), "{shown}");
                // The info window's lines name it once too.
                let lines = joined(&r.status, r.peer.as_deref());
                assert_eq!(lines.matches(addr).count(), 1, "{shown}");
                let detail = r.detail.as_deref().unwrap_or_default();
                assert!(
                    detail.ends_with("Connection reset by peer (os error 104)"),
                    "{shown}"
                );
                assert_eq!(detail.matches(addr).count(), 1, "{shown}");
                if lang != Lang::En {
                    assert!(!detail.contains("Cannot connect"), "{shown}");
                }
            }
        }
        // A reason without words: its sentence, the server in it once.
        let r = running_of(text(Failure::Other).trim(), Lang::Ko).unwrap();
        assert_eq!(r.title.matches(addr).count(), 1, "{r:?}");
        assert!(
            r.title.starts_with("10.0.0.1:24900에 연결할 수 없습니다: "),
            "{r:?}"
        );
        // A server's state is as it was.
        let server = Status::new();
        server.set_connected("desk (10.0.0.2)");
        let text = status_text(tray::Role::Server, &server.snapshot(), "", 0);
        assert_eq!(
            running_of(text.trim(), Lang::Ko).unwrap().title,
            "연결됨 \u{b7} 클라이언트: desk (10.0.0.2)"
        );
    }

    #[test]
    fn the_own_folder_is_never_the_shared_temporary_one() {
        // A path from the root is absolute only with a drive on Windows.
        let p = |s: &str| {
            Some(PathBuf::from(if cfg!(windows) && s.starts_with('/') {
                format!("C:{s}")
            } else {
                s.to_string()
            }))
        };
        let run = p("/run/user/1000");
        assert_eq!(dir_of(run.clone(), None, p("/home/u"), false), run);
        assert_eq!(
            dir_of(None, p("/home/u/.c"), p("/home/u"), false),
            p("/home/u/.c/floe")
        );
        assert_eq!(
            dir_of(None, None, p("/home/u"), false),
            p("/home/u/.cache/floe")
        );
        assert_eq!(
            dir_of(p("run"), p("cache"), p("/home/u"), false),
            p("/home/u/.cache/floe"),
            "relative ones are not taken"
        );
        assert_eq!(
            dir_of(None, p("/x"), p("/Users/u"), true),
            p("/Users/u/Library/Caches/floe")
        );
        assert_eq!(dir_of(None, None, None, false), None);
        assert_eq!(dir_of(None, None, p("home"), true), None);
    }

    #[test]
    fn a_lock_is_held_until_dropped() {
        let dir = std::env::temp_dir()
            .join(format!("floe-live-lock-{}", std::process::id()))
            .join("own");
        let first = lock_in(&dir, "x.lock", Duration::ZERO).unwrap();
        assert!(first.is_some());
        let at = Instant::now();
        assert!(
            lock_in(&dir, "x.lock", Duration::from_millis(300))
                .unwrap()
                .is_none()
        );
        assert!(at.elapsed() >= Duration::from_millis(300));
        assert!(lock_in(&dir, "y.lock", Duration::ZERO).unwrap().is_some());
        // What a program started from another thread holds until its exec.
        let copy = first.as_ref().unwrap().file().try_clone().unwrap();
        drop(first);
        assert!(lock_in(&dir, "x.lock", Duration::ZERO).unwrap().is_some());
        drop(copy);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&dir.join("x.lock")), 0o600);
        }
        for f in ["x.lock", "y.lock"] {
            fs::remove_file(dir.join(f)).unwrap();
        }
        fs::remove_dir(&dir).unwrap();
        fs::remove_dir(dir.parent().unwrap()).unwrap();
    }

    /// Its own folder for a test, not there yet.
    fn lock_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("floe-live-{name}-{}", std::process::id()))
    }

    #[test]
    fn locks_nobody_holds_go_with_what_is_beside_them() {
        let dir = lock_dir("forget");
        let locks: [(&str, &[&str]); 2] = [("x.lock", &["x.port"]), ("y.lock", &["y.port"])];
        // No folder: nothing to do, and none is made.
        forget_locks(&dir, &locks).unwrap();
        assert!(!dir.exists());
        drop(lock_in(&dir, "x.lock", Duration::ZERO).unwrap().unwrap());
        let held = lock_in(&dir, "y.lock", Duration::ZERO).unwrap().unwrap();
        for f in ["x.port", "y.port", "other"] {
            fs::write(dir.join(f), "1").unwrap();
        }
        forget_locks(&dir, &locks).unwrap();
        let left = |f: &str| dir.join(f).exists();
        assert!(!left("x.lock") && !left("x.port"));
        assert!(left("y.lock") && left("y.port") && left("other"));
        assert!(lock_in(&dir, "y.lock", Duration::ZERO).unwrap().is_none());
        // One let go of a moment later goes too.
        let later = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        forget_locks(&dir, &locks).unwrap();
        later.join().unwrap();
        assert!(!left("y.lock") && !left("y.port") && left("other"));
        fs::remove_file(dir.join("other")).unwrap();
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn a_lock_taken_away_while_waited_for_is_not_taken() {
        let dir = lock_dir("waited");
        let first = lock_in(&dir, "x.lock", Duration::ZERO).unwrap().unwrap();
        let (d, wait) = (dir.clone(), Duration::from_secs(5));
        let second = thread::spawn(move || lock_in(&d, "x.lock", wait).unwrap());
        thread::sleep(Duration::from_millis(300));
        // The one holding it takes its file away, as `forget_locks` does.
        fs::remove_file(dir.join("x.lock")).unwrap();
        drop(first);
        let second = second.join().unwrap();
        assert!(second.is_some());
        // The one that waited holds the lock everybody else finds.
        assert!(lock_in(&dir, "x.lock", Duration::ZERO).unwrap().is_none());
        drop(second);
        fs::remove_file(dir.join("x.lock")).unwrap();
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn a_lock_found_gone_after_a_long_wait_is_opened_again_while_its_folder_goes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = lock_dir("late");
        let first = lock_in(&dir, "x.lock", Duration::ZERO).unwrap().unwrap();
        let (opened, is_opened) = std::sync::mpsc::channel();
        let (d, path) = (dir.clone(), dir.join("x.lock"));
        let second = thread::spawn(move || {
            let opens = AtomicUsize::new(0);
            // Its folder is just going the second time, once.
            let open = || match opens.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    opened.send(()).unwrap();
                    open_private(&path, false)
                }
                1 => Err(io::ErrorKind::NotFound.into()),
                _ => open_private(&path, false),
            };
            lock_with(Duration::from_secs(60), || make_dir(&d), open).unwrap()
        });
        // Waited for longer than a lock just going is opened again for.
        is_opened.recv().unwrap();
        thread::sleep(GOING_WAIT);
        fs::remove_file(dir.join("x.lock")).unwrap();
        drop(first);
        assert!(second.join().unwrap().is_some());
        fs::remove_file(dir.join("x.lock")).unwrap();
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn an_invalid_argument_is_a_lock_going_only_for_opening_it_on_macos() {
        use std::cell::Cell;
        let invalid = || io::Error::from_raw_os_error(22);
        let (path, tries) = (lock_dir("invalid"), Cell::new(0));
        let mac = cfg!(target_os = "macos");
        let count = || tries.replace(tries.get() + 1);
        let wait = || Instant::now() + GOING_WAIT;
        // Over in a moment: opened then.
        let twice = || match count() {
            0 | 1 => Err(invalid()),
            _ => open_private(&path, false),
        };
        assert_eq!(open_lock(wait(), || Ok(()), twice).is_ok(), mac);
        assert_eq!(tries.replace(0), if mac { 3 } else { 1 });
        let _ = fs::remove_file(&path);
        // Going on: an error once the time is over.
        let start = Instant::now();
        let always = || {
            count();
            Err(invalid())
        };
        let e = open_lock(wait(), || Ok(()), always).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(22));
        assert_eq!(start.elapsed() >= GOING_WAIT, mac);
        assert_eq!(tries.replace(0) > 1, mac);
        // From making the folder: an error at once.
        let make = || {
            count();
            Err(invalid())
        };
        let e = open_lock(wait(), make, || open_private(&path, false)).unwrap_err();
        assert_eq!((e.raw_os_error(), tries.get()), (Some(22), 1));
    }

    #[test]
    fn two_never_hold_a_lock_that_is_taken_away_again_and_again() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let dir = Arc::new(lock_dir("race"));
        let (inside, taken) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (both, end) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let takers: Vec<_> = (0..4)
            .map(|_| {
                let (dir, inside, taken) = (dir.clone(), inside.clone(), taken.clone());
                let (both, end) = (both.clone(), end.clone());
                thread::spawn(move || {
                    while !end.load(Ordering::SeqCst) {
                        let Some(held) = lock_in(&dir, "x.lock", Duration::ZERO).unwrap() else {
                            thread::yield_now();
                            continue;
                        };
                        if inside.fetch_add(1, Ordering::SeqCst) > 0 {
                            both.store(true, Ordering::SeqCst);
                        }
                        thread::yield_now();
                        inside.fetch_sub(1, Ordering::SeqCst);
                        taken.fetch_add(1, Ordering::SeqCst);
                        drop(held);
                    }
                })
            })
            .collect();
        // At least a second, and longer where a slow computer needs it. The
        // lock goes again only once it was taken since it last went: one that
        // finds the folder gone each time it made it opens no lock in it, and
        // gives up after `GOING_WAIT`.
        let (start, mut last) = (Instant::now(), 0);
        while start.elapsed() < Duration::from_secs(1)
            || (taken.load(Ordering::SeqCst) <= 100 && start.elapsed() < Duration::from_secs(60))
        {
            if taken.load(Ordering::SeqCst) == last {
                thread::yield_now();
                continue;
            }
            forget_locks(&dir, &[("x.lock", &[])]).unwrap();
            let _ = fs::remove_dir(&*dir);
            last = taken.load(Ordering::SeqCst);
        }
        end.store(true, Ordering::SeqCst);
        for t in takers {
            t.join().unwrap();
        }
        assert!(!both.load(Ordering::SeqCst));
        assert!(taken.load(Ordering::SeqCst) > 100);
        let _ = fs::remove_file(dir.join("x.lock"));
        let _ = fs::remove_dir(&*dir);
    }

    #[test]
    fn outcomes_read_in_every_language() {
        for lang in Lang::ALL {
            let [label, realtime, normal, highest] = words(lang);
            assert!(!label.is_empty() && !realtime.is_empty());
            let rt = outcome_text(&PrioOutcome::Realtime { priority: 10 }, lang);
            assert_eq!(rt, format!("{realtime} (SCHED_RR 10, rtkit)"));
            let n = outcome_text(
                &PrioOutcome::Normal {
                    reason: "rtkit: refused".into(),
                },
                lang,
            );
            assert_eq!(n, format!("{normal} (rtkit: refused)"));
            let h = outcome_text(&PrioOutcome::Highest, lang);
            assert!(h.starts_with(highest), "{h}");
        }
        let nice = PrioOutcome::Nice {
            nice: -15,
            via: Via::Rtkit,
            refused: "x".into(),
        };
        assert_eq!(outcome_text(&nice, Lang::En), "nice -15 (rtkit)");
        assert_eq!(
            outcome_text(&PrioOutcome::TimeCritical, Lang::Ko),
            "THREAD_PRIORITY_TIME_CRITICAL"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_log_is_for_this_user_alone() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let top = std::env::temp_dir().join(format!("floe-log-mode-{}", std::process::id()));
        let dir = top.join("floe");
        let log = dir.join("floe.log");
        io::Write::write_all(&mut open_log(&log).unwrap(), b"one ").unwrap();
        let made = [mode(&dir), mode(&log)];
        // As an earlier Floe left them.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&log, fs::Permissions::from_mode(0o644)).unwrap();
        io::Write::write_all(&mut open_log(&log).unwrap(), b"two").unwrap();
        let narrowed = [mode(&dir), mode(&log)];
        let text = fs::read_to_string(&log).unwrap();
        fs::remove_dir_all(&top).unwrap();
        assert_eq!(made, [0o700, 0o600]);
        assert_eq!(narrowed, [0o700, 0o600]);
        assert_eq!(text, "one two");
    }

    #[test]
    fn threads_with_one_outcome_share_a_line() {
        let rt = PrioOutcome::Realtime { priority: 10 };
        let normal = PrioOutcome::Normal {
            reason: "rtkit: no".into(),
        };
        let same = proto::prio::encode(&[("capture", rt.clone()), ("motion out", rt.clone())]);
        assert_eq!(
            input_threads_of(&same, Lang::En),
            Some(("Input threads", "realtime (SCHED_RR 10, rtkit)".into()))
        );
        let mixed =
            proto::prio::encode(&[("inject", rt.clone()), ("motion in", normal), ("libei", rt)]);
        assert_eq!(
            input_threads_of(&mixed, Lang::Ko),
            Some((
                "입력 스레드",
                "inject, libei: 실시간 (SCHED_RR 10, rtkit)\nmotion in: 보통 (rtkit: no)".into()
            ))
        );
        assert_eq!(input_threads_of("", Lang::En), None);
    }

    #[test]
    fn the_other_sides_version_goes_through_the_status_file() {
        let s = Status::new();
        s.set_connected("desk, lap\ttop");
        s.set_peer_apps(vec![
            ("desk".into(), "0.2.0".into()),
            ("lap\ttop".into(), "0.2.1".into()),
        ]);
        s.set_mismatch("10.0.0.3", 5);
        let text = format!("server\nConnected\n\n\n{}\n", versions_lines(&s.snapshot()));
        // As read_raw gives it.
        let got = versions_of(text.trim());
        assert_eq!(
            got,
            Versions {
                mismatch: Some(Mismatch {
                    peer: "10.0.0.3".into(),
                    theirs: 5
                }),
                peers: vec![
                    ("desk".into(), "0.2.0".into()),
                    ("lap top".into(), "0.2.1".into())
                ],
            }
        );
        let none = format!(
            "client\nConnecting\n\n\n{}\n",
            versions_lines(&Status::new().snapshot())
        );
        assert_eq!(versions_of(none.trim()), Versions::default());
        // A status file of a server or client from before these lines.
        assert_eq!(versions_of("server\nWaiting\n\nx"), Versions::default());
    }
}
