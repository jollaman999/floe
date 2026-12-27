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
    use std::sync::OnceLock;

    use zbus::{OwnedObjectPath, OwnedVariant};

    use crate::bus::Connection;

    const LOGIN1: &str = "org.freedesktop.login1";
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    const SESSION: &str = "org.freedesktop.login1.Session";

    fn conn() -> Option<&'static Connection> {
        static CONN: OnceLock<Option<Connection>> = OnceLock::new();
        CONN.get_or_init(|| Connection::system().ok()).as_ref()
    }

    fn get(conn: &Connection, path: &str, interface: &str, name: &str) -> Option<OwnedVariant> {
        let reply = conn
            .call_method(
                Some(LOGIN1),
                path,
                Some(PROPERTIES),
                "Get",
                &(interface, name),
            )
            .ok()?;
        reply.body().deserialize().ok()
    }

    /// logind's `Remote` of this process's session when that is a
    /// graphical one, else of the user's graphical session (a process
    /// started from an SSH login or as a user service).
    pub(super) fn logind_remote() -> Option<bool> {
        let conn = conn()?;
        let auto = "/org/freedesktop/login1/session/auto";
        let graphical = get(conn, auto, SESSION, "Type")
            .and_then(|t| String::try_from(t).ok())
            .is_some_and(|t| matches!(t.as_str(), "x11" | "wayland" | "mir"));
        let path = if graphical {
            auto.to_string()
        } else {
            let display = get(
                conn,
                "/org/freedesktop/login1/user/self",
                "org.freedesktop.login1.User",
                "Display",
            )?;
            let (_, path) = <(String, OwnedObjectPath)>::try_from(display).ok()?;
            if path.as_str() == "/" {
                return None;
            }
            path.as_str().to_string()
        };
        bool::try_from(get(conn, &path, SESSION, "Remote")?).ok()
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{c_int, c_void};

    unsafe extern "C" {
        fn proc_listallpids(buffer: *mut c_void, buffersize: c_int) -> c_int;
        fn proc_name(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    }

    /// The process that serves a Screen Sharing or Remote Management
    /// viewer.
    const SERVER: &[u8] = b"screensharingd";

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
                len > 0 && name.get(..len as usize) == Some(SERVER)
            }))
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
        assert!(display_elsewhere("10.0.0.2:0"));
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
