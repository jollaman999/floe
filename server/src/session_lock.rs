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
//! - Windows: a thread of its own looks at the session's state each second
//!   and at each notification the capture thread gets of it, and tells the
//!   capture thread only when the cursor has to come back (`win.rs`,
//!   [`look_when_woken`], [`windows_held`], [`bring_back`]). A notification
//!   of a lock holds the cursor at once, before any look ([`Followed`]).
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
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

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
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn was_locked() -> bool {
    HOLD.load(Ordering::Relaxed) == Hold::Locked as u8
}

/// Whether the cursor is held because the session is remote.
pub(crate) fn remote() -> bool {
    HOLD.load(Ordering::Relaxed) == Hold::Remote as u8
}

/// Sets [`LOCKED`] for `hold`; logs when the reason changed.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn set(hold: Hold) {
    let (before, _) = store(hold);
    log_change(before, hold);
}

/// Sets [`HOLD`] and [`LOCKED`] for `hold`. Returns the [`HOLD`] before, and
/// whether [`LOCKED`] changed. Logs nothing: writing a line may wait for as
/// long as nobody reads the log, and the cursor must be held by then.
fn store(hold: Hold) -> (u8, bool) {
    let held = hold != Hold::Free;
    let changed = LOCKED.swap(held, Ordering::Relaxed) != held;
    (HOLD.swap(hold as u8, Ordering::Relaxed), changed)
}

/// Logs `hold` if it is not what was held `before`.
fn log_change(before: u8, hold: Hold) {
    if before == hold as u8 {
        return;
    }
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

/// How long after a notification a look that says otherwise is not
/// believed: Windows may tell of a lock before its session's state has it.
const SETTLE: Duration = Duration::from_secs(2);

/// What is known of a Windows session from its notifications, which the
/// capture thread gets, and from the looks at it, which take their time on
/// another thread.
#[derive(Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
struct Followed {
    hold: Hold,
    /// The last lock (true) or unlock told of and when, until Windows
    /// answers a look begun after it: after a lock, [`SETTLE`] later.
    told: Option<(bool, Instant)>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Followed {
    const fn new() -> Followed {
        Followed {
            hold: Hold::Free,
            told: None,
        }
    }

    /// A notification told of a lock or an unlock. A lock holds the cursor
    /// at once; an unlock waits for the look that follows it.
    fn notice(&mut self, lock: bool, now: Instant) {
        self.told = Some((lock, now));
        if lock {
            self.hold = Hold::Locked;
        }
    }

    /// A look begun at `begun` found the session locked or not (`None`:
    /// Windows did not tell), and `remote`. It goes by when it began: one
    /// that took long, or was under way at a lock, may tell of before.
    fn looked(&mut self, locked: Option<bool>, remote: bool, begun: Instant) {
        let locked = match (locked, self.told) {
            // Windows does not tell: as last told, else as it was.
            (None, Some((told, _))) => told,
            (None, None) => self.hold == Hold::Locked,
            (Some(false), Some((true, at))) if begun.duration_since(at) < SETTLE => true,
            (Some(locked), Some((told, at))) => {
                // After a lock not sooner even when it agrees: it may tell of
                // an earlier lock, and the next look of the unlock after
                // that. After an unlock the answer stands, also when the next
                // look fails: the session may be locked again or not active.
                if begun >= at + if told { SETTLE } else { Duration::ZERO } {
                    self.told = None;
                }
                locked
            }
            (Some(locked), None) => locked,
        };
        self.hold = hold(locked, Some(remote));
    }
}

/// Held only for as long as [`Followed`] and [`store`] take: the capture
/// thread takes it, with the hooks waiting.
static FOLLOWED: Mutex<Followed> = Mutex::new(Followed::new());

/// Changes [`FOLLOWED`] with `f` and sets [`LOCKED`] for it. Returns true
/// when the cursor has to be brought back.
#[cfg_attr(not(windows), allow(dead_code))]
fn follow_with(f: impl FnOnce(&mut Followed)) -> bool {
    let (before, changed, hold) = {
        let mut followed = crate::lock(&FOLLOWED);
        f(&mut followed);
        let (before, changed) = store(followed.hold);
        (before, changed, followed.hold)
    };
    log_change(before, hold);
    bring_back(changed, hold)
}

/// See [`Followed::notice`]. Returns true when the cursor has to be brought
/// back.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn notice(lock: bool) -> bool {
    follow_with(|f| f.notice(lock, Instant::now()))
}

/// Looks with `ask`, which tells whether the session is locked, if it can,
/// and whether it is remote (see [`Followed::looked`]). Returns true when
/// the cursor has to be brought back.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn look(ask: impl FnOnce() -> (Option<bool>, bool)) -> bool {
    let begun = Instant::now();
    let (locked, remote) = ask();
    follow_with(|f| f.looked(locked, remote, begun))
}

/// Whether the cursor has to be brought back now that [`store`] took
/// `hold` and said `changed`: only when [`LOCKED`] just turned on. A session that
/// stays held, or turns free, needs nothing done at once.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn bring_back(changed: bool, hold: Hold) -> bool {
    changed && hold != Hold::Free
}

/// Calls `look` each time `wake` gets something, at once, and when `every`
/// went by without, until the sender is dropped. What comes during a look
/// leads to one more after it: a look may have asked just before the change.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn look_when_woken(wake: &mpsc::Receiver<()>, every: Duration, mut look: impl FnMut()) {
    loop {
        if let Err(mpsc::RecvTimeoutError::Disconnected) = wake.recv_timeout(every) {
            return;
        }
        // One look does for all that came by now.
        loop {
            match wake.try_recv() {
                Ok(()) => {}
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        look();
    }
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
                .spawn(|| logging_apart(follow));
            if let Err(e) = started {
                log!("cannot follow the session's lock: {e}");
            }
        });
    }
}

/// Runs `follow`, whose lines are logged by a thread of their own: it would
/// not see the next lock while its line waits to be written.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn logging_apart(follow: impl FnOnce()) {
    let (tx, rx) = mpsc::channel::<String>();
    let logger = std::thread::Builder::new()
        .name("session-log".into())
        .spawn(move || {
            for line in rx {
                log!("{line}");
            }
        });
    if logger.is_ok() {
        crate::log_through(Some(tx));
    }
    follow();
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

    const LONG: Duration = Duration::from_secs(3600);

    #[test]
    fn a_change_told_of_during_a_look_is_looked_at_after_it() {
        let (wake, woken) = mpsc::channel();
        let mut wake = Some(wake);
        wake.as_ref().unwrap().send(()).unwrap();
        // Unlocked, then locked while the first look is still at it.
        let mut locked = false;
        let mut seen = Vec::new();
        look_when_woken(&woken, LONG, || {
            seen.push(locked);
            if seen.len() == 1 {
                locked = true;
                let w = wake.as_ref().unwrap();
                w.send(()).unwrap();
                w.send(()).unwrap();
            } else {
                wake = None;
            }
        });
        assert_eq!(seen, [false, true], "one look for both");
    }

    #[test]
    fn the_session_is_looked_at_without_being_told_too() {
        let (wake, woken) = mpsc::channel::<()>();
        let mut wake = Some(wake);
        let mut looks = 0;
        look_when_woken(&woken, Duration::from_millis(1), || {
            looks += 1;
            if looks == 3 {
                wake = None;
            }
        });
        assert_eq!(looks, 3);
    }

    #[test]
    fn no_look_holds_up_the_end() {
        let (wake, woken) = mpsc::channel();
        wake.send(()).unwrap();
        drop(wake);
        look_when_woken(&woken, LONG, || panic!("looked after the end"));
    }

    /// Run by the tests below in a process of its own, for its log and
    /// [`LOCKED`]. Exits with 10 if what was set was also logged, 13 if the
    /// log did not block, and else 11 if the cursor is held, 12 if not.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn blocked_log_child() {
        use std::io::Write;
        let Some(case) = std::env::var_os("FLOE_BLOCKED_LOG") else {
            return;
        };
        let again = case == "again";
        if again {
            set(Hold::Locked);
        }
        let (written, unblocked) = mpsc::channel();
        std::thread::spawn(move || {
            // More than a pipe takes; nobody reads it.
            let _ = std::io::stderr().write_all(&[b'x'; 4 << 20]);
            let _ = written.send(());
        });
        std::thread::sleep(Duration::from_millis(300));
        let (done, wait) = mpsc::channel();
        std::thread::spawn(move || {
            if again {
                logging_apart(|| {
                    set(Hold::Free);
                    set(Hold::Locked);
                });
            } else {
                set(Hold::Locked);
            }
            let _ = done.send(());
        });
        let logged = wait.recv_timeout(Duration::from_secs(2)).is_ok();
        let blocked = unblocked.try_recv().is_err();
        let locked = LOCKED.load(Ordering::Relaxed);
        std::process::exit(match (blocked, logged, locked) {
            (false, ..) => 13,
            (true, true, true) => 10,
            (true, false, true) => 11,
            (true, _, false) => 12,
        });
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn with_a_blocked_log(case: &str) -> Option<i32> {
        use std::process::{Command, Stdio};
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "session_lock::tests::blocked_log_child",
                "--nocapture",
            ])
            .env("FLOE_BLOCKED_LOG", case)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // `wait` closes only stdin: the pipe stays open, and unread.
        child.wait().unwrap().code()
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn a_log_nobody_reads_does_not_put_off_the_hold() {
        assert_eq!(with_a_blocked_log("once"), Some(11));
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn a_log_nobody_reads_does_not_hide_the_next_lock() {
        assert_eq!(with_a_blocked_log("again"), Some(10));
    }

    #[test]
    fn an_answer_after_the_unlock_stands_when_the_next_look_fails() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut f = Followed::new();
        f.notice(true, t);
        f.notice(false, t + ms(100));
        // Unlocked, but not the active session any more.
        f.looked(Some(true), false, t + ms(200));
        assert_eq!(f.hold, Hold::Locked);
        f.looked(None, false, t + ms(300));
        assert_eq!(f.hold, Hold::Locked);
        f.looked(Some(false), false, t + ms(400));
        assert_eq!(f.hold, Hold::Free);
        // An answer from before the unlock does not.
        f.notice(true, t + ms(500));
        f.notice(false, t + ms(700));
        f.looked(Some(true), false, t + ms(600));
        f.looked(None, false, t + ms(800));
        assert_eq!(f.hold, Hold::Free);
    }

    #[test]
    fn a_lock_told_of_holds_at_once_and_an_unlock_only_once_looked_at() {
        let t = Instant::now();
        let mut f = Followed::new();
        f.notice(true, t);
        assert_eq!(f.hold, Hold::Locked);
        f.notice(false, t);
        assert_eq!(f.hold, Hold::Locked);
        f.looked(Some(false), false, t);
        assert_eq!(f.hold, Hold::Free);
    }

    #[test]
    fn a_look_from_before_the_lock_does_not_free_it() {
        let t = Instant::now();
        let mut f = Followed::new();
        let begun = t - Duration::from_millis(1);
        f.notice(true, t);
        f.looked(Some(false), false, begun);
        assert_eq!(f.hold, Hold::Locked);
        // Nor one that Windows answers with the state before the lock.
        f.looked(Some(false), false, t + SETTLE / 2);
        assert_eq!(f.hold, Hold::Locked);
        // An unlock never told of is seen all the same.
        f.looked(Some(false), false, t + SETTLE);
        assert_eq!(f.hold, Hold::Free);
    }

    #[test]
    fn a_session_windows_does_not_tell_of_goes_by_its_notifications() {
        let t = Instant::now();
        let mut f = Followed::new();
        for lock in [true, false, true, false] {
            f.notice(lock, t);
            f.looked(None, false, t + SETTLE * 9);
            assert_eq!(f.hold == Hold::Locked, lock);
        }
        // Never told of anything: as it was.
        let mut f = Followed::new();
        f.looked(Some(true), false, t);
        f.looked(None, false, t);
        assert_eq!(f.hold, Hold::Locked);
    }

    /// Locks, disconnects, notifications and looks in random order, with
    /// looks that take long, fail, or are answered with the state of up to a
    /// second ago.
    #[test]
    fn no_order_of_notifications_and_looks_leaves_the_wrong_hold() {
        const LAG: u64 = 1000;
        for seed in 1..=3000u64 {
            let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut rnd = move |n: u64| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 16) % n
            };
            let start = Instant::now();
            let at = |ms: u64| start + Duration::from_millis(ms);
            let mut f = Followed::new();
            let mut ms = LAG;
            // Locked and away (disconnected, which no lock or unlock tells
            // of) since when, and the notifications not taken yet.
            let mut truth = vec![(0, false, false)];
            let mut queue = std::collections::VecDeque::new();
            let mut look: Option<(Option<bool>, u64)> = None;
            // The last notification taken, and what Windows answered to a
            // look begun after it.
            let mut told: Option<(bool, u64)> = None;
            let mut answer: Option<bool> = None;
            let after = |told: Option<(bool, u64)>, begun| told.is_none_or(|t| begun >= t.1);
            for _ in 0..60 {
                ms += rnd(700);
                let (_, locked, away) = *truth.last().unwrap();
                match rnd(5) {
                    0 => {
                        truth.push((ms, !locked, away));
                        queue.push_back(!locked);
                    }
                    1 => {
                        if let Some(lock) = queue.pop_front() {
                            f.notice(lock, at(ms));
                            told = Some((lock, ms));
                            answer = None;
                        }
                    }
                    2 if look.is_none() => {
                        let then = ms - rnd(LAG);
                        let seen = truth.iter().rev().find(|t| t.0 <= then).unwrap();
                        look = Some(((rnd(3) != 0).then_some(seen.1 || seen.2), ms));
                    }
                    3 if rnd(3) == 0 => truth.push((ms, locked, !away)),
                    _ => {
                        if let Some((seen, begun)) = look.take() {
                            f.looked(seen, false, at(begun));
                            if seen.is_some() && after(told, begun) {
                                answer = seen;
                            }
                        }
                    }
                }
                let held = f.hold == Hold::Locked;
                // Locked, told of, and nothing later on its way.
                if truth.last().unwrap().1 && told.is_some_and(|t| t.0) && queue.is_empty() {
                    assert!(held, "seed {seed} at {ms} ms: locked");
                }
                if answer == Some(true) {
                    assert!(held, "seed {seed} at {ms} ms: answered so");
                }
            }
            for lock in queue {
                f.notice(lock, at(ms));
                told = Some((lock, ms));
                answer = None;
            }
            if let Some((seen, begun)) = look {
                f.looked(seen, false, at(begun));
                if seen.is_some() && after(told, begun) {
                    answer = seen;
                }
            }
            // The look after the last notification, answered or not, and one
            // each second.
            let (_, locked, away) = *truth.last().unwrap();
            let mut settled = false;
            for i in 1..=4 {
                let seen = (rnd(3) != 0).then_some(locked || away);
                f.looked(seen, false, at(ms + LAG * i));
                settled |= seen.is_some() && LAG * i >= SETTLE.as_millis() as u64;
                answer = seen.or(answer);
            }
            let held = f.hold == Hold::Locked;
            if settled {
                assert_eq!(held, locked || away, "seed {seed} at the end");
            } else if let (Some((lock, _)), None) = (told, answer) {
                assert_eq!(held, lock, "seed {seed} at the end, as told");
            }
        }
    }
}
