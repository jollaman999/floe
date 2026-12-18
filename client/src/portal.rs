//! A RemoteDesktop session through the xdg desktop portal, for its libei socket.
//!
//! 1. `RemoteDesktop.CreateSession`.
//! 2. `RemoteDesktop.SelectDevices` with keyboard and pointer, `persist_mode` 2
//!    and the restore token saved last time, if any, then
//!    `Clipboard.RequestClipboard` so the same session (and the same dialog)
//!    also covers the clipboard.
//! 3. `RemoteDesktop.Start`. Without a usable restore token the desktop shows
//!    a dialog the user has to accept. The answer carries the next restore token;
//!    each token works once, so it is saved again every time.
//! 4. `RemoteDesktop.ConnectToEIS` hands out the libei socket.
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

use proto::wake::Wake;
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type;
use zbus::zvariant::{self, OwnedObjectPath, OwnedValue, Value};
use zbus::{MatchRule, Message};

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

/// Longest wait for a portal call, or for a `Response` that needs no user.
const CALL_WAIT: Duration = Duration::from_secs(10);
/// How long the desktop's dialog may wait for the user.
pub const DIALOG_WAIT: Duration = Duration::from_secs(300);
const LONGEST_TOKEN: usize = 256;

type Dict = HashMap<String, OwnedValue>;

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

/// The token kept in `path`, if it holds a plausible one.
pub fn load_token(path: &Path) -> Option<String> {
    parse_token(&fs::read_to_string(path).ok()?)
}

fn parse_token(s: &str) -> Option<String> {
    let t = s.trim();
    let plausible =
        !t.is_empty() && t.len() <= LONGEST_TOKEN && t.bytes().all(|b| b.is_ascii_graphic());
    plausible.then(|| t.to_owned())
}

/// Writes `token` to `path`, readable by the user only.
pub fn save_token(path: &Path, token: &str) -> io::Result<()> {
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
    f.write_all(format!("{token}\n").as_bytes())?;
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
        Value::Str(s) => Some(s.to_string()),
        Value::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

fn dict_bool(d: &Dict, key: &str) -> Option<bool> {
    match &**d.get(key)? {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

fn dict_u32(d: &Dict, key: &str) -> Option<u32> {
    match &**d.get(key)? {
        Value::U32(v) => Some(*v),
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
        let _ = self.conn.call_method(
            Some(PORTAL),
            self.path.as_str(),
            Some(SESSION),
            "Close",
            &(),
        );
        let _ = self.conn.clone().close();
    }
}

/// The portal's signals, read on a thread of their own; `wake` is woken after
/// each one and when the bus connection ends.
fn subscribe(conn: &Connection, wake: Arc<Wake>) -> Result<Receiver<Signal>, String> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .path_namespace(PORTAL_PATH)
        .map_err(|e| e.to_string())?
        .build();
    let iter = MessageIterator::for_match_rule(rule, conn, Some(64)).map_err(|e| e.to_string())?;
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

fn wait_response(
    signals: &Receiver<Signal>,
    request: &str,
    session: Option<&str>,
    wait: Duration,
) -> Result<(u32, Dict), String> {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match signals.recv_timeout(left) {
            Ok(Signal::Response {
                path,
                code,
                results,
            }) if path == request => return Ok((code, results)),
            Ok(Signal::Closed { path }) if Some(path.as_str()) == session => {
                return Err("the portal closed the session".into());
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => return Err("no answer from the portal".into()),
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
    let version = conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(PROPERTIES),
            "Get",
            &(REMOTE_DESKTOP, "version"),
        )
        .map_err(|e| e.to_string())
        .and_then(|r| {
            let v: OwnedValue = r.body().deserialize().map_err(|e| e.to_string())?;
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

/// Opens a session with keyboard and pointer and returns it with the libei
/// socket. `log` gets one line per step that may need the user.
pub fn open(token_file: Option<&Path>, log: impl Fn(&str)) -> Result<(Session, OwnedFd), String> {
    let conn = Connection::session().map_err(|e| format!("session bus: {e}"))?;
    check_remote_desktop(&conn)?;
    let wake = Arc::new(Wake::new().map_err(|e| format!("eventfd: {e}"))?);
    let signals = subscribe(&conn, wake.clone())?;

    let options: HashMap<&str, Value> = HashMap::from([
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
    let (code, results) = wait_response(&signals, &request, None, CALL_WAIT)?;
    check_code("CreateSession", code)?;
    let path = dict_str(&results, "session_handle")
        .ok_or_else(|| "CreateSession: no session_handle".to_string())?;
    let mut session = Session {
        conn: conn.clone(),
        path: path.clone(),
        signals,
        wake,
        clipboard: false,
    };
    let session_path = zvariant::ObjectPath::try_from(path.as_str())
        .map_err(|e| format!("session handle: {e}"))?;

    let restore = token_file.and_then(load_token);
    let mut options: HashMap<&str, Value> = HashMap::from([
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
    let (code, _) = wait_response(&session.signals, &request, Some(&path), CALL_WAIT)?;
    check_code("SelectDevices", code)?;
    if let Err(e) = clip::portal::request_clipboard(&conn, &session_path) {
        log(&format!("clipboard not requested: {e}"));
    }

    log(if restore.is_some() {
        "starting the remote desktop session with the saved permission"
    } else {
        "starting the remote desktop session: allow it in the dialog your desktop shows"
    });
    let options: HashMap<&str, Value> = HashMap::from([("handle_token", token(4).into())]);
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
    let (code, results) = wait_response(&session.signals, &request, Some(&path), DIALOG_WAIT)
        .inspect_err(|_| {
            let _ = conn.call_method(Some(PORTAL), request.as_str(), Some(REQUEST), "Close", &());
        })?;
    if let Err(e) = check_code("Start", code) {
        if let Some(p) = token_file {
            let _ = forget_token(p);
        }
        return Err(e);
    }
    let started = parse_start(&results);
    if let Some(p) = token_file {
        let saved = match &started.restore_token {
            Some(t) => save_token(p, t),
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

    let none: HashMap<&str, Value> = HashMap::new();
    let reply = conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            "ConnectToEIS",
            &(&session_path, none),
        )
        .map_err(call_err("ConnectToEIS"))?;
    let fd: zvariant::OwnedFd = reply
        .body()
        .deserialize()
        .map_err(|e| format!("ConnectToEIS: {e}"))?;
    session.clipboard = started.clipboard;
    Ok((session, fd.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_file_round_trip_and_rejects_junk() {
        let dir =
            std::env::temp_dir().join(format!("{}-token-test-{}", crate::APP, std::process::id()));
        let path = dir.join("portal-token");
        assert_eq!(load_token(&path), None);
        save_token(&path, "abc-123").unwrap();
        assert_eq!(load_token(&path).as_deref(), Some("abc-123"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(save_token(&path, "has space").is_err());
        assert!(save_token(&path, "").is_err());
        assert_eq!(load_token(&path).as_deref(), Some("abc-123"));
        forget_token(&path).unwrap();
        forget_token(&path).unwrap();
        assert_eq!(load_token(&path), None);
        fs::remove_dir(&dir).unwrap();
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
        d.insert("devices".into(), OwnedValue::from(3u32));
        d.insert("clipboard_enabled".into(), OwnedValue::from(true));
        d.insert(
            "restore_token".into(),
            OwnedValue::try_from(Value::from("tok-1")).unwrap(),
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
}
