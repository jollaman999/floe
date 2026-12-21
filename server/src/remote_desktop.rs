//! One RemoteDesktop portal session with the keyboard and the pointer
//! (GNOME, KDE Plasma), for what the server puts in on its own desktop:
//! Escape to end KWin's drag of files that crossed to a client
//! (`drag_escape`), and the button press that starts a drag of files that
//! came over from a client (`sink`, see `dnd::sink_wayland`).
//!
//! It is opened once, on a thread of its own, right after the input
//! capture's session ([`open`]), so its dialog comes next to the input
//! capture's: opening it at the first drag would put the dialog up while
//! the cursor is on a client. `persist_mode` 2, with the restore token kept
//! in `remote-desktop-token`: the desktop asks once. Refused or
//! unavailable: logged once, and drags go on as before (no Escape after a
//! drag to a client, no drop of a client's files here).
//!
//! The keys and buttons go in through `NotifyKeyboardKeycode` and
//! `NotifyPointerButton`, in the order asked for.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use proto::{BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT};
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type;
use zbus::zvariant::{OwnedObjectPath, Value};
use zbus::{MatchRule, Message};

use crate::portal::{
    self, CALL_WAIT, DIALOG_WAIT, Dict, PERSIST_UNTIL_REVOKED, PORTAL, PORTAL_PATH, REQUEST,
};

const REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
const SESSION: &str = "org.freedesktop.portal.Session";
const DEVICE_KEYBOARD: u32 = 1;
const DEVICE_POINTER: u32 = 2;
/// The evdev code of Escape (`KEY_ESC`).
const KEY_ESC: i32 = 1;
/// An Escape asked for longer ago than this is dropped: the drag it was
/// for may be gone, and the key would reach the focused program.
const STALE: Duration = Duration::from_millis(500);
const TOKEN_FILE: &str = "remote-desktop-token";

/// What the session thread is asked to put in.
enum Req {
    /// Escape, asked for at that time.
    Escape(Instant),
    /// A mouse button, by evdev code.
    Button { code: u32, down: bool },
}

/// The thread that holds the session, once started.
static WORKER: OnceLock<Sender<Req>> = OnceLock::new();
/// What the session can put in so far (see [`Grant`]).
static GRANTED: AtomicU8 = AtomicU8::new(OPENING);
/// Told when [`GRANTED`] changes (see [`on_answer`]).
static ANSWERED: Mutex<Option<Box<dyn Fn() + Send>>> = Mutex::new(None);

const OPENING: u8 = 0;
const OFF: u8 = 1;
/// Added to `OFF`: the bits of what was granted.
const KEYBOARD: u8 = 2;
const POINTER: u8 = 4;

/// Whether the session can put in a kind of input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Grant {
    /// Not opened, or its dialog is still up.
    Pending,
    Yes,
    /// Refused, not granted, or the session failed.
    No,
}

/// Opens the session the first time in this process, which may show the
/// desktop's dialog. Returns at once.
pub(crate) fn open() {
    WORKER.get_or_init(spawn);
}

/// Calls `f` whenever what the session can put in changes: the dialog was
/// answered, or the session failed. In place of what was given before.
pub(crate) fn on_answer(f: Box<dyn Fn() + Send>) {
    *ANSWERED.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
}

/// Sets [`GRANTED`] and tells [`on_answer`]'s.
fn set_granted(g: u8) {
    GRANTED.store(g, Ordering::Release);
    if let Some(f) = &*ANSWERED.lock().unwrap_or_else(|e| e.into_inner()) {
        f();
    }
}

/// Whether Escape can be put in.
pub(crate) fn keyboard() -> Grant {
    grant(GRANTED.load(Ordering::Acquire), KEYBOARD)
}

/// Whether mouse buttons can be put in.
pub(crate) fn pointer() -> Grant {
    grant(GRANTED.load(Ordering::Acquire), POINTER)
}

fn grant(state: u8, what: u8) -> Grant {
    match state {
        OPENING => Grant::Pending,
        s if s & what != 0 => Grant::Yes,
        _ => Grant::No,
    }
}

/// Presses and lets go of Escape, unless more than [`STALE`] passed since
/// `at` by the time it goes. Does nothing without the keyboard.
pub(crate) fn escape(at: Instant) {
    if let Some(tx) = WORKER.get() {
        let _ = tx.send(Req::Escape(at));
    }
}

/// Puts mouse `button` (`proto::BUTTON_*`) in down or up; an error without
/// the pointer.
pub(crate) fn button(button: u8, down: bool) -> Result<(), String> {
    let code = evdev_button(button).ok_or_else(|| format!("no evdev code for button {button}"))?;
    match (pointer(), WORKER.get()) {
        (Grant::Yes, Some(tx)) => tx
            .send(Req::Button { code, down })
            .map_err(|_| "the remote desktop session ended".to_string()),
        (Grant::Pending, _) => Err("the remote desktop session is not open yet".into()),
        _ => Err("no remote desktop session with the pointer".into()),
    }
}

/// `proto::BUTTON_*` to its evdev code.
fn evdev_button(button: u8) -> Option<u32> {
    Some(match button {
        BUTTON_LEFT => 0x110,
        BUTTON_RIGHT => 0x111,
        BUTTON_MIDDLE => 0x112,
        BUTTON_BACK => 0x113,
        BUTTON_FORWARD => 0x114,
        _ => return None,
    })
}

/// Whether an Escape asked for `age` ago is still to be sent.
fn fresh(age: Duration) -> bool {
    age <= STALE
}

/// [`GRANTED`] for the `devices` a session was granted.
fn granted(devices: u32) -> u8 {
    let mut g = OFF;
    if devices & DEVICE_KEYBOARD != 0 {
        g |= KEYBOARD;
    }
    if devices & DEVICE_POINTER != 0 {
        g |= POINTER;
    }
    g
}

fn spawn() -> Sender<Req> {
    let (tx, rx) = mpsc::channel();
    if let Err(e) = thread::Builder::new()
        .name("remote-desktop".into())
        .spawn(move || work(&rx))
    {
        log!("no remote desktop session: {e}");
        set_granted(OFF);
    }
    tx
}

fn work(asked: &Receiver<Req>) {
    let (session, devices) = match Session::open(portal::state_file(TOKEN_FILE).as_deref()) {
        Ok(s) => s,
        Err(e) => {
            set_granted(OFF);
            log!(
                "no remote desktop session ({e}): a drag of files from a client is not dropped \
                 here, and a drag that crossed to a client is not ended with Escape here"
            );
            return;
        }
    };
    let g = granted(devices);
    set_granted(g);
    log!(
        "remote desktop session open (keyboard {}, pointer {})",
        g & KEYBOARD != 0,
        g & POINTER != 0
    );
    if g & POINTER == 0 {
        log!("file drag: no pointer granted: a drag of files from a client is not dropped here");
    }
    while let Ok(req) = asked.recv() {
        let sent = match req {
            Req::Escape(at) => {
                if g & KEYBOARD == 0 || !fresh(at.elapsed()) {
                    continue;
                }
                session
                    .escape()
                    .map(|()| log!("file drag: Escape pressed to end the drag on the server"))
            }
            Req::Button { code, down } => session.button(code, down),
        };
        if let Err(e) = sent {
            set_granted(OFF);
            log!("remote desktop session: {e}: nothing more is put in through it");
            return;
        }
    }
}

/// A RemoteDesktop session. Dropping it closes it.
struct Session {
    conn: Connection,
    path: OwnedObjectPath,
}

impl Session {
    /// Opens it with the keyboard and the pointer; returns it with the
    /// devices granted.
    fn open(token_file: Option<&Path>) -> Result<(Session, u32), String> {
        let conn = Connection::session().map_err(|e| format!("session bus: {e}"))?;
        let responses = responses(&conn)?;
        let token = |n: u32| format!("floe_remote_{}_{n}", std::process::id());

        let options: HashMap<&str, Value> = HashMap::from([
            ("handle_token", token(1).into()),
            ("session_handle_token", token(2).into()),
        ]);
        let reply = conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            "CreateSession",
            &(options,),
        );
        let results = finish(&conn, &responses, "CreateSession", reply, CALL_WAIT)?;
        let path = portal::dict_str(&results, "session_handle")
            .ok_or_else(|| "CreateSession: no session_handle".to_string())
            .and_then(|p| {
                OwnedObjectPath::try_from(p).map_err(|e| format!("session handle: {e}"))
            })?;
        let session = Session { conn, path };

        let restore = token_file.and_then(portal::load_token);
        let mut options: HashMap<&str, Value> = HashMap::from([
            ("handle_token", token(3).into()),
            ("types", (DEVICE_KEYBOARD | DEVICE_POINTER).into()),
            ("persist_mode", PERSIST_UNTIL_REVOKED.into()),
        ]);
        if let Some(t) = &restore {
            options.insert("restore_token", t.as_str().into());
        }
        let reply = session.conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            "SelectDevices",
            &(&session.path, options),
        );
        finish(&session.conn, &responses, "SelectDevices", reply, CALL_WAIT)?;

        log!(
            "{}",
            if restore.is_some() {
                "opening the remote desktop session (to drop files dragged from a client, and \
                 Escape after a drag to a client) with the saved permission"
            } else {
                "opening a remote desktop session to drop files dragged from a client here and \
                 to press Escape after a drag to a client: allow it in the dialog your desktop \
                 shows"
            }
        );
        let options: HashMap<&str, Value> = HashMap::from([("handle_token", token(4).into())]);
        let reply = session.conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            "Start",
            &(&session.path, "", options),
        );
        let started = finish(&session.conn, &responses, "Start", reply, DIALOG_WAIT);
        let results = match started {
            Ok(r) => r,
            Err(e) => {
                if let Some(p) = token_file {
                    let _ = portal::forget_token(p);
                }
                return Err(e);
            }
        };
        let devices = portal::dict_u32(&results, "devices").unwrap_or(0);
        if let Some(p) = token_file {
            // A permission saved for the keyboard alone (an older Floe) is
            // asked for again next time, with the pointer.
            let token = portal::dict_str(&results, "restore_token")
                .filter(|_| restore.is_none() || devices & DEVICE_POINTER != 0);
            let saved = match token {
                Some(t) => portal::save_token(p, &t),
                None => portal::forget_token(p),
            };
            if let Err(e) = saved {
                log!("restore token {}: {e}", p.display());
            }
        }
        if devices & (DEVICE_KEYBOARD | DEVICE_POINTER) == 0 {
            return Err(format!(
                "the session was granted devices {devices:#x}, without the keyboard or the pointer"
            ));
        }
        Ok((session, devices))
    }

    /// Presses and lets go of Escape.
    fn escape(&self) -> Result<(), String> {
        for state in [1u32, 0] {
            let none: HashMap<&str, Value> = HashMap::new();
            self.conn
                .call_method(
                    Some(PORTAL),
                    PORTAL_PATH,
                    Some(REMOTE_DESKTOP),
                    "NotifyKeyboardKeycode",
                    &(&self.path, none, KEY_ESC, state),
                )
                .map_err(portal::call_err("NotifyKeyboardKeycode"))?;
        }
        Ok(())
    }

    /// Puts the button with evdev `code` in.
    fn button(&self, code: u32, down: bool) -> Result<(), String> {
        let none: HashMap<&str, Value> = HashMap::new();
        self.conn
            .call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(REMOTE_DESKTOP),
                "NotifyPointerButton",
                &(&self.path, none, code as i32, u32::from(down)),
            )
            .map(|_| ())
            .map_err(portal::call_err("NotifyPointerButton"))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.conn.call_method(
            Some(PORTAL),
            self.path.as_str(),
            Some(SESSION),
            "Close",
            &(),
        );
    }
}

/// The portal's `Response` signals (request path, code, results), read on a
/// thread of their own from before the first call, so a quick one is not
/// missed.
fn responses(conn: &Connection) -> Result<Receiver<(String, u32, Dict)>, String> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(REQUEST)
        .and_then(|b| b.member("Response"))
        .and_then(|b| b.path_namespace(PORTAL_PATH))
        .map_err(|e| e.to_string())?
        .build();
    let iter = MessageIterator::for_match_rule(rule, conn, Some(16)).map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("remote-desktop-signals".into())
        .spawn(move || {
            for m in iter {
                let Ok(m) = m else { break };
                let Some(path) = m.header().path().map(|p| p.to_string()) else {
                    continue;
                };
                if let Ok((code, results)) = m.body().deserialize::<(u32, Dict)>()
                    && tx.send((path, code, results)).is_err()
                {
                    return;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(rx)
}

/// Waits for the `Response` to a method that answered with a Request handle.
fn finish(
    conn: &Connection,
    responses: &Receiver<(String, u32, Dict)>,
    method: &str,
    reply: zbus::Result<Message>,
    wait: Duration,
) -> Result<Dict, String> {
    let request = portal::request_of(reply.map_err(portal::call_err(method))?)?;
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match responses.recv_timeout(left) {
            Ok((path, code, results)) if path == request => {
                portal::check_code(method, code)?;
                return Ok(results);
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {
                let _ =
                    conn.call_method(Some(PORTAL), request.as_str(), Some(REQUEST), "Close", &());
                return Err(format!("{method}: no answer from the portal"));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err("session bus connection lost".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_escape_asked_for_long_ago_is_dropped() {
        assert!(fresh(Duration::ZERO));
        assert!(fresh(STALE));
        assert!(!fresh(STALE + Duration::from_millis(1)));
        assert!(!fresh(Duration::from_secs(300)));
    }

    #[test]
    fn what_was_granted_is_told_apart() {
        let both = granted(DEVICE_KEYBOARD | DEVICE_POINTER);
        assert_eq!(grant(both, KEYBOARD), Grant::Yes);
        assert_eq!(grant(both, POINTER), Grant::Yes);
        let keys = granted(DEVICE_KEYBOARD);
        assert_eq!(grant(keys, KEYBOARD), Grant::Yes);
        assert_eq!(grant(keys, POINTER), Grant::No);
        let pointer = granted(DEVICE_POINTER | 4);
        assert_eq!(grant(pointer, KEYBOARD), Grant::No);
        assert_eq!(grant(pointer, POINTER), Grant::Yes);
        // Refused or failed.
        assert_eq!(grant(OFF, POINTER), Grant::No);
        assert_eq!(grant(granted(0), KEYBOARD), Grant::No);
        // Not open yet.
        assert_eq!(grant(OPENING, POINTER), Grant::Pending);
        assert_eq!(grant(OPENING, KEYBOARD), Grant::Pending);
    }

    #[test]
    fn buttons_map_to_evdev_codes() {
        assert_eq!(evdev_button(BUTTON_LEFT), Some(0x110));
        assert_eq!(evdev_button(BUTTON_RIGHT), Some(0x111));
        assert_eq!(evdev_button(BUTTON_MIDDLE), Some(0x112));
        assert_eq!(evdev_button(BUTTON_BACK), Some(0x113));
        assert_eq!(evdev_button(BUTTON_FORWARD), Some(0x114));
        assert_eq!(evdev_button(0), None);
    }
}
