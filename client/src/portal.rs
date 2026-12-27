//! A RemoteDesktop session through the xdg desktop portal, for its libei socket.
//!
//! 1. `RemoteDesktop.CreateSession`, then `Clipboard.RequestClipboard` so the
//!    same session (and the same dialog) also covers the clipboard.
//! 2. `RemoteDesktop.SelectDevices` with keyboard and pointer, `persist_mode` 2
//!    and the restore token saved last time, if any.
//! 3. `RemoteDesktop.Start`. Without a usable restore token the desktop shows
//!    a dialog the user has to accept. The answer carries the next restore token;
//!    each token works once, so it is saved again every time.
//! 4. `RemoteDesktop.ConnectToEIS` hands out the libei socket.
//!
//! The portal refuses `RequestClipboard` ("Invalid state") when it takes its
//! backend for one without the clipboard: xdg-desktop-portal 1.21 does so
//! once `xdg-desktop-portal-gnome` started again under it, as after logging
//! out and in while it kept running, until it is started again itself. A
//! permission given then has no clipboard, and restoring it gives none
//! later either: GNOME keeps the clipboard as given. Such a token is saved
//! marked ([`Kept::unasked`]) and not restored once the clipboard can be
//! asked for again, so the dialog asks once more, with the clipboard
//! ([`restore_with`]). A permission given with the clipboard asked for and
//! switched off in the dialog is restored as given.
//!
//! Before step 1 the portal's `version` (2 or later) and its methods (with
//! `ConnectToEIS`) are looked at: an older portal (GNOME 42, Ubuntu 22.04)
//! would show the dialog and fail only after the user allowed it.
//!
//! The clipboard is joined with `clip::portal::PortalClipboard::attach`, on
//! [`Session::connection`] and [`Session::path`], when
//! [`Session::clipboard_enabled`].
//!
//! Steps 1 to 3 return the path of a Request object whose `Response` signal
//! carries the result. The portal's signals are subscribed to before the first
//! call, so a `Response` that comes quickly is not missed.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use proto::bus::{Connection, Messages, timed_out};
use proto::wake::Wake;
use zbus::connection::Builder;
use zbus::message::Type;
use zbus::{MatchRule, Message, ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";
/// The first `RemoteDesktop` version with `ConnectToEIS`.
const EIS_VERSION: u32 = 2;

const DEVICE_KEYBOARD: u32 = 1;
const DEVICE_POINTER: u32 = 2;
const PERSIST_UNTIL_REVOKED: u32 = 2;

/// Longest wait for the reply to a method call. The portal replies before it
/// asks the user: what the user decides comes as a `Response`.
const REPLY_WAIT: Duration = Duration::from_millis(if cfg!(test) { 1000 } else { 5000 });
/// Longest wait for a `Response` that needs no user.
const CALL_WAIT: Duration = Duration::from_secs(10);
/// How long the desktop's dialog may wait for the user.
pub const DIALOG_WAIT: Duration = Duration::from_secs(300);
/// How often a wait for a `Response` looks whether to give up.
const QUIT_POLL: Duration = Duration::from_millis(100);
/// How [`open`] fails once its `quit` says so.
const CALLED_OFF: &str = "called off";
const LONGEST_TOKEN: usize = 256;

type Dict = HashMap<String, OwnedVariant>;

/// `$XDG_STATE_HOME/<APP>/portal-token`, or the same under `~/.local/state`.
pub fn default_token_file() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME")?)
            .join(".local")
            .join("state"),
    };
    Some(base.join(crate::APP).join("portal-token"))
}

/// Written after the token when the permission was given without the
/// clipboard asked for.
const UNASKED: &str = "clipboard-not-asked";

/// A restore token as kept in its file.
#[derive(Debug, PartialEq, Eq)]
pub struct Kept {
    pub token: String,
    /// The permission was given while the portal could not ask for the
    /// clipboard, and gave none.
    pub unasked: bool,
}

/// The token kept in `path`, if it holds a plausible one.
pub fn load_token(path: &Path) -> Option<Kept> {
    parse_kept(&fs::read_to_string(path).ok()?)
}

/// `<token>`, or `<token> clipboard-not-asked`.
fn parse_kept(s: &str) -> Option<Kept> {
    let mut words = s.split_whitespace();
    let token = parse_token(words.next()?)?;
    let unasked = match words.next() {
        None => false,
        Some(UNASKED) => true,
        Some(_) => return None,
    };
    words.next().is_none().then_some(Kept { token, unasked })
}

fn parse_token(s: &str) -> Option<String> {
    let t = s.trim();
    let plausible =
        !t.is_empty() && t.len() <= LONGEST_TOKEN && t.bytes().all(|b| b.is_ascii_graphic());
    plausible.then(|| t.to_owned())
}

/// The token to restore with: not one given without the clipboard asked
/// for, once it can be asked for (`clipboard_asked`).
fn restore_with(kept: Option<Kept>, clipboard_asked: bool) -> Option<String> {
    kept.filter(|k| !(k.unasked && clipboard_asked))
        .map(|k| k.token)
}

/// Writes `token` to `path`, readable by the user only; `unasked` marks it
/// (see [`Kept::unasked`]).
pub fn save_token(path: &Path, token: &str, unasked: bool) -> io::Result<()> {
    if parse_token(token).is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a restore token",
        ));
    }
    if let Some(dir) = path.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    let line = if unasked {
        format!("{token} {UNASKED}\n")
    } else {
        format!("{token}\n")
    };
    f.write_all(line.as_bytes())?;
    f.sync_all()?;
    fs::rename(&tmp, path)
}

/// Removes the token; a missing file is not an error.
pub fn forget_token(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn dict_str(d: &Dict, key: &str) -> Option<String> {
    match &**d.get(key)? {
        Variant::Str(s) => Some(s.to_string()),
        Variant::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

fn dict_bool(d: &Dict, key: &str) -> Option<bool> {
    match &**d.get(key)? {
        Variant::Bool(b) => Some(*b),
        _ => None,
    }
}

fn dict_u32(d: &Dict, key: &str) -> Option<u32> {
    match &**d.get(key)? {
        Variant::U32(v) => Some(*v),
        _ => None,
    }
}

/// A `Response` code: 0 carried out, 1 cancelled by the user, else ended some
/// other way.
fn check_code(step: &str, code: u32) -> Result<(), String> {
    match code {
        0 => Ok(()),
        1 => Err(format!("{step}: cancelled by the user")),
        c => Err(format!("{step}: the portal ended the request ({c})")),
    }
}

/// What `Start` answered: granted device types and the next restore token.
#[derive(Debug, PartialEq, Eq)]
struct Started {
    devices: u32,
    clipboard: bool,
    restore_token: Option<String>,
}

fn parse_start(results: &Dict) -> Started {
    Started {
        devices: dict_u32(results, "devices").unwrap_or(0),
        clipboard: dict_bool(results, "clipboard_enabled").unwrap_or(false),
        restore_token: dict_str(results, "restore_token").and_then(|t| parse_token(&t)),
    }
}

enum Signal {
    Response {
        path: String,
        code: u32,
        results: Dict,
    },
    Closed {
        path: String,
    },
}

fn signal_of(msg: &Message) -> Option<Signal> {
    let h = msg.header();
    let iface = h.interface()?.as_str();
    let member = h.member()?.as_str();
    let path = h.path()?.to_string();
    Some(match (iface, member) {
        (REQUEST, "Response") => {
            let (code, results): (u32, Dict) = msg.body().deserialize().ok()?;
            Signal::Response {
                path,
                code,
                results,
            }
        }
        (SESSION, "Closed") => Signal::Closed { path },
        _ => return None,
    })
}

/// An open RemoteDesktop session. Dropping it closes the session.
pub struct Session {
    conn: Connection,
    path: String,
    signals: Receiver<Signal>,
    /// Woken after each signal; see [`Session::waker`].
    wake: Arc<Wake>,
    clipboard: bool,
}

impl Session {
    /// The connection that created the session; the portal accepts clipboard
    /// calls for this session only from it.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn path(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(self.path.as_str()).expect("checked when the session opened")
    }

    /// Whether `Start` granted clipboard access.
    pub fn clipboard_enabled(&self) -> bool {
        self.clipboard
    }

    /// Woken after each signal from the portal and when the bus connection
    /// ends, for a thread that waits on other things too; others may wake
    /// it as well. [`closed`](Session::closed) tells whether the session ended.
    pub fn waker(&self) -> Arc<Wake> {
        self.wake.clone()
    }

    /// `Some(reason)` once the portal closed the session or the bus went away.
    pub fn closed(&self) -> Option<String> {
        loop {
            match self.signals.try_recv() {
                Ok(Signal::Closed { path }) if path == self.path => {
                    return Some("the portal closed the remote desktop session".into());
                }
                Ok(_) => {}
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    return Some("session bus connection lost".into());
                }
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.path.is_empty() {
            let _ = self.conn.call_method(
                Some(PORTAL),
                self.path.as_str(),
                Some(SESSION),
                "Close",
                &(),
            );
        }
        let _ = self.conn.clone().close();
    }
}

/// The portal's signals, read on a thread of their own; `wake` is woken after
/// each one and when the bus connection ends.
fn subscribe(conn: &Connection, wake: Arc<Wake>) -> Result<Receiver<Signal>, String> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .path_namespace(PORTAL_PATH)
        .build()
        .map_err(|e| e.to_string())?;
    let iter = Messages::matching(rule, conn, 64).map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("portal-signals".into())
        .spawn(move || {
            for m in iter {
                let Ok(m) = m else { break };
                if let Some(s) = signal_of(&m) {
                    if tx.send(s).is_err() {
                        return;
                    }
                    wake.wake();
                }
            }
            // The receiver sees the end once `tx` is gone.
            drop(tx);
            wake.wake();
        })
        .map_err(|e| e.to_string())?;
    Ok(rx)
}

/// Waits for the `Response` of `request`, which is closed, dialog and all,
/// when none came within `wait` or `quit` says to give up.
fn wait_response(
    session: &Session,
    request: &str,
    wait: Duration,
    quit: &impl Fn() -> bool,
) -> Result<(u32, Dict), String> {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match session.signals.recv_timeout(left.min(QUIT_POLL)) {
            Ok(Signal::Response {
                path,
                code,
                results,
            }) if path == request => return Ok((code, results)),
            Ok(Signal::Closed { path }) if path == session.path => {
                return Err("the portal closed the session".into());
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {
                let quit = quit();
                if !quit && Instant::now() < deadline {
                    continue;
                }
                let _ =
                    session
                        .conn
                        .call_method(Some(PORTAL), request, Some(REQUEST), "Close", &());
                return Err(if quit {
                    CALLED_OFF.into()
                } else {
                    "no answer from the portal".into()
                });
            }
            Err(RecvTimeoutError::Disconnected) => return Err("session bus connection lost".into()),
        }
    }
}

fn request_of(reply: Message) -> Result<String, String> {
    let path: OwnedObjectPath = reply
        .body()
        .deserialize()
        .map_err(|e| format!("request handle: {e}"))?;
    Ok(path.to_string())
}

fn call_err(method: &str) -> impl Fn(zbus::Error) -> String + '_ {
    move |e| match e {
        zbus::Error::MethodError(name, text, _) => {
            format!("{method}: {name}: {}", text.unwrap_or_default())
        }
        e => format!("{method}: {e}"),
    }
}

fn token(n: u32) -> String {
    format!(
        "{}_{}_{n}",
        crate::APP.replace('-', "_"),
        std::process::id()
    )
}

/// What to do on a desktop whose portal cannot give Floe the input.
pub const TOO_OLD_HINT: &str = "log in with an X11 session instead (\"Ubuntu on Xorg\" on \
     Ubuntu's login screen) or use a newer desktop";

/// Whether the RemoteDesktop portal can hand out a libei socket: `version` is
/// its `version` property (`Err`: no such portal), `connect_to_eis` whether
/// its interface lists that method (`None`: it could not be read).
fn check_portal(version: Result<u32, String>, connect_to_eis: Option<bool>) -> Result<(), String> {
    let why = match version {
        Err(e) => format!("the desktop has no remote desktop portal ({e})"),
        Ok(v) if v < EIS_VERSION => format!(
            "the desktop's remote desktop portal is version {v}, without ConnectToEIS \
             (version {EIS_VERSION} and later)"
        ),
        Ok(_) if connect_to_eis == Some(false) => {
            "the desktop's remote desktop portal has no ConnectToEIS".to_string()
        }
        Ok(_) => return Ok(()),
    };
    Err(format!(
        "{why}: this desktop is too old for Floe on Wayland; {TOO_OLD_HINT}"
    ))
}

/// Whether introspection `xml` lists `method` in interface `iface`.
fn lists_method(xml: &str, iface: &str, method: &str) -> bool {
    let start = format!("<interface name=\"{iface}\">");
    let Some(at) = xml.find(&start) else {
        return false;
    };
    let body = &xml[at + start.len()..];
    let body = &body[..body.find("</interface>").unwrap_or(body.len())];
    body.contains(&format!("<method name=\"{method}\""))
}

/// Looks at the portal before anything shows a dialog (see [`check_portal`]).
pub(crate) fn check_remote_desktop(conn: &Connection) -> Result<(), String> {
    let version = conn.call_method(
        Some(PORTAL),
        PORTAL_PATH,
        Some(PROPERTIES),
        "Get",
        &(REMOTE_DESKTOP, "version"),
    );
    if version.as_ref().is_err_and(timed_out) {
        return Err("the desktop portal does not answer".into());
    }
    let version = version.map_err(|e| e.to_string()).and_then(|r| {
        let v: OwnedVariant = r.body().deserialize().map_err(|e| e.to_string())?;
        u32::try_from(v).map_err(|e| e.to_string())
    });
    let connect_to_eis = conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(INTROSPECTABLE),
            "Introspect",
            &(),
        )
        .ok()
        .and_then(|r| r.body().deserialize::<String>().ok())
        .map(|xml| lists_method(&xml, REMOTE_DESKTOP, "ConnectToEIS"));
    check_portal(version, connect_to_eis)
}

/// The line logged when `RequestClipboard` failed with `e`.
fn not_requested(e: &str) -> String {
    if e.contains("Invalid state") {
        format!(
            "clipboard not requested: {e}: the desktop portal takes its backend for one \
             without the clipboard; on a desktop whose backend has it, the portal lost track \
             of the backend after it started again, and restarting the portal \
             (systemctl --user restart xdg-desktop-portal), then Floe, brings the clipboard back"
        )
    } else {
        format!("clipboard not requested: {e}")
    }
}

/// Opens a session with keyboard and pointer and returns it with the libei
/// socket. `log` gets one line per step that may need the user. Fails soon
/// once `quit` says so, with the dialog called off.
pub fn open(
    token_file: Option<&Path>,
    log: impl Fn(&str),
    quit: impl Fn() -> bool,
) -> Result<(Session, OwnedFd), String> {
    open_on(Builder::session(), token_file, log, quit)
}

fn open_on(
    bus: Builder<'_>,
    token_file: Option<&Path>,
    log: impl Fn(&str),
    quit: impl Fn() -> bool,
) -> Result<(Session, OwnedFd), String> {
    let conn = Connection::open(bus.method_timeout(REPLY_WAIT))
        .map_err(|e| format!("session bus: {e}"))?;
    let wake = Arc::new(Wake::new().map_err(|e| format!("eventfd: {e}"))?);
    let signals = subscribe(&conn, wake.clone())?;
    // From here on the connection is closed however this ends, and with it a
    // session the portal opens only after it was given up on.
    let mut session = Session {
        conn: conn.clone(),
        path: String::new(),
        signals,
        wake,
        clipboard: false,
    };
    check_remote_desktop(&conn)?;

    let options: HashMap<&str, Variant> = HashMap::from([
        ("handle_token", token(1).into()),
        ("session_handle_token", token(2).into()),
    ]);
    let request = request_of(
        conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            "CreateSession",
            &(options,),
        )
        .map_err(call_err("CreateSession"))?,
    )?;
    let (code, results) = wait_response(&session, &request, CALL_WAIT, &quit)?;
    check_code("CreateSession", code)?;
    let path = dict_str(&results, "session_handle")
        .ok_or_else(|| "CreateSession: no session_handle".to_string())?;
    let session_path =
        ObjectPath::try_from(path.as_str()).map_err(|e| format!("session handle: {e}"))?;
    session.path = path.clone();
    let clipboard_asked = match clip::portal::request_clipboard(&conn, &session_path) {
        Ok(()) => true,
        Err(e) => {
            log(&not_requested(&e.to_string()));
            false
        }
    };

    let kept = token_file.and_then(load_token);
    let unasked_before = kept.as_ref().is_some_and(|k| k.unasked);
    let restore = restore_with(kept, clipboard_asked);
    if unasked_before && restore.is_none() {
        log(
            "the saved permission came without the clipboard, which can be asked for now: asking again",
        );
    }
    let mut options: HashMap<&str, Variant> = HashMap::from([
        ("handle_token", token(3).into()),
        ("types", (DEVICE_KEYBOARD | DEVICE_POINTER).into()),
        ("persist_mode", PERSIST_UNTIL_REVOKED.into()),
    ]);
    if let Some(t) = &restore {
        options.insert("restore_token", t.as_str().into());
    }
    let request = request_of(
        conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            "SelectDevices",
            &(&session_path, options),
        )
        .map_err(call_err("SelectDevices"))?,
    )?;
    let (code, _) = wait_response(&session, &request, CALL_WAIT, &quit)?;
    check_code("SelectDevices", code)?;

    log(if restore.is_some() {
        "starting the remote desktop session with the saved permission"
    } else {
        "starting the remote desktop session: allow it in the dialog your desktop shows"
    });
    if quit() {
        return Err(CALLED_OFF.into());
    }
    let options: HashMap<&str, Variant> = HashMap::from([("handle_token", token(4).into())]);
    let request = request_of(
        conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            "Start",
            &(&session_path, "", options),
        )
        .map_err(call_err("Start"))?,
    )?;
    let (code, results) = wait_response(&session, &request, DIALOG_WAIT, &quit)?;
    if let Err(e) = check_code("Start", code) {
        if let Some(p) = token_file {
            let _ = forget_token(p);
        }
        return Err(e);
    }
    let started = parse_start(&results);
    if let Some(p) = token_file {
        let saved = match &started.restore_token {
            Some(t) => save_token(p, t, !clipboard_asked && !started.clipboard),
            None => forget_token(p),
        };
        if let Err(e) = saved {
            log(&format!("restore token {}: {e}", p.display()));
        }
    }
    let want = DEVICE_KEYBOARD | DEVICE_POINTER;
    if started.devices & want != want {
        if let Some(p) = token_file {
            let _ = forget_token(p);
        }
        return Err(format!(
            "the session was granted devices {:#x}, keyboard and pointer are needed",
            started.devices
        ));
    }

    let none: HashMap<&str, Variant> = HashMap::new();
    let reply = conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            "ConnectToEIS",
            &(&session_path, none),
        )
        .map_err(call_err("ConnectToEIS"))?;
    let fd: zbus::OwnedFd = reply
        .body()
        .deserialize()
        .map_err(|e| format!("ConnectToEIS: {e}"))?;
    session.clipboard = started.clipboard;
    Ok((session, fd.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::bus::block_on;

    #[test]
    fn token_file_round_trip_and_rejects_junk() {
        let dir =
            std::env::temp_dir().join(format!("{}-token-test-{}", crate::APP, std::process::id()));
        let path = dir.join("portal-token");
        let kept = |token: &str, unasked| {
            Some(Kept {
                token: token.into(),
                unasked,
            })
        };
        assert_eq!(load_token(&path), None);
        save_token(&path, "abc-123", false).unwrap();
        assert_eq!(load_token(&path), kept("abc-123", false));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(save_token(&path, "has space", false).is_err());
        assert!(save_token(&path, "", true).is_err());
        assert_eq!(load_token(&path), kept("abc-123", false));
        save_token(&path, "abc-124", true).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "abc-124 clipboard-not-asked\n"
        );
        assert_eq!(load_token(&path), kept("abc-124", true));
        forget_token(&path).unwrap();
        forget_token(&path).unwrap();
        assert_eq!(load_token(&path), None);
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn a_token_given_without_the_clipboard_asked_is_not_restored_once_it_can_be() {
        let kept = |unasked| {
            Some(Kept {
                token: "t".into(),
                unasked,
            })
        };
        assert_eq!(parse_kept("t\n"), kept(false));
        assert_eq!(parse_kept("t clipboard-not-asked\n"), kept(true));
        // Another word, or more: not a token file Floe wrote.
        assert_eq!(parse_kept("t other"), None);
        assert_eq!(parse_kept("t clipboard-not-asked x"), None);
        assert_eq!(parse_kept(""), None);
        // Asked for now: the marked one goes, the dialog asks again.
        assert_eq!(restore_with(kept(true), true), None);
        assert_eq!(restore_with(kept(false), true).as_deref(), Some("t"));
        // Still not: restored as before, no dialog.
        assert_eq!(restore_with(kept(true), false).as_deref(), Some("t"));
        assert_eq!(restore_with(kept(false), false).as_deref(), Some("t"));
        assert_eq!(restore_with(None, true), None);
        let e = not_requested("portal: org.freedesktop.DBus.Error.Failed: Invalid state");
        assert!(
            e.contains("systemctl --user restart xdg-desktop-portal"),
            "{e}"
        );
        let e = not_requested("portal: Access denied");
        assert_eq!(e, "clipboard not requested: portal: Access denied");
    }

    #[test]
    fn a_portal_without_connect_to_eis_is_refused_before_any_dialog() {
        assert_eq!(check_portal(Ok(2), Some(true)), Ok(()));
        assert_eq!(check_portal(Ok(3), None), Ok(()));
        // GNOME 42 (Ubuntu 22.04): version 1, no ConnectToEIS.
        let e = check_portal(Ok(1), Some(false)).unwrap_err();
        assert!(e.contains("version 1, without ConnectToEIS"), "{e}");
        assert!(e.contains("too old for Floe on Wayland"), "{e}");
        assert!(e.contains("Ubuntu on Xorg"), "{e}");
        assert!(check_portal(Ok(1), None).is_err());
        let e = check_portal(Ok(2), Some(false)).unwrap_err();
        assert!(e.contains("has no ConnectToEIS"), "{e}");
        let e = check_portal(Err("No such interface".into()), None).unwrap_err();
        assert!(
            e.contains("no remote desktop portal (No such interface)"),
            "{e}"
        );
        assert!(e.contains("X11 session"), "{e}");
    }

    #[test]
    fn introspection_is_read_per_interface() {
        let xml = r#"<node>
 <interface name="org.freedesktop.portal.ScreenCast">
  <method name="ConnectToEIS"><arg type="h" direction="out"/></method>
 </interface>
 <interface name="org.freedesktop.portal.RemoteDesktop">
  <method name="CreateSession"><arg type="o" direction="out"/></method>
  <method name="Start"/>
  <property name="version" type="u" access="read"/>
 </interface>
</node>"#;
        assert!(lists_method(xml, REMOTE_DESKTOP, "Start"));
        assert!(!lists_method(xml, REMOTE_DESKTOP, "ConnectToEIS"));
        assert!(!lists_method(
            xml,
            "org.freedesktop.portal.Missing",
            "Start"
        ));
        let newer = xml.replace(
            "<method name=\"Start\"/>",
            "<method name=\"Start\"/><method name=\"ConnectToEIS\">",
        );
        assert!(lists_method(&newer, REMOTE_DESKTOP, "ConnectToEIS"));
    }

    #[test]
    fn start_answer_reads_devices_and_token() {
        let mut d = Dict::new();
        assert_eq!(
            parse_start(&d),
            Started {
                devices: 0,
                clipboard: false,
                restore_token: None
            }
        );
        d.insert("devices".into(), OwnedVariant::from(3u32));
        d.insert("clipboard_enabled".into(), OwnedVariant::from(true));
        d.insert(
            "restore_token".into(),
            OwnedVariant::try_from(Variant::from("tok-1")).unwrap(),
        );
        assert_eq!(
            parse_start(&d),
            Started {
                devices: 3,
                clipboard: true,
                restore_token: Some("tok-1".into())
            }
        );
        assert!(check_code("x", 0).is_ok());
        assert!(check_code("x", 1).unwrap_err().contains("cancelled"));
        assert!(check_code("x", 2).unwrap_err().contains("ended"));
    }

    /// A desktop portal on a bus of its own that takes calls and does not
    /// answer those of `mute`.
    struct MutePortal {
        daemon: std::process::Child,
        address: String,
        bus: Connection,
        /// The members called, with who called.
        calls: Receiver<(String, String)>,
    }

    impl MutePortal {
        /// `None` where there is no `dbus-daemon`. The user answers the
        /// dialog after `dialog`, or never.
        fn start(mute: &'static [&'static str], dialog: Option<Duration>) -> Option<MutePortal> {
            use std::io::{BufRead, BufReader};
            let mut daemon = match std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(std::process::Stdio::piped())
                .spawn()
            {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("no dbus-daemon here ({e}): not looked at");
                    return None;
                }
            };
            let mut address = String::new();
            BufReader::new(daemon.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap();
            let address = address.trim().to_owned();
            let bus = Connection::open(Builder::address(address.as_str())).unwrap();
            block_on(bus.inner().request_name(PORTAL)).unwrap();
            let calls = Messages::all(&bus);
            let (told, seen) = mpsc::channel();
            let served = bus.clone();
            thread::spawn(move || {
                let c = served.inner();
                for m in calls.flatten() {
                    let h = m.header();
                    if h.message_type() != Type::MethodCall {
                        continue;
                    }
                    let member = h.member().unwrap().to_string();
                    let from = h.sender().unwrap().to_string();
                    let _ = told.send((member.clone(), from));
                    if mute.contains(&member.as_str()) {
                        continue;
                    }
                    let request = format!("{PORTAL_PATH}/request/{member}");
                    let request = OwnedObjectPath::try_from(request).unwrap();
                    let session = format!("{PORTAL_PATH}/session/1");
                    let _ = match member.as_str() {
                        "Get" => block_on(c.reply(&h, &Variant::from(2u32))),
                        "CreateSession" | "SelectDevices" | "Start" => {
                            block_on(c.reply(&h, &request))
                        }
                        _ => block_on(c.reply(&h, &())),
                    };
                    let wait = match member.as_str() {
                        "Start" => dialog,
                        "CreateSession" | "SelectDevices" => Some(Duration::ZERO),
                        _ => None,
                    };
                    let Some(wait) = wait else { continue };
                    let results = HashMap::from([
                        ("session_handle", Variant::from(session)),
                        ("devices", Variant::from(3u32)),
                    ]);
                    let c = c.clone();
                    thread::spawn(move || {
                        thread::sleep(wait);
                        let to = None::<zbus::names::BusName>;
                        block_on(c.emit_signal(to, &request, REQUEST, "Response", &(0u32, results)))
                    });
                }
            });
            Some(MutePortal {
                daemon,
                address,
                bus,
                calls: seen,
            })
        }

        /// Waits for a call of `member`; returns who called.
        fn called(&self, member: &str) -> String {
            loop {
                let (m, from) = self.calls.recv_timeout(Duration::from_secs(5)).unwrap();
                if m == member {
                    return from;
                }
            }
        }

        /// Whether the connection `name` ends soon: the portal closes the
        /// sessions and requests of a caller that is gone.
        fn sees_end_of(&self, name: &str) -> bool {
            let dbus = "org.freedesktop.DBus";
            (0..100).any(|_| {
                thread::sleep(Duration::from_millis(20));
                let r = self.bus.call_method(
                    Some(dbus),
                    "/org/freedesktop/DBus",
                    Some(dbus),
                    "NameHasOwner",
                    &name,
                );
                !r.unwrap().body().deserialize::<bool>().unwrap()
            })
        }
    }

    impl Drop for MutePortal {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    /// What `f` comes to, which must not take long.
    fn soon<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || tx.send(f()));
        rx.recv_timeout(REPLY_WAIT * 5).expect("it hangs")
    }

    fn open_with(
        portal: &MutePortal,
        quit: impl Fn() -> bool + Send + 'static,
    ) -> Result<(Session, OwnedFd), String> {
        let address = portal.address.clone();
        soon(move || open_on(Builder::address(address.as_str()), None, |_| {}, quit))
    }

    #[test]
    fn a_portal_that_does_not_answer_is_given_up_on_and_its_session_closed() {
        for mute in ["CreateSession", "SelectDevices", "ConnectToEIS"] {
            let muted: &'static [&'static str] = match mute {
                "CreateSession" => &["CreateSession", "Close"],
                "SelectDevices" => &["SelectDevices", "Close"],
                _ => &["ConnectToEIS", "Close"],
            };
            // The user takes longer than a call may.
            let dialog = REPLY_WAIT + Duration::from_millis(500);
            let Some(portal) = MutePortal::start(muted, Some(dialog)) else {
                return;
            };
            let failed = open_with(&portal, || false).err().unwrap();
            assert!(failed.starts_with(mute), "{failed}");
            assert!(portal.sees_end_of(&portal.called(mute)));
        }
        let Some(portal) = MutePortal::start(&["Get"], None) else {
            return;
        };
        let failed = open_with(&portal, || false).err().unwrap();
        assert_eq!(failed, "the desktop portal does not answer");
    }

    #[test]
    fn a_quit_calls_the_dialog_off() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let Some(portal) = MutePortal::start(&[], None) else {
            return;
        };
        let quit = Arc::new(AtomicBool::new(false));
        let asked = quit.clone();
        let address = portal.address.clone();
        let opening = thread::spawn(move || {
            let bus = Builder::address(address.as_str());
            open_on(bus, None, |_| {}, || asked.load(Ordering::Acquire)).err()
        });
        let caller = portal.called("Start");
        thread::sleep(REPLY_WAIT + Duration::from_millis(500));
        assert!(!opening.is_finished());
        quit.store(true, Ordering::Release);
        portal.called("Close");
        assert_eq!(
            soon(|| opening.join().unwrap()).as_deref(),
            Some(CALLED_OFF)
        );
        assert!(portal.sees_end_of(&caller));
    }
}
