//! Whether the server's session is locked, not the one at the console, or
//! used from another computer: then the server's mouse and keyboard work no
//! client.
//!
//! The mouse and keyboard of a locked Windows server still reach the
//! capture (measured: the lock screen, LockApp, is on the user's own
//! desktop), so someone at the locked server could work a client. Someone
//! connected to the server by remote desktop (measured: RDP to a Windows
//! server) moves the cursor over to a client as well, and would work it
//! from afar. While [`LOCKED`] is set the engine brings the cursor back to
//! the server at the next event and does not let it go over
//! (`Engine::check_lock`).
//!
//! - Windows: the capture thread follows the session's notifications, and
//!   a thread of its own looks at its state each second and tells the
//!   capture thread only when the cursor has to come back (`win.rs`,
//!   [`windows_held`], [`bring_back`]).
//! - Linux: logind's `LockedHint` and `Active` of the server's session,
//!   which GNOME and KDE set while their lock screen is up, looked at every
//!   [`LOOK_EVERY`].
//! - macOS: `CGSSessionScreenIsLocked` and `kCGSSessionOnConsoleKey` of the
//!   session's dictionary, likewise.
//!
//! Each also asks whether the session is remote ([`proto::remote`]).
//!
//! A client's own lock screen is the client's business: nothing here.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Duration;

/// Set while the server's session is locked, not at the console, or remote.
pub(crate) static LOCKED: AtomicBool = AtomicBool::new(false);

/// Why the cursor is held on the server, as [`Hold`].
static HOLD: AtomicU8 = AtomicU8::new(Hold::Free as u8);

/// How often Linux and macOS look at the session.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const LOOK_EVERY: Duration = Duration::from_millis(500);

/// Why the cursor stays on the server, if it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Hold {
    Free = 0,
    /// Locked or not at the console.
    Locked = 1,
    /// Used from another computer.
    Remote = 2,
}

/// What holds the cursor: a lock first, which says more, then a session
/// known to be remote. Remote not known is taken as not remote.
pub(crate) fn hold(locked: bool, remote: Option<bool>) -> Hold {
    if locked {
        Hold::Locked
    } else if remote == Some(true) {
        Hold::Remote
    } else {
        Hold::Free
    }
}

/// Whether the session was last seen locked or not at the console: kept
/// when the lock cannot be read.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) fn was_locked() -> bool {
    HOLD.load(Ordering::Relaxed) == Hold::Locked as u8
}

/// Whether the cursor is held because the session is remote.
pub(crate) fn remote() -> bool {
    HOLD.load(Ordering::Relaxed) == Hold::Remote as u8
}

/// Sets [`LOCKED`] for `hold`; logs when the reason changed, and returns
/// true when [`LOCKED`] did.
pub(crate) fn set(hold: Hold) -> bool {
    let before = HOLD.swap(hold as u8, Ordering::Relaxed);
    if before != hold as u8 {
        match hold {
            Hold::Locked => {
                log!("the session is locked or not at the console: the cursor stays on the server")
            }
            Hold::Remote => log!(
                "the session is a remote session (remote desktop, or a display forwarded \
                 from another computer): the cursor stays on the server"
            ),
            Hold::Free if before == Hold::Remote as u8 => {
                log!("the remote session ended: the cursor goes over again")
            }
            Hold::Free => {
                log!("the session is unlocked and at the console: the cursor goes over again")
            }
        }
    }
    let held = hold != Hold::Free;
    LOCKED.swap(held, Ordering::Relaxed) != held
}

/// Whether the cursor has to be brought back now that [`set`] took `hold`
/// and said `changed`: only when [`LOCKED`] just turned on. A session that
/// stays held, or turns free, needs nothing done at once.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn bring_back(changed: bool, hold: Hold) -> bool {
    changed && hold != Hold::Free
}

/// Whether a Windows session with this `SessionState` (`WTS_CONNECTSTATE_CLASS`)
/// and `SessionFlags` (of `WTSINFOEX_LEVEL1_W`) keeps the cursor on the
/// server: locked (`WTS_SESSIONSTATE_LOCK`, 0), or not the active one
/// (`WTSActive`, 0), as when the console went over to another user.
/// `WTS_SESSIONSTATE_UNKNOWN` is taken as unlocked.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_held(state: i32, flags: i32) -> bool {
    const WTS_ACTIVE: i32 = 0;
    const WTS_SESSIONSTATE_LOCK: i32 = 0;
    state != WTS_ACTIVE || flags == WTS_SESSIONSTATE_LOCK
}

/// Starts following the session where a thread does it (Linux, macOS),
/// once per process. Tests do not start it.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn watch() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let started = std::thread::Builder::new()
                .name("session-lock".into())
                .spawn(follow);
            if let Err(e) = started {
                log!("cannot follow the session's lock: {e}");
            }
        });
    }
}

#[cfg(target_os = "linux")]
fn follow() {
    use zbus::blocking::Connection;
    use zbus::zvariant::{OwnedObjectPath, OwnedValue};

    const LOGIN1: &str = "org.freedesktop.login1";
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    const SESSION: &str = "org.freedesktop.login1.Session";

    let conn = match Connection::system() {
        Ok(c) => c,
        Err(e) => {
            log!("cannot reach logind ({e}): a locked session does not keep the cursor here");
            return;
        }
    };
    let get = |path: &str, interface: &str, name: &str| -> Result<OwnedValue, String> {
        let reply = conn
            .call_method(
                Some(LOGIN1),
                path,
                Some(PROPERTIES),
                "Get",
                &(interface, name),
            )
            .map_err(|e| e.to_string())?;
        reply.body().deserialize().map_err(|e| e.to_string())
    };
    // This process's session, else the user's graphical one (a server
    // started outside the session, as a user service).
    let session = || -> Result<String, String> {
        let auto = "/org/freedesktop/login1/session/auto";
        if get(auto, SESSION, "Active").is_ok() {
            return Ok(auto.into());
        }
        let display = get(
            "/org/freedesktop/login1/user/self",
            "org.freedesktop.login1.User",
            "Display",
        )?;
        let (_, path) =
            <(String, OwnedObjectPath)>::try_from(display).map_err(|e| e.to_string())?;
        if path.as_str() == "/" {
            return Err("the user has no graphical session".into());
        }
        Ok(path.as_str().to_string())
    };
    let flag = |path: &str, name: &str| -> Result<bool, String> {
        bool::try_from(get(path, SESSION, name)?).map_err(|e| e.to_string())
    };
    let mut path: Option<String> = None;
    let mut failing = false;
    loop {
        let state = match &path {
            Some(p) => Ok(p.clone()),
            None => session(),
        }
        .and_then(|p| {
            let held = flag(&p, "LockedHint")? || !flag(&p, "Active")?;
            Ok((p, held))
        });
        match state {
            Ok((p, held)) => {
                path = Some(p);
                failing = false;
                set(hold(held, proto::remote::session()));
            }
            Err(e) => {
                if !failing {
                    log!("cannot read the session's lock from logind: {e}");
                }
                failing = true;
                path = None;
                set(hold(false, proto::remote::session()));
            }
        }
        std::thread::sleep(LOOK_EVERY);
    }
}

#[cfg(target_os = "macos")]
fn follow() {
    loop {
        let locked = mac::held().unwrap_or_else(was_locked);
        set(hold(locked, proto::remote::session()));
        std::thread::sleep(LOOK_EVERY);
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{c_char, c_void};

    type CFTypeRef = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> CFTypeRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
        fn CFStringCreateWithCString(
            alloc: CFTypeRef,
            s: *const c_char,
            encoding: u32,
        ) -> CFTypeRef;
        fn CFGetTypeID(cf: CFTypeRef) -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(b: CFTypeRef) -> u8;
        fn CFRelease(cf: CFTypeRef);
    }

    const UTF8: u32 = 0x0800_0100;

    /// The boolean `key` of `dict`, if it has one.
    fn flag(dict: CFTypeRef, key: &std::ffi::CStr) -> Option<bool> {
        // SAFETY: `dict` is a live dictionary; the key string is released
        // here and the value is not kept.
        unsafe {
            let k = CFStringCreateWithCString(std::ptr::null(), key.as_ptr(), UTF8);
            if k.is_null() {
                return None;
            }
            let v = CFDictionaryGetValue(dict, k);
            CFRelease(k);
            (!v.is_null() && CFGetTypeID(v) == CFBooleanGetTypeID())
                .then(|| CFBooleanGetValue(v) != 0)
        }
    }

    /// Whether the screen is locked or the session is not at the console;
    /// `None` without a window server session.
    pub(super) fn held() -> Option<bool> {
        // SAFETY: the copy is released once read.
        unsafe {
            let dict = CGSessionCopyCurrentDictionary();
            if dict.is_null() {
                return None;
            }
            let locked = flag(dict, c"CGSSessionScreenIsLocked").unwrap_or(false);
            let on_console = flag(dict, c"kCGSSessionOnConsoleKey").unwrap_or(true);
            CFRelease(dict);
            Some(locked || !on_console)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_windows_session_holds_the_cursor_while_locked_or_not_active() {
        const ACTIVE: i32 = 0;
        const DISCONNECTED: i32 = 4;
        const LOCK: i32 = 0;
        const UNLOCK: i32 = 1;
        const UNKNOWN: i32 = -1;
        assert!(!windows_held(ACTIVE, UNLOCK));
        assert!(windows_held(ACTIVE, LOCK));
        assert!(windows_held(DISCONNECTED, UNLOCK));
        assert!(windows_held(DISCONNECTED, LOCK));
        assert!(!windows_held(ACTIVE, UNKNOWN));
    }

    #[test]
    fn a_remote_session_holds_the_cursor_and_a_lock_says_more() {
        assert_eq!(hold(false, None), Hold::Free);
        assert_eq!(hold(false, Some(false)), Hold::Free);
        assert_eq!(hold(false, Some(true)), Hold::Remote);
        assert_eq!(hold(true, Some(true)), Hold::Locked);
        assert_eq!(hold(true, None), Hold::Locked);
        assert_eq!(hold(true, Some(false)), Hold::Locked);
    }

    #[test]
    fn the_cursor_is_brought_back_only_when_the_hold_just_came_on() {
        assert!(bring_back(true, Hold::Locked));
        assert!(bring_back(true, Hold::Remote));
        assert!(!bring_back(true, Hold::Free));
        assert!(!bring_back(false, Hold::Locked));
        assert!(!bring_back(false, Hold::Remote));
        assert!(!bring_back(false, Hold::Free));
    }
}
