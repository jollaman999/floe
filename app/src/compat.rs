//! Floe 0.1, and the 0.2 builds before the locks in the user's own folder
//! (`live::lock`), held loopback ports as their one-instance locks:
//! [`SERVER`] while a server or client ran, [`INFO`] and [`SETTINGS`] while
//! its windows were open. Such a Floe does not see the locks this one
//! takes, nor this one its ports, so both would run side by side. This one
//! holds the ports as well, so that an older Floe started after it finds
//! it running; and a server or client asks an older one of this user that
//! runs to quit before it starts (see [`take_server_port`]).
//!
//! Such a Floe's settings and info windows close when told `q` on their
//! port, as its server or client told them as it quit: install run again
//! closes them so (see [`close_window`]), and the newer program opens them
//! again.
//!
//! Needed only while a Floe from before 0.2.0 may run beside this one:
//! through 0.2.x. Remove this module and its callers in 0.3.0.

use std::fs;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// The port an older Floe's server or client held.
pub const SERVER: u16 = 24906;
/// The port an older Floe's info window held.
pub const INFO: u16 = 24907;
/// The port an older Floe's settings window held.
pub const SETTINGS: u16 = 24908;

/// How long [`hold`] goes on trying for a port held by something else.
const HOLD_WAIT: Duration = Duration::from_secs(30);
/// How often a port or the quit mark is looked at.
const POLL: Duration = Duration::from_millis(100);
/// An older Floe looks at the settings file every second: one that did not
/// take the quit mark away within this does not know it (0.1.0 and 0.1.1).
const MARK_WAIT: Duration = Duration::from_secs(3);
/// How long an older Floe that took the mark is given to quit, as
/// `install` gives one: it may take a few seconds to let go of the input.
const QUIT_WAIT: Duration = Duration::from_secs(10);
/// How long an older Floe's window is given to close: it looks at its port
/// on every frame, at least twice a second.
const WINDOW_WAIT: Duration = Duration::from_secs(2);
/// An older Floe writes its status file every second: one written longer
/// ago than this is from one that is gone.
const STALE: Duration = Duration::from_secs(3);

/// The ports held, for as long as the process runs.
static HELD: Mutex<Vec<TcpListener>> = Mutex::new(Vec::new());

fn keep(l: TcpListener) {
    HELD.lock().unwrap_or_else(|e| e.into_inner()).push(l);
}

/// Whether this process holds `port`.
fn held_here(port: u16) -> bool {
    HELD.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|l| l.local_addr().is_ok_and(|a| a.port() == port))
}

fn bind(port: u16) -> Option<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok()
}

/// Binds `port`, trying for `wait`.
fn bind_within(port: u16, wait: Duration) -> Option<TcpListener> {
    let until = Instant::now() + wait;
    loop {
        if let Some(l) = bind(port) {
            return Some(l);
        }
        if Instant::now() >= until {
            return None;
        }
        thread::sleep(POLL);
    }
}

/// Holds `port` for as long as the process runs. While something else
/// holds it (another program, another user's Floe, or the one before this
/// one letting go as it ends), tries again for [`HOLD_WAIT`] on a thread of
/// its own: nothing here waits for it.
pub fn hold(port: u16) {
    if let Some(l) = bind(port) {
        keep(l);
        return;
    }
    let _ = thread::Builder::new()
        .name("old-port".into())
        .spawn(move || {
            if let Some(l) = bind_within(port, HOLD_WAIT) {
                keep(l);
            }
        });
}

/// Holds [`SERVER`] before a server or client starts, asking an older Floe
/// of this user that holds it to quit first: whether one quit, or why one
/// still runs and this one is not to start. A port held by another program
/// or another user's Floe is not waited for (see [`hold`]).
pub fn take_server_port() -> Result<bool, String> {
    let Some(older) = Older::here() else {
        hold(SERVER);
        return Ok(false);
    };
    match older.stop()? {
        Stopped::Free(l) => {
            keep(l);
            Ok(false)
        }
        Stopped::NotOurs => {
            hold(SERVER);
            Ok(false)
        }
        Stopped::Quit(l) => {
            keep(l);
            Ok(true)
        }
    }
}

/// Asks an older Floe's server or client of this user that runs to quit,
/// as `install` does with one of this version: whether one quit, or why
/// one still runs.
pub fn stop_older() -> Result<bool, String> {
    let Some(older) = Older::here() else {
        return Ok(false);
    };
    Ok(matches!(older.stop()?, Stopped::Quit(_)))
}

/// Asks the window of an older Floe that holds `port` ([`INFO`] or
/// [`SETTINGS`]) to close, as its server or client did as it quit, and
/// waits a moment for it to let go: whether one held it. Not when this
/// process holds the port.
pub fn close_window(port: u16) -> bool {
    if held_here(port) || bind(port).is_some() {
        return false;
    }
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(300)) else {
        return false;
    };
    let _ = std::io::Write::write_all(&mut s, b"q");
    drop(s);
    drop(bind_within(port, WINDOW_WAIT));
    true
}

/// An older Floe's server or client of this user, if one runs.
struct Older {
    port: u16,
    /// Where it writes its status file every second.
    status: Vec<PathBuf>,
    /// The settings file: the quit mark goes beside it.
    settings: PathBuf,
    mark_wait: Duration,
    quit_wait: Duration,
}

/// What [`Older::stop`] found.
#[derive(Debug)]
enum Stopped {
    /// The port was free: bound now.
    Free(TcpListener),
    /// Something holds the port that is not an older Floe of this user.
    NotOurs,
    /// An older Floe held it and quit when asked: bound now.
    Quit(TcpListener),
}

impl Older {
    fn here() -> Option<Older> {
        Some(Older {
            port: SERVER,
            status: status_files(),
            settings: crate::config::path()?,
            mark_wait: MARK_WAIT,
            quit_wait: QUIT_WAIT,
        })
    }

    /// Binds the port; while an older Floe of this user holds it, one whose
    /// status file is fresh, asks it to quit as `install` does (the quit
    /// mark beside the settings file, which it takes away as it sees the
    /// file change) and waits for it to let go.
    fn stop(&self) -> Result<Stopped, String> {
        if let Some(l) = bind(self.port) {
            return Ok(Stopped::Free(l));
        }
        if !self.status.iter().any(|p| written_lately(p)) {
            return Ok(Stopped::NotOurs);
        }
        let mark = self.settings.with_file_name(crate::install::QUIT_MARK);
        ask(&mark, &self.settings).map_err(|e| {
            let _ = fs::remove_file(&mark);
            format!("cannot ask the Floe of an older version running here to quit: {e}")
        })?;
        let until = Instant::now() + self.mark_wait;
        while mark.exists() {
            if let Some(l) = bind(self.port) {
                // Gone before it looked: left behind, the mark would end
                // this one at its first settings change.
                let _ = fs::remove_file(&mark);
                return Ok(Stopped::Quit(l));
            }
            if Instant::now() >= until {
                let _ = fs::remove_file(&mark);
                return Err("a Floe of an older version runs here and cannot be asked \
                            to quit: quit it in its tray, then start Floe again"
                    .into());
            }
            thread::sleep(POLL);
        }
        bind_within(self.port, self.quit_wait)
            .map(Stopped::Quit)
            .ok_or_else(|| {
                "the Floe of an older version running here did not quit: \
                 quit it in its tray, then start Floe again"
                    .into()
            })
    }
}

/// Puts the quit `mark` beside the `settings` file and touches that, which
/// makes a running Floe look.
fn ask(mark: &Path, settings: &Path) -> std::io::Result<()> {
    if let Some(dir) = settings.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(mark, b"")?;
    fs::File::options()
        .create(true)
        .append(true)
        .open(settings)?
        .set_modified(SystemTime::now())
}

/// Where an older Floe writes its status file: in `XDG_RUNTIME_DIR`, else
/// the temporary folder. On Linux also the user's runtime folder, for one
/// started with `XDG_RUNTIME_DIR` set when this one was not.
fn status_files() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    #[cfg(target_os = "linux")]
    dirs.push(PathBuf::from(format!("/run/user/{}", uid())));
    dirs.push(std::env::temp_dir());
    dirs.dedup();
    dirs.into_iter().map(|d| d.join("floe-status")).collect()
}

/// Whether `path` was written less than [`STALE`] ago, by this user: in the
/// shared temporary folder another user's would be there too.
fn written_lately(path: &Path) -> bool {
    let Ok(m) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::uid(&m) != uid() {
        return false;
    }
    m.modified()
        .is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or_default() < STALE)
}

#[cfg(unix)]
fn uid() -> u32 {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { getuid() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A folder of its own for test `name`, with a settings file and a
    /// status file.
    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("floe-compat-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn older(dir: &Path, port: u16) -> Older {
        Older {
            port,
            status: vec![dir.join("floe-status")],
            settings: dir.join("floe.conf"),
            mark_wait: Duration::from_millis(1500),
            quit_wait: Duration::from_secs(2),
        }
    }

    fn free_port() -> (TcpListener, u16) {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        (l, port)
    }

    /// What an older Floe's server or client does: holds `l`, writes its
    /// status file every 200 ms, and, if it `knows` the quit mark, takes it
    /// away as the settings file changes and lets go of `l` when it
    /// `quits`. Ends when `stop` is set.
    fn fake_older(
        dir: &Path,
        l: TcpListener,
        knows: bool,
        quits: bool,
        stop: Arc<AtomicBool>,
    ) -> thread::JoinHandle<()> {
        let status = dir.join("floe-status");
        let settings = dir.join("floe.conf");
        let mark = settings.with_file_name(crate::install::QUIT_MARK);
        fs::write(&status, "server\n").unwrap();
        let stamp = move |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
        thread::spawn(move || {
            let mut l = Some(l);
            let last = stamp(&settings);
            while !stop.load(Ordering::Acquire) {
                let _ = fs::write(&status, "server\n");
                if knows && stamp(&settings) != last && fs::remove_file(&mark).is_ok() && quits {
                    l = None;
                    let _ = fs::remove_file(&status);
                    break;
                }
                thread::sleep(Duration::from_millis(200));
            }
            drop(l);
        })
    }

    fn clean(dir: &Path) {
        for f in ["floe-status", "floe.conf", crate::install::QUIT_MARK] {
            let _ = fs::remove_file(dir.join(f));
        }
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn a_free_port_is_bound() {
        let dir = folder("free");
        let (l, port) = free_port();
        drop(l);
        let got = older(&dir, port).stop().unwrap();
        assert!(matches!(got, Stopped::Free(_)), "{got:?}");
        assert!(bind(port).is_none(), "the port is held now");
        assert!(!dir.join("floe.conf").exists(), "nothing was asked");
        clean(&dir);
    }

    #[test]
    fn another_program_on_the_port_is_left_alone() {
        let dir = folder("other");
        let (l, port) = free_port();
        let at = Instant::now();
        let got = older(&dir, port).stop().unwrap();
        assert!(matches!(got, Stopped::NotOurs), "{got:?}");
        assert!(at.elapsed() < Duration::from_millis(500), "not waited for");
        assert!(
            !dir.join("floe.conf").exists(),
            "the settings were not touched"
        );
        assert!(!dir.join(crate::install::QUIT_MARK).exists());
        // A status file of another time is not one of a Floe that runs.
        fs::write(dir.join("floe-status"), "server\n").unwrap();
        let old = SystemTime::now() - Duration::from_secs(10);
        fs::File::options()
            .append(true)
            .open(dir.join("floe-status"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let got = older(&dir, port).stop().unwrap();
        assert!(matches!(got, Stopped::NotOurs), "{got:?}");
        drop(l);
        clean(&dir);
    }

    #[test]
    fn an_older_floe_of_this_user_is_asked_to_quit() {
        let dir = folder("quits");
        let (l, port) = free_port();
        let stop = Arc::new(AtomicBool::new(false));
        let fake = fake_older(&dir, l, true, true, stop.clone());
        thread::sleep(Duration::from_millis(100));
        let got = older(&dir, port).stop().unwrap();
        assert!(matches!(got, Stopped::Quit(_)), "{got:?}");
        assert!(bind(port).is_none(), "the port is held now");
        assert!(
            !dir.join(crate::install::QUIT_MARK).exists(),
            "no mark is left to end this one later"
        );
        stop.store(true, Ordering::Release);
        fake.join().unwrap();
        clean(&dir);
    }

    #[test]
    fn an_older_floe_that_does_not_know_the_mark_stops_this_one() {
        let dir = folder("unknown");
        let (l, port) = free_port();
        let stop = Arc::new(AtomicBool::new(false));
        let fake = fake_older(&dir, l, false, false, stop.clone());
        thread::sleep(Duration::from_millis(100));
        let at = Instant::now();
        let got = older(&dir, port).stop();
        assert!(got.is_err(), "{got:?}");
        assert!(at.elapsed() >= Duration::from_millis(1500));
        assert!(
            !dir.join(crate::install::QUIT_MARK).exists(),
            "the mark was taken back"
        );
        assert!(bind(port).is_none(), "it still runs");
        stop.store(true, Ordering::Release);
        fake.join().unwrap();
        clean(&dir);
    }

    #[test]
    fn an_older_floe_that_does_not_quit_stops_this_one() {
        let dir = folder("stays");
        let (l, port) = free_port();
        let stop = Arc::new(AtomicBool::new(false));
        let fake = fake_older(&dir, l, true, false, stop.clone());
        thread::sleep(Duration::from_millis(100));
        let got = older(&dir, port).stop();
        assert!(got.is_err(), "{got:?}");
        assert!(bind(port).is_none(), "it still runs");
        stop.store(true, Ordering::Release);
        fake.join().unwrap();
        clean(&dir);
    }

    /// What an older Floe's window does with `l`: closes when told `q`,
    /// letting go of it; comes to the front (nothing here) when told
    /// anything else. Ends when `stop` is set.
    fn fake_window(l: TcpListener, stop: Arc<AtomicBool>) -> thread::JoinHandle<Vec<u8>> {
        l.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            let mut told = Vec::new();
            while !stop.load(Ordering::Acquire) {
                if let Ok((mut s, _)) = l.accept() {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut b = [0u8; 1];
                    if matches!(std::io::Read::read(&mut s, &mut b), Ok(1)) {
                        told.push(b[0]);
                        if b[0] == b'q' {
                            break;
                        }
                    }
                }
                thread::sleep(Duration::from_millis(50));
            }
            drop(l);
            told
        })
    }

    #[test]
    fn an_older_window_is_told_to_close_and_let_go() {
        let (l, port) = free_port();
        let stop = Arc::new(AtomicBool::new(false));
        let window = fake_window(l, stop.clone());
        assert!(close_window(port), "one held it");
        assert!(bind(port).is_some(), "let go");
        stop.store(true, Ordering::Release);
        assert_eq!(window.join().unwrap(), b"q");
        // None open: nothing to close.
        assert!(!close_window(port));
    }

    #[test]
    fn a_window_port_this_process_holds_is_not_told() {
        let (l, port) = free_port();
        keep(l);
        let at = Instant::now();
        assert!(!close_window(port));
        assert!(at.elapsed() < Duration::from_millis(500), "not waited for");
        assert!(bind(port).is_none(), "still held");
    }

    #[test]
    fn a_held_port_is_taken_once_let_go() {
        let (l, port) = free_port();
        hold(port);
        drop(l);
        let until = Instant::now() + Duration::from_secs(3);
        while bind(port).is_some() && Instant::now() < until {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(bind(port).is_none(), "held after the other let go");
    }
}
