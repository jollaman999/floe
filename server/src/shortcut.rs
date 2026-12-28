//! The hotkey to the next screen on a Wayland desktop with a portal, where no
//! program sees the keys of another: a GlobalShortcuts session, whose
//! `Activated` tells that it was pressed (GNOME 48 and later, KDE Plasma).
//!
//! The portal wants to know which program asks. One that the desktop did not
//! start itself says so (`Registry.Register`), by the name of its menu entry.
//! The desktop shows a dialog the first time a combination is asked for. The
//! user may refuse it there or give another key: what Floe gets is the
//! shortcut, whatever its keys are. The combination is part of its id, as a
//! desktop that knows an id does not look at the keys asked for again.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use proto::bus::{Connection, Messages};
use proto::wake::Wake;
use proto::{Combo, Mods};
use zbus::connection::Builder;
use zbus::{Message, OwnedObjectPath, Variant};

use crate::portal::{
    self, Attempt, CALL_WAIT, DIALOG_WAIT, Dict, PORTAL, PORTAL_PATH, REQUEST, dict_str,
};

const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
const REGISTRY: &str = "org.freedesktop.host.portal.Registry";
const SESSION: &str = "org.freedesktop.portal.Session";
/// The name of Floe's menu entry, without `.desktop`.
const APP_ID: &str = "floe";
/// How long a call of the portal may take: the usual limit on D-Bus.
const METHOD_WAIT: Duration = Duration::from_secs(25);
/// How often a wait for the user looks whether it was called off.
const CANCEL_POLL: Duration = Duration::from_millis(100);

/// The hotkey as the desktop tells of it.
pub(crate) struct Shortcut {
    tx: Sender<Ev>,
    /// Whether it went down or up.
    told: Receiver<bool>,
    /// The hotkey set last, and the try to bind it, which may wait for the
    /// user.
    last: Mutex<(Option<Combo>, Arc<Attempt>)>,
}

enum Ev {
    /// The hotkey to have from now on.
    Want(Option<Combo>, Arc<Attempt>),
    /// Session number `0` is over, for this reason.
    Over(u64, &'static str),
    End,
}

impl Shortcut {
    /// With no hotkey yet; `wake` is woken for each press.
    pub fn new(wake: Arc<Wake>) -> Shortcut {
        let (tx, rx) = mpsc::channel();
        let (tell, told) = mpsc::channel();
        let me = tx.clone();
        let spawned = thread::Builder::new()
            .name("shortcut".into())
            .spawn(move || work(&rx, &me, &tell, &wake));
        if let Err(e) = spawned {
            log!("no hotkey from the desktop: {e}");
        }
        Shortcut {
            tx,
            told,
            last: Mutex::default(),
        }
    }

    /// Has the desktop tell of `keys`, unless it does. Returns at once: the
    /// user may be asked. A question about another one still up is called off.
    pub fn set(&self, keys: Option<Combo>) {
        let mut last = crate::lock(&self.last);
        if last.0 != keys {
            last.1.cancel();
            *last = (keys, Arc::default());
        }
        let _ = self.tx.send(Ev::Want(keys, last.1.clone()));
    }

    /// Whether it went down or up next, since the last call.
    pub fn told(&self) -> Option<bool> {
        self.told.try_recv().ok()
    }
}

impl Drop for Shortcut {
    fn drop(&mut self) {
        self.set(None);
        let _ = self.tx.send(Ev::End);
    }
}

fn work(rx: &Receiver<Ev>, me: &Sender<Ev>, tell: &Sender<bool>, wake: &Arc<Wake>) {
    let mut now = None;
    let mut session = None;
    let mut run = 0;
    while let Ok(ev) = rx.recv() {
        match ev {
            Ev::Want(want, _) if want == now => {}
            Ev::Want(want, attempt) => {
                // The old one ends first: it closes with its connection.
                drop(session.take());
                now = want;
                let Some(keys) = want else { continue };
                run += 1;
                match Session::open(keys, run, &attempt, me, tell, wake) {
                    Ok(s) => session = Some(s),
                    Err(_) if attempt.cancelled() => now = None,
                    Err(e) => log!(
                        "the desktop does not tell of the hotkey {keys} ({e}): it works while \
                         the cursor is on a client only"
                    ),
                }
            }
            Ev::End => return,
            Ev::Over(of, why) => {
                if of == run && session.take().is_some() {
                    log!("hotkey: {why}: asked for again when a client connects");
                    now = None;
                }
            }
        }
    }
}

/// `keys` as the desktops' shortcuts specification has them: `CTRL+ALT+Right`.
fn trigger(keys: Combo) -> Option<String> {
    let mods = [
        (Mods::CTRL, "CTRL"),
        (Mods::ALT, "ALT"),
        (Mods::SHIFT, "SHIFT"),
        (Mods::META, "LOGO"),
    ];
    let mut s = String::new();
    for (_, name) in mods.iter().filter(|(m, _)| keys.mods.has(*m)) {
        s += name;
        s.push('+');
    }
    Some(s + &keysym(proto::key_name(keys.key?)?))
}

/// The xkb name of the key a [`Combo`] calls `name`.
fn keysym(name: &str) -> String {
    match name {
        "leftbracket" => "bracketleft",
        "rightbracket" => "bracketright",
        "backspace" => "BackSpace",
        "enter" => "Return",
        "pageup" => "Page_Up",
        "pagedown" => "Page_Down",
        "tab" => "Tab",
        "home" => "Home",
        "end" => "End",
        "insert" => "Insert",
        "delete" => "Delete",
        "up" => "Up",
        "down" => "Down",
        "left" => "Left",
        "right" => "Right",
        f if f.len() > 1 && f[1..].bytes().all(|b| b.is_ascii_digit()) => {
            return f.to_ascii_uppercase();
        }
        same => same,
    }
    .into()
}

/// A GlobalShortcuts session, over once its connection is closed.
struct Session(Connection);

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.0.clone().close();
    }
}

impl Session {
    fn open(
        keys: Combo,
        run: u64,
        attempt: &Attempt,
        events: &Sender<Ev>,
        tell: &Sender<bool>,
        wake: &Arc<Wake>,
    ) -> Result<Session, String> {
        let trigger = trigger(keys).ok_or("no key in it")?;
        let conn = Connection::open(Builder::session().method_timeout(METHOD_WAIT))
            .map_err(|e| format!("session bus: {e}"))?;
        let session = Session(conn);
        let conn = &session.0;
        let none: HashMap<&str, Variant> = HashMap::new();
        // Before any other call. Not there before xdg-desktop-portal 1.19,
        // and refused to one the desktop knows already.
        let registered = conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REGISTRY),
            "Register",
            &(APP_ID, none),
        );
        let handle: Arc<Mutex<String>> = Arc::default();
        let responses = signals(conn, handle.clone(), run, events, tell, wake)?;
        let token = |n: u32| format!("floe_keys_{}_{run}_{n}", std::process::id());

        let options: HashMap<&str, Variant> = HashMap::from([
            ("handle_token", token(1).into()),
            ("session_handle_token", token(2).into()),
        ]);
        let reply = conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(SHORTCUTS),
            "CreateSession",
            &(options,),
        );
        let results = finish(conn, &responses, attempt, "CreateSession", reply, CALL_WAIT)
            .map_err(|e| match &registered {
                Ok(_) => e,
                Err(r) => format!("{e}; {}", portal::call_err("Register")(r.clone())),
            })?;
        let path = dict_str(&results, "session_handle")
            .ok_or_else(|| "CreateSession: no session_handle".to_string())
            .and_then(|p| {
                OwnedObjectPath::try_from(p).map_err(|e| format!("session handle: {e}"))
            })?;
        *crate::lock(&handle) = path.to_string();

        let about: HashMap<&str, Variant> = HashMap::from([
            ("description", "Move the cursor to the next screen".into()),
            ("preferred_trigger", trigger.into()),
        ]);
        let options: HashMap<&str, Variant> = HashMap::from([("handle_token", token(3).into())]);
        let reply = conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(SHORTCUTS),
            "BindShortcuts",
            &(
                &path,
                vec![(format!("next-screen-{keys}"), about)],
                "",
                options,
            ),
        );
        let results = finish(
            conn,
            &responses,
            attempt,
            "BindShortcuts",
            reply,
            DIALOG_WAIT,
        )?;
        let bound = matches!(
            results.get("shortcuts").map(|v| &**v),
            Some(Variant::Array(a)) if !a.is_empty()
        );
        if !bound {
            return Err("BindShortcuts: none bound".into());
        }
        // The desktop takes a combination it uses itself too, and tells of
        // none of its presses.
        log!("the desktop tells of the hotkey {keys}, unless it has it for itself");
        Ok(session)
    }
}

/// The `Response` of a request: its path, code and results.
type Response = (String, u32, Dict);

/// The portal's signals, read on a thread of their own from before the first
/// call: the shortcut of the session with the path in `handle` going down or
/// up goes to `tell`.
fn signals(
    conn: &Connection,
    handle: Arc<Mutex<String>>,
    run: u64,
    events: &Sender<Ev>,
    tell: &Sender<bool>,
    wake: &Arc<Wake>,
) -> Result<Receiver<Response>, String> {
    let iter = Messages::signals_of(conn, PORTAL, PORTAL_PATH, 16).map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel();
    let (events, tell, wake) = (events.clone(), tell.clone(), wake.clone());
    thread::Builder::new()
        .name("shortcut-signals".into())
        .spawn(move || {
            for m in iter {
                let Ok(m) = m else { break };
                let h = m.header();
                let (Some(path), Some(iface), Some(member)) = (h.path(), h.interface(), h.member())
                else {
                    continue;
                };
                match (iface.as_str(), member.as_str()) {
                    (REQUEST, "Response") => {
                        if let Ok((code, results)) = m.body().deserialize::<(u32, Dict)>() {
                            let _ = tx.send((path.to_string(), code, results));
                        }
                    }
                    (SHORTCUTS, what @ ("Activated" | "Deactivated")) => {
                        let body = m.body();
                        if let Ok((of, _, _, _)) =
                            body.deserialize::<(OwnedObjectPath, String, u64, Dict)>()
                            && of.as_str() == *crate::lock(&handle)
                        {
                            let _ = tell.send(what == "Activated");
                            wake.wake();
                        }
                    }
                    (SESSION, "Closed") if path.as_str() == *crate::lock(&handle) => {
                        let _ = events.send(Ev::Over(run, "the portal closed its session"));
                        return;
                    }
                    _ => {}
                }
            }
            let _ = events.send(Ev::Over(run, "session bus connection lost"));
        })
        .map_err(|e| e.to_string())?;
    Ok(rx)
}

/// Waits for the `Response` to a method that answered with a Request handle,
/// until `attempt` is called off.
fn finish(
    conn: &Connection,
    responses: &Receiver<Response>,
    attempt: &Attempt,
    method: &str,
    reply: zbus::Result<Message>,
    wait: Duration,
) -> Result<Dict, String> {
    let request = portal::request_of(reply.map_err(portal::call_err(method))?)?;
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match responses.recv_timeout(left.min(CANCEL_POLL)) {
            Ok((path, code, results)) if path == request => {
                portal::check_code(method, code)?;
                return Ok(results);
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {
                if !attempt.cancelled() && Instant::now() < deadline {
                    continue;
                }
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

/// Whether the desktop's portal can tell of a hotkey and take the cursor over
/// for it. Asks the portal, which may start it.
pub(crate) fn available() -> bool {
    let bus = Builder::session().method_timeout(METHOD_WAIT);
    let Ok(conn) = Connection::open(bus) else {
        return false;
    };
    let has = |interface: &str| {
        conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(interface, "version"),
        )
        .is_ok()
    };
    let all = has(SHORTCUTS) && has("org.freedesktop.portal.RemoteDesktop");
    let _ = conn.close();
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hotkey_is_written_as_the_desktops_have_them() {
        let of = |s: &str| trigger(s.parse().unwrap());
        assert_eq!(of("ctrl+alt+right").as_deref(), Some("CTRL+ALT+Right"));
        assert_eq!(of("shift+meta+n").as_deref(), Some("SHIFT+LOGO+n"));
        assert_eq!(of("ctrl+f12").as_deref(), Some("CTRL+F12"));
        assert_eq!(of("ctrl+f").as_deref(), Some("CTRL+f"));
        assert_eq!(of("ctrl+1").as_deref(), Some("CTRL+1"));
        assert_eq!(of("alt+pageup").as_deref(), Some("ALT+Page_Up"));
        assert_eq!(of("ctrl"), None);
    }
}
