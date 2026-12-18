//! Ends KWin's drag of files that crossed to a client (KDE Plasma), with one
//! Escape key press.
//!
//! The button-up of a drag that crossed to a client goes to the client: the
//! input capture swallows it, so KWin's drag lives on when the cursor comes
//! back. KWin then gives the drop target no button event at all (the first
//! click after coming back does nothing), and the program the drag came from
//! never hears that it ended, so its later drags cross without files. An
//! Escape press makes KWin call that drag off at once: the program gets
//! `cancelled`.
//!
//! The key goes through a RemoteDesktop portal session with the keyboard only
//! (`NotifyKeyboardKeycode`), opened on a thread of its own when the
//! layer-shell drop target first starts, next to the input capture's dialog.
//! It shows one more dialog, answered once: `persist_mode` 2, with the restore
//! token kept in `remote-desktop-token`. Opening it at the first drag instead
//! would put the dialog up while the cursor is on a client, or under the
//! full-screen drop target that the stale drag keeps up, which takes the
//! click. Refused or unavailable: logged once, and drags go on as before.
//!
//! The press is asked for only on a `wl_data_device` enter or motion while
//! the drop target sweeps (after `end_drag`): those come only while a
//! compositor drag is alive and the pointer is on the server (the input
//! capture holds them back while the cursor is on a client), so the key is
//! not sent with no drag to end. Once per sweep.

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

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
/// The evdev code of Escape (`KEY_ESC`).
const KEY_ESC: i32 = 1;
/// A press asked for longer ago than this is dropped: the drag it was for
/// may be gone, and the key would reach the focused program.
const STALE: Duration = Duration::from_millis(500);
const TOKEN_FILE: &str = "remote-desktop-token";

/// The thread that holds the portal session, once started; it takes the
/// times presses were asked for.
static WORKER: OnceLock<Sender<Instant>> = OnceLock::new();

/// Whether a drop target ends stale drags with Escape, and for which sweep
/// it last did.
#[derive(Default)]
pub(crate) struct DragEscape {
    on: bool,
    sent_for: Option<Instant>,
}

impl DragEscape {
    /// Escape on: the portal session is opened the first time in this
    /// process, which may show the desktop's dialog.
    pub(crate) fn start() -> DragEscape {
        WORKER.get_or_init(spawn);
        DragEscape {
            on: true,
            sent_for: None,
        }
    }

    /// A drag is over the drop target (a `wl_data_device` enter or motion);
    /// `sweeping` is when the drop target started sweeping, `None` when it
    /// does not.
    pub(crate) fn drag_seen(&mut self, sweeping: Option<Instant>) {
        if !press_now(self.on, sweeping, self.sent_for) {
            return;
        }
        self.sent_for = sweeping;
        if let Some(tx) = WORKER.get() {
            let _ = tx.send(Instant::now());
        }
    }
}

/// Whether a drag seen now is a stale one to end with Escape: on, sweeping,
/// and not yet sent for this sweep.
fn press_now(on: bool, sweeping: Option<Instant>, sent_for: Option<Instant>) -> bool {
    on && sweeping.is_some() && sweeping != sent_for
}

/// Whether a press asked for `age` ago is still to be sent.
fn fresh(age: Duration) -> bool {
    age <= STALE
}

fn spawn() -> Sender<Instant> {
    let (tx, rx) = mpsc::channel();
    if let Err(e) = thread::Builder::new()
        .name("drag-escape".into())
        .spawn(move || work(&rx))
    {
        log!("file drag: no Escape after a drag to a client: {e}");
    }
    tx
}

fn work(asked: &Receiver<Instant>) {
    let session = match Session::open(portal::state_file(TOKEN_FILE).as_deref()) {
        Ok(s) => s,
        Err(e) => {
            log!(
                "file drag: no remote desktop session ({e}): a drag that crossed to a client \
                 is not ended with Escape on the server"
            );
            return;
        }
    };
    log!("file drag: remote desktop session open, for Escape after a drag to a client");
    while let Ok(at) = asked.recv() {
        if !fresh(at.elapsed()) {
            continue;
        }
        match session.escape() {
            Ok(()) => log!("file drag: Escape pressed to end the drag on the server"),
            Err(e) => {
                log!("file drag: Escape not sent ({e}): no Escape after drags from now on");
                return;
            }
        }
    }
}

/// A RemoteDesktop session with the keyboard. Dropping it closes it.
struct Session {
    conn: Connection,
    path: OwnedObjectPath,
}

impl Session {
    fn open(token_file: Option<&Path>) -> Result<Session, String> {
        let conn = Connection::session().map_err(|e| format!("session bus: {e}"))?;
        let responses = responses(&conn)?;
        let token = |n: u32| format!("floe_escape_{}_{n}", std::process::id());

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
            ("types", DEVICE_KEYBOARD.into()),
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
                "file drag: opening the remote desktop session (Escape after a drag to a \
                 client) with the saved permission"
            } else {
                "file drag: opening a remote desktop session to press Escape after a drag to \
                 a client: allow it in the dialog your desktop shows"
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
        if let Some(p) = token_file {
            let saved = match portal::dict_str(&results, "restore_token") {
                Some(t) => portal::save_token(p, &t),
                None => portal::forget_token(p),
            };
            if let Err(e) = saved {
                log!("restore token {}: {e}", p.display());
            }
        }
        let devices = portal::dict_u32(&results, "devices").unwrap_or(0);
        if devices & DEVICE_KEYBOARD == 0 {
            if let Some(p) = token_file {
                let _ = portal::forget_token(p);
            }
            return Err(format!(
                "the session was granted devices {devices:#x}, without the keyboard"
            ));
        }
        Ok(session)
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
        .name("drag-escape-signals".into())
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
    fn escape_is_pressed_once_per_sweep_and_only_while_sweeping() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        // No sweep: no drag that crossed is left, whatever is over the strip.
        assert!(!press_now(true, None, None));
        assert!(!press_now(true, None, Some(t0)));
        // The first drag event of a sweep, then not again in it.
        assert!(press_now(true, Some(t0), None));
        assert!(!press_now(true, Some(t0), Some(t0)));
        // The next sweep presses again.
        assert!(press_now(true, Some(t1), Some(t0)));
        // Off (GNOME, the toplevel drop target): never.
        assert!(!press_now(false, Some(t0), None));
        assert!(!press_now(false, Some(t1), Some(t0)));
    }

    #[test]
    fn drag_seen_remembers_the_sweep_it_pressed_for() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let mut e = DragEscape {
            on: true,
            sent_for: None,
        };
        e.drag_seen(None);
        assert_eq!(e.sent_for, None);
        e.drag_seen(Some(t0));
        assert_eq!(e.sent_for, Some(t0));
        e.drag_seen(None);
        assert_eq!(e.sent_for, Some(t0));
        e.drag_seen(Some(t1));
        assert_eq!(e.sent_for, Some(t1));

        let mut off = DragEscape::default();
        off.drag_seen(Some(t0));
        assert_eq!(off.sent_for, None);
    }

    #[test]
    fn a_press_asked_for_long_ago_is_dropped() {
        assert!(fresh(Duration::ZERO));
        assert!(fresh(STALE));
        assert!(!fresh(STALE + Duration::from_millis(1)));
        assert!(!fresh(Duration::from_secs(300)));
    }
}
