//! Whether this computer's desktop session is used from another computer:
//! a remote desktop (RDP, VNC, Screen Sharing) or an X display forwarded
//! over SSH. Floe then moves no input to or from other computers: someone
//! away from a server would work its clients, and a client would put the
//! server's input into a session someone else is looking at. The server
//! keeps the cursor home (`server::session_lock`), the client lets go of
//! its connection (`client::session`), and both say so once.
//!
//! - Windows: `GetSystemMetrics(SM_REMOTESESSION)`, or the session's
//!   `WTSClientProtocolType` not the console's. The server and the client
//!   each read them ([`windows`] decides).
//! - Linux: xrdp's `XRDP_SESSION`, an X display on another host
//!   ([`display_elsewhere`], as SSH forwards it), or logind's `Remote` of
//!   the graphical session, which is set for a session opened from another
//!   host. A desktop shared as it is (GNOME Remote Desktop, KRdp, KRFB)
//!   is not seen: neither says on the bus that a viewer is connected.
//! - macOS: `screensharingd` runs, which launchd starts for a Screen
//!   Sharing or Remote Management connection.
//!
//! `None`: not known, taken as not remote.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::Mutex;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::{Duration, Instant};

/// How long a look is taken as it was: a client asks several times a
/// second.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const LOOK_EVERY: Duration = Duration::from_millis(500);

/// Windows: whether a session with this `SM_REMOTESESSION` metric and this
/// `WTSClientProtocolType` (`None`: not read) is used remotely. The console
/// is protocol 0; RDP is 2.
pub fn windows(remote_metric: i32, protocol: Option<u16>) -> bool {
    remote_metric != 0 || protocol.is_some_and(|p| p != 0)
}

/// Whether the X display named `display` is on another host:
/// `localhost:10.0` as SSH forwards it, `host:0`. Not `:0`, `unix:0`, or a
/// socket path (XQuartz).
pub fn display_elsewhere(display: &str) -> bool {
    let Some((host, _)) = display.rsplit_once(':') else {
        return false;
    };
    let host = host.trim_end_matches(':');
    !host.is_empty() && host != "unix" && !host.contains('/')
}

/// Linux: whether the environment says the session is remote: xrdp's
/// `XRDP_SESSION` is set, or `DISPLAY` is on another host.
pub fn linux_env(xrdp: bool, display: Option<&str>) -> bool {
    xrdp || display.is_some_and(display_elsewhere)
}

/// Whether this session is used from another computer (see the module
/// documentation); looked at again at most every [`LOOK_EVERY`].
#[cfg(target_os = "linux")]
pub fn session() -> Option<bool> {
    if env_remote() {
        return Some(true);
    }
    cached(linux::logind_remote)
}

/// [`session`], looked at now: for one who was told of a change.
#[cfg(target_os = "linux")]
pub fn look() -> Option<bool> {
    if env_remote() {
        return Some(true);
    }
    linux::logind_remote()
}

/// Whether this process's environment says the session is remote.
#[cfg(target_os = "linux")]
fn env_remote() -> bool {
    let display = std::env::var("DISPLAY").ok();
    linux_env(
        std::env::var_os("XRDP_SESSION").is_some(),
        display.as_deref(),
    )
}

/// Whether this session is used from another computer (see the module
/// documentation); looked at again at most every [`LOOK_EVERY`].
#[cfg(target_os = "macos")]
pub fn session() -> Option<bool> {
    cached(mac::screen_shared)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cached(look: fn() -> Option<bool>) -> Option<bool> {
    static LAST: Mutex<Option<(Instant, Option<bool>)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, seen)) = *last
        && at.elapsed() < LOOK_EVERY
    {
        return seen;
    }
    let seen = look();
    *last = Some((Instant::now(), seen));
    seen
}

#[cfg(target_os = "linux")]
mod linux {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use zbus::connection::Builder;
    use zbus::{Error, OwnedObjectPath, OwnedVariant, Result};

    use crate::bus::{self, Connection};

    const LOGIN1: &str = "org.freedesktop.login1";
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    const SESSION: &str = "org.freedesktop.login1.Session";

    /// Longest wait for an answer of logind: a client that asks does nothing
    /// else meanwhile.
    const ANSWER_WAIT: Duration = Duration::from_secs(1);
    /// How long it is not asked after it did not answer.
    const ASK_AGAIN: Duration = Duration::from_secs(5);

    fn get(conn: &Connection, path: &str, interface: &str, name: &str) -> Result<OwnedVariant> {
        let reply = conn.call_method(
            Some(LOGIN1),
            path,
            Some(PROPERTIES),
            "Get",
            &(interface, name),
        )?;
        Ok(reply.body().deserialize()?)
    }

    /// logind's `Remote` of this process's session when that is a
    /// graphical one, else of the user's graphical session (a process
    /// started from an SSH login or as a user service); `None` without one.
    fn remote(conn: &Connection) -> Result<Option<bool>> {
        let auto = "/org/freedesktop/login1/session/auto";
        let graphical = match get(conn, auto, SESSION, "Type") {
            Ok(t) => {
                String::try_from(t).is_ok_and(|t| matches!(t.as_str(), "x11" | "wayland" | "mir"))
            }
            Err(e) if bus::answered(&e) => false,
            Err(e) => return Err(e),
        };
        let path = if graphical {
            auto.to_string()
        } else {
            let display = get(
                conn,
                "/org/freedesktop/login1/user/self",
                "org.freedesktop.login1.User",
                "Display",
            )?;
            let (_, path) = <(String, OwnedObjectPath)>::try_from(display).map_err(Error::from)?;
            if path.as_str() == "/" {
                return Ok(None);
            }
            path.as_str().to_string()
        };
        let remote = get(conn, &path, SESSION, "Remote")?;
        Ok(Some(bool::try_from(remote).map_err(Error::from)?))
    }

    /// What logind said last, and the connection it is asked over. That may
    /// end, as when the bus is started again: another is made then. The
    /// session is as it was for as long as logind does not answer.
    pub(super) struct Asked {
        conn: Option<Connection>,
        said: Option<bool>,
        not_before: Option<Instant>,
    }

    impl Asked {
        pub(super) const fn new() -> Asked {
            Asked {
                conn: None,
                said: None,
                not_before: None,
            }
        }

        pub(super) fn look(&mut self, open: impl Fn() -> Result<Connection>) -> Option<bool> {
            if self.not_before.is_some_and(|t| Instant::now() < t) {
                return self.said;
            }
            // Once more over a new connection where the one there was ended.
            let mut said = self.ask(&open);
            if said.as_ref().is_err_and(bus::ended) {
                said = self.ask(&open);
            }
            self.not_before = None;
            match said {
                Ok(said) => self.said = said,
                Err(e) if bus::answered(&e) => self.said = None,
                Err(_) => self.not_before = Some(Instant::now() + ASK_AGAIN),
            }
            self.said
        }

        fn ask(&mut self, open: &impl Fn() -> Result<Connection>) -> Result<Option<bool>> {
            let conn = match self.conn.take() {
                Some(c) => c,
                None => open()?,
            };
            let said = remote(&conn);
            if !said.as_ref().is_err_and(bus::ended) {
                self.conn = Some(conn);
            }
            said
        }
    }

    pub(super) fn logind_remote() -> Option<bool> {
        static ASKED: Mutex<Asked> = Mutex::new(Asked::new());
        let mut asked = ASKED.lock().unwrap_or_else(|e| e.into_inner());
        asked.look(|| Connection::open(Builder::system().method_timeout(ANSWER_WAIT)))
    }

    #[cfg(test)]
    mod tests {
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};

        use super::*;
        use crate::bus::{Messages, block_on};

        /// A bus of its own with a logind whose session is remote.
        struct Logind {
            daemon: Child,
            address: String,
            _service: Connection,
        }

        impl Logind {
            /// `None` where there is no `dbus-daemon`.
            fn start() -> Option<Logind> {
                let mut daemon = Command::new("dbus-daemon")
                    .args(["--session", "--nofork", "--print-address=1"])
                    .stdout(Stdio::piped())
                    .spawn()
                    .inspect_err(|e| eprintln!("no dbus-daemon here ({e}): not looked at"))
                    .ok()?;
                let mut address = String::new();
                BufReader::new(daemon.stdout.take().unwrap())
                    .read_line(&mut address)
                    .unwrap();
                let address = address.trim().to_owned();
                let service = Connection::open(Builder::address(address.as_str())).unwrap();
                block_on(service.inner().request_name(LOGIN1)).unwrap();
                let (calls, served) = (Messages::all(&service), service.clone());
                std::thread::spawn(move || {
                    for m in calls.flatten() {
                        let h = m.header();
                        if h.message_type() != zbus::message::Type::MethodCall {
                            continue;
                        }
                        let (_, name): (String, String) = m.body().deserialize().unwrap();
                        let value = match name.as_str() {
                            "Type" => zbus::Variant::from("wayland"),
                            _ => zbus::Variant::from(true),
                        };
                        let _ = block_on(served.inner().reply(&h, &value));
                    }
                });
                Some(Logind {
                    daemon,
                    address,
                    _service: service,
                })
            }

            fn open(&self) -> Result<Connection> {
                Connection::open(Builder::address(self.address.as_str()))
            }

            fn stop(&mut self) {
                let _ = self.daemon.kill();
                let _ = self.daemon.wait();
            }
        }

        impl Drop for Logind {
            fn drop(&mut self) {
                self.stop();
            }
        }

        #[test]
        fn a_remote_session_stays_one_when_the_connection_to_logind_ends() {
            let Some(mut first) = Logind::start() else {
                return;
            };
            let mut asked = Asked::new();
            assert_eq!(asked.look(|| first.open()), Some(true));
            first.stop();
            // Whether the end of the connection was seen yet or not.
            for _ in 0..3 {
                assert_eq!(asked.look(|| first.open()), Some(true));
                asked.not_before = None;
                std::thread::sleep(Duration::from_millis(100));
            }
            // Read over a new one, not only remembered.
            let Some(second) = Logind::start() else {
                return;
            };
            asked.said = None;
            assert_eq!(asked.look(|| second.open()), Some(true));
        }

        #[test]
        fn a_logind_that_is_not_there_is_not_asked_at_each_look() {
            let mut asked = Asked::new();
            let tries = std::cell::Cell::new(0);
            for _ in 0..10 {
                let said = asked.look(|| {
                    tries.set(tries.get() + 1);
                    Err(Error::InputOutput(std::sync::Arc::new(
                        std::io::ErrorKind::NotFound.into(),
                    )))
                });
                assert_eq!(said, None);
            }
            assert!(tries.get() <= 2, "{}", tries.get());
        }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{c_int, c_void};

    unsafe extern "C" {
        fn proc_listallpids(buffer: *mut c_void, buffersize: c_int) -> c_int;
        fn proc_name(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
        fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    }

    /// The process that serves a Screen Sharing or Remote Management
    /// viewer.
    const SERVER: &[u8] = b"screensharingd";
    /// Where macOS keeps it. Only the system can write there: a program of
    /// another user of this Mac that only has its name is not it.
    const FOLDER: &[u8] = b"/System/Library/";
    /// The most `proc_pidpath` gives (`PROC_PIDPATHINFO_MAXSIZE`).
    const PATH_MAX: usize = 4096;

    /// Whether `screensharingd` runs; `None` when the processes cannot be
    /// listed.
    pub(super) fn screen_shared() -> Option<bool> {
        // SAFETY: the buffer is as long as said; each name is read up to
        // the length returned.
        unsafe {
            let n = proc_listallpids(std::ptr::null_mut(), 0);
            if n <= 0 {
                return None;
            }
            let mut pids = vec![0 as c_int; n as usize + 64];
            let bytes = (pids.len() * size_of::<c_int>()) as c_int;
            let n = proc_listallpids(pids.as_mut_ptr().cast(), bytes);
            if n <= 0 {
                return None;
            }
            pids.truncate(n as usize);
            Some(pids.iter().any(|&pid| {
                let mut name = [0u8; 256];
                let len = proc_name(pid, name.as_mut_ptr().cast(), name.len() as u32);
                len > 0 && name.get(..len as usize) == Some(SERVER) && the_systems(pid)
            }))
        }
    }

    /// Whether the program of process `pid` is the system's; so too when its
    /// path is not told.
    fn the_systems(pid: c_int) -> bool {
        let mut path = [0u8; PATH_MAX];
        // SAFETY: the buffer is as long as said, and read up to the length
        // returned.
        let len = unsafe { proc_pidpath(pid, path.as_mut_ptr().cast(), PATH_MAX as u32) };
        len <= 0
            || path
                .get(..len as usize)
                .is_some_and(|p| p.starts_with(FOLDER))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// `launchd` (process 1, `/sbin/launchd`) is root's: its path is told
        /// to a user as well.
        #[test]
        fn a_program_outside_the_systems_folder_is_not_the_systems() {
            assert!(!the_systems(std::process::id() as c_int));
            assert!(!the_systems(1));
        }

        #[test]
        fn a_program_that_only_has_the_name_does_not_share_the_screen() {
            let dir = std::env::temp_dir().join(format!("floe-shared-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let named = dir.join("screensharingd");
            // A program of its own: one of the system's does not run copied.
            std::fs::copy(std::env::current_exe().unwrap(), &named).unwrap();
            let before = screen_shared();
            let mut child = std::process::Command::new(&named)
                .args(["remote::mac::tests::stays", "--exact", "--ignored"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            std::thread::sleep(std::time::Duration::from_secs(1));
            let running = child.try_wait().unwrap().is_none();
            let after = screen_shared();
            let _ = child.kill();
            let _ = child.wait();
            std::fs::remove_file(&named).unwrap();
            std::fs::remove_dir(&dir).unwrap();
            assert!(running);
            assert_eq!(after, before);
        }

        #[test]
        #[ignore = "run by a_program_that_only_has_the_name_does_not_share_the_screen"]
        fn stays() {
            std::thread::sleep(std::time::Duration::from_secs(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_windows_session_is_remote_by_its_metric_or_its_protocol() {
        const CONSOLE: u16 = 0;
        const RDP: u16 = 2;
        assert!(!windows(0, Some(CONSOLE)));
        assert!(!windows(0, None));
        assert!(windows(1, Some(CONSOLE)));
        assert!(windows(1, None));
        assert!(windows(0, Some(RDP)));
        assert!(windows(0, Some(1)));
    }

    #[test]
    fn an_x_display_on_another_host_is_remote() {
        assert!(!display_elsewhere(":0"));
        assert!(!display_elsewhere(":1.0"));
        assert!(!display_elsewhere("unix:0"));
        assert!(!display_elsewhere(
            "/private/tmp/com.apple.launchd.x/org.xquartz:0"
        ));
        assert!(!display_elsewhere(""));
        assert!(display_elsewhere("localhost:10.0"));
        assert!(display_elsewhere("desk:0"));
        assert!(display_elsewhere("192.0.2.2:0"));
        assert!(display_elsewhere("desk::0"));
    }

    #[test]
    fn xrdp_or_a_forwarded_display_makes_a_linux_session_remote() {
        assert!(!linux_env(false, None));
        assert!(!linux_env(false, Some(":0")));
        assert!(linux_env(true, Some(":10")));
        assert!(linux_env(true, None));
        assert!(linux_env(false, Some("localhost:10.0")));
    }
}
