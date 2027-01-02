//! An InputCapture session through the xdg desktop portal (GNOME 45 and later).
//!
//! Version 2 of the interface (GNOME 51):
//! 1. `CreateSession2`, then `Clipboard.RequestClipboard` on the new session.
//! 2. `Start` with keyboard and pointer, `persist_mode` 2 and the restore token
//!    saved last time, if any. Without a usable token the desktop shows a
//!    dialog the user has to accept; the answer carries the next token, which
//!    is saved.
//!
//! Version 1 (GNOME 45 to 50) has no restore token and no clipboard:
//! `CreateSession` shows the dialog every time the session is opened.
//!
//! Then, for both: `GetZones`, `SetPointerBarriers` on the edges the client is
//! attached to, `ConnectToEIS` for the libei socket and `Enable`. When the
//! pointer pushes against a barrier the portal sends `Activated` and the libei
//! socket carries the captured input until `Release`.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use proto::bus::{Connection, Messages, timed_out};
use proto::wake::Wake;
use zbus::connection::Builder;
use zbus::message::Sequence;
use zbus::{Message, ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

use crate::Side;
use crate::edge::Rect;

pub(crate) const PORTAL: &str = "org.freedesktop.portal.Desktop";
pub(crate) const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const INPUT_CAPTURE: &str = "org.freedesktop.portal.InputCapture";
pub(crate) const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

const CAP_KEYBOARD: u32 = 1;
const CAP_POINTER: u32 = 2;
pub(crate) const PERSIST_UNTIL_REVOKED: u32 = 2;

/// Longest wait for the reply to a method call. The portal replies before it
/// asks the user: what the user decides comes as a `Response`.
const REPLY_WAIT: Duration = Duration::from_millis(if cfg!(test) { 1000 } else { 5000 });
/// Longest wait for a `Response` that needs no user.
pub(crate) const CALL_WAIT: Duration = Duration::from_secs(10);
/// How long the desktop's dialog may wait for the user.
pub(crate) const DIALOG_WAIT: Duration = Duration::from_secs(300);
const LONGEST_TOKEN: usize = 256;
/// Name used for the D-Bus tokens and the state folder.
const APP: &str = "floe";

pub(crate) type Dict = HashMap<String, OwnedVariant>;

/// `$XDG_STATE_HOME/floe/input-capture-token`, or the same under `~/.local/state`.
pub fn default_token_file() -> Option<PathBuf> {
    state_file("input-capture-token")
}

/// `$XDG_STATE_HOME/floe/<name>`, or the same under `~/.local/state`.
pub(crate) fn state_file(name: &str) -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME")?)
            .join(".local")
            .join("state"),
    };
    Some(base.join(APP).join(name))
}

pub(crate) fn load_token(path: &Path) -> Option<String> {
    parse_token(&fs::read_to_string(path).ok()?)
}

fn parse_token(s: &str) -> Option<String> {
    let t = s.trim();
    let plausible =
        !t.is_empty() && t.len() <= LONGEST_TOKEN && t.bytes().all(|b| b.is_ascii_graphic());
    plausible.then(|| t.to_owned())
}

/// Writes `token` to `path`, readable by the user only.
pub(crate) fn save_token(path: &Path, token: &str) -> io::Result<()> {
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

pub(crate) fn forget_token(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

pub(crate) fn dict_str(d: &Dict, key: &str) -> Option<String> {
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

pub(crate) fn dict_u32(d: &Dict, key: &str) -> Option<u32> {
    match &**d.get(key)? {
        Variant::U32(v) => Some(*v),
        _ => None,
    }
}

fn dict_point(d: &Dict, key: &str) -> Option<(f64, f64)> {
    let Variant::Structure(s) = &**d.get(key)? else {
        return None;
    };
    match s.fields() {
        [Variant::F64(x), Variant::F64(y)] => Some((*x, *y)),
        _ => None,
    }
}

/// `zones` of a `GetZones` answer as rectangles; entries of the wrong shape are skipped.
fn dict_zones(d: &Dict, key: &str) -> Vec<Rect> {
    let Some(Variant::Array(a)) = d.get(key).map(|v| &**v) else {
        return Vec::new();
    };
    a.iter()
        .filter_map(|v| match v {
            Variant::Structure(s) => match s.fields() {
                [
                    Variant::U32(w),
                    Variant::U32(h),
                    Variant::I32(x),
                    Variant::I32(y),
                ] => Some(Rect {
                    left: *x,
                    top: *y,
                    right: x.saturating_add(*w as i32),
                    bottom: y.saturating_add(*h as i32),
                }),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn dict_u32_list(d: &Dict, key: &str) -> Vec<u32> {
    let Some(Variant::Array(a)) = d.get(key).map(|v| &**v) else {
        return Vec::new();
    };
    a.iter()
        .filter_map(|v| match v {
            Variant::U32(n) => Some(*n),
            _ => None,
        })
        .collect()
}

/// How a step the user cancelled in the portal's dialog fails.
const CANCELLED: &str = "cancelled by the user";

/// A `Response` code: 0 carried out, 1 cancelled by the user, else ended some
/// other way.
pub(crate) fn check_code(step: &str, code: u32) -> Result<(), String> {
    match code {
        0 => Ok(()),
        1 => Err(format!("{step}: {CANCELLED}")),
        c => Err(format!("{step}: the portal ended the request ({c})")),
    }
}

/// Whether `err`, from [`Portal::open`], says the user refused in the
/// portal's dialog.
pub fn cancelled(err: &str) -> bool {
    err.ends_with(CANCELLED)
}

/// How everything fails once the portal closed the session: the user ended
/// it (GNOME's indicator in the top bar), or the desktop did.
pub(crate) const CLOSED: &str = "the portal closed the input capture session";

/// How a try fails when the portal does not even reply to its first call.
const NO_REPLY: &str = "the desktop portal does not answer";

/// How a try fails after [`Attempt::cancel`].
const CALLED_OFF: &str = "called off";

/// How often a wait for the portal looks for [`Attempt::cancel`].
const CANCEL_POLL: Duration = Duration::from_millis(100);

/// One try to open a session, shared with who may call it off.
#[derive(Debug, Default)]
pub(crate) struct Attempt {
    asked: AtomicBool,
    cancelled: Mutex<bool>,
}

impl Attempt {
    /// The step that may show the desktop's dialog begins.
    pub fn asking(&self) {
        self.asked.store(true, Ordering::Release);
    }

    /// Whether the dialog may have been shown.
    pub fn asked(&self) -> bool {
        self.asked.load(Ordering::Acquire)
    }

    /// Calls the try off: its request is closed, dialog and all, and it
    /// fails soon. From now on it leaves the restore token alone, which may
    /// be that of a later one.
    pub fn cancel(&self) {
        *crate::lock(&self.cancelled) = true;
    }

    pub fn cancelled(&self) -> bool {
        *crate::lock(&self.cancelled)
    }

    /// Runs `f`, which writes or removes the restore token, unless called
    /// off.
    fn with_token(&self, f: impl FnOnce()) {
        let cancelled = crate::lock(&self.cancelled);
        if !*cancelled {
            f();
        }
    }
}

/// A pointer barrier on the edge of one zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Barrier {
    /// Non-zero id the portal reports in `Activated`.
    pub id: u32,
    /// The zone (monitor) whose edge it lies on.
    pub zone: Rect,
    /// x1, y1, x2, y2 as `SetPointerBarriers` takes them.
    pub position: (i32, i32, i32, i32),
}

/// Barriers on the `side` border of the desktop: on the matching edge of every
/// zone that reaches the bounding box of all zones on that side. A vertical
/// barrier sits at the zone's x (left) or x + width (right) and spans its
/// height inclusive; a horizontal one likewise.
pub fn barriers_for(side: Side, zones: &[Rect]) -> Vec<Barrier> {
    let Some(first) = zones.first() else {
        return Vec::new();
    };
    let desk = zones.iter().fold(*first, |a, z| Rect {
        left: a.left.min(z.left),
        top: a.top.min(z.top),
        right: a.right.max(z.right),
        bottom: a.bottom.max(z.bottom),
    });
    let mut out = Vec::new();
    for z in zones.iter().filter(|z| z.width() > 0 && z.height() > 0) {
        let position = match side {
            Side::Left if z.left == desk.left => (z.left, z.top, z.left, z.bottom - 1),
            Side::Right if z.right == desk.right => (z.right, z.top, z.right, z.bottom - 1),
            Side::Top if z.top == desk.top => (z.left, z.top, z.right - 1, z.top),
            Side::Bottom if z.bottom == desk.bottom => (z.left, z.bottom, z.right - 1, z.bottom),
            _ => continue,
        };
        out.push(Barrier {
            id: out.len() as u32 + 1,
            zone: *z,
            position,
        });
    }
    out
}

/// What the portal says about the session after it started.
#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    /// The pointer hit a barrier: input now goes to the libei socket.
    Activated {
        id: Option<u32>,
        cursor: Option<(f64, f64)>,
        barrier: Option<u32>,
    },
    /// Capturing stopped (after `Release` or on the compositor's own accord).
    Deactivated { id: Option<u32> },
    /// The session was disabled; barriers and `Enable` are needed again.
    Disabled,
    /// The monitors changed; zones and barriers are needed again.
    ZonesChanged,
    /// The portal closed the session.
    Closed,
}

enum Raw {
    Response {
        path: String,
        code: u32,
        results: Dict,
    },
    Session {
        path: String,
        signal: Signal,
        /// Where it came among all that the bus brought.
        at: Sequence,
    },
}

fn parse_signal(member: &str, options: &Dict) -> Option<Signal> {
    Some(match member {
        "Activated" => Signal::Activated {
            id: dict_u32(options, "activation_id"),
            cursor: dict_point(options, "cursor_position"),
            barrier: dict_u32(options, "barrier_id"),
        },
        "Deactivated" => Signal::Deactivated {
            id: dict_u32(options, "activation_id"),
        },
        "Disabled" => Signal::Disabled,
        "ZonesChanged" => Signal::ZonesChanged,
        _ => return None,
    })
}

fn raw_of(msg: &Message) -> Option<Raw> {
    let h = msg.header();
    let iface = h.interface()?.as_str();
    let member = h.member()?.as_str();
    Some(match (iface, member) {
        (REQUEST, "Response") => {
            let (code, results): (u32, Dict) = msg.body().deserialize().ok()?;
            Raw::Response {
                path: h.path()?.to_string(),
                code,
                results,
            }
        }
        (SESSION, "Closed") => Raw::Session {
            path: h.path()?.to_string(),
            signal: Signal::Closed,
            at: msg.recv_position(),
        },
        (INPUT_CAPTURE, _) => {
            let (path, options): (OwnedObjectPath, Dict) = msg.body().deserialize().ok()?;
            Raw::Session {
                path: path.to_string(),
                signal: parse_signal(member, &options)?,
                at: msg.recv_position(),
            }
        }
        _ => return None,
    })
}

/// The portal's signals, read on a thread of their own; `wake` is woken after
/// each one and when the bus connection ends.
fn subscribe(conn: &Connection, wake: Arc<Wake>) -> Result<Receiver<Raw>, String> {
    let iter = Messages::signals_of(conn, PORTAL, PORTAL_PATH, 256).map_err(|e| {
        if timed_out(&e) {
            NO_REPLY.into()
        } else {
            e.to_string()
        }
    })?;
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("portal-signals".into())
        .spawn(move || {
            for m in iter {
                let Ok(m) = m else { break };
                if let Some(s) = raw_of(&m) {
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

pub(crate) fn request_of(reply: Message) -> Result<String, String> {
    let path: OwnedObjectPath = reply
        .body()
        .deserialize()
        .map_err(|e| format!("request handle: {e}"))?;
    Ok(path.to_string())
}

pub(crate) fn call_err(method: &str) -> impl Fn(zbus::Error) -> String + '_ {
    move |e| match e {
        zbus::Error::MethodError(name, text, _) => {
            format!("{method}: {name}: {}", text.unwrap_or_default())
        }
        e => format!("{method}: {e}"),
    }
}

/// What to do on a desktop whose portal cannot give Floe the input.
const TOO_OLD_HINT: &str = "log in with an X11 session instead (\"Ubuntu on Xorg\" on \
     Ubuntu's login screen) or use a newer desktop";

/// The InputCapture portal's `version` property, or why the desktop cannot
/// run a Floe server on Wayland when there is none (GNOME 44 and older, such
/// as GNOME 42 on Ubuntu 22.04).
fn check_version(version: Result<u32, String>) -> Result<u32, String> {
    version.map_err(|e| {
        format!(
            "the desktop has no input capture portal ({e}): this desktop is too old for a \
             Floe server on Wayland; {TOO_OLD_HINT}"
        )
    })
}

/// An open InputCapture session. Dropping it closes the session, which also
/// ends any capture still active.
pub struct Portal {
    conn: Connection,
    path: String,
    version: u32,
    signals: Receiver<Raw>,
    /// Woken after each signal; see [`Portal::waker`].
    wake: Arc<Wake>,
    /// Session signals that came while waiting for a `Response`.
    early: VecDeque<Signal>,
    /// Where the answer to the last `Enable` came (see [`Portal::enable`]).
    enabled_at: Option<Sequence>,
    /// The barriers last set, and their zone set (see [`Portal::take_down`]).
    set: Option<(Vec<Barrier>, u32)>,
    clipboard: bool,
    tokens: u32,
    attempt: Arc<Attempt>,
}

impl Portal {
    /// Opens a session with keyboard and pointer; may wait for the user.
    /// `log` gets one line per step that may need the user.
    pub fn open(
        token_file: Option<&Path>,
        attempt: Arc<Attempt>,
        log: impl Fn(&str),
    ) -> Result<Portal, String> {
        Portal::open_on(Builder::session(), token_file, attempt, log)
    }

    fn open_on(
        bus: Builder<'_>,
        token_file: Option<&Path>,
        attempt: Arc<Attempt>,
        log: impl Fn(&str),
    ) -> Result<Portal, String> {
        let conn = Connection::open(bus.method_timeout(REPLY_WAIT))
            .map_err(|e| format!("session bus: {e}"))?;
        let wake = Arc::new(Wake::new().map_err(|e| format!("eventfd: {e}"))?);
        let signals = subscribe(&conn, wake.clone())?;
        // From here on the connection is closed however this ends, and with
        // it a session the portal opens only after it was given up on.
        let mut portal = Portal {
            conn,
            path: String::new(),
            version: 0,
            signals,
            wake,
            early: VecDeque::new(),
            enabled_at: None,
            set: None,
            clipboard: false,
            tokens: 0,
            attempt,
        };
        // Before anything that shows a dialog.
        let asked = portal.conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(PROPERTIES),
            "Get",
            &(INPUT_CAPTURE, "version"),
        );
        let version = match asked {
            Err(e) if timed_out(&e) => return Err(NO_REPLY.into()),
            asked => check_version(asked.map_err(|e| e.to_string()).and_then(|r| {
                let v: OwnedVariant = r.body().deserialize().map_err(|e| e.to_string())?;
                u32::try_from(v).map_err(|e| e.to_string())
            }))?,
        };
        portal.version = version;
        if version >= 2 {
            portal.start_v2(token_file, &log)?;
        } else {
            log(&format!(
                "input capture portal version {version}: the desktop asks for permission every \
                 time the server starts (no restore token before version 2)"
            ));
            portal.create_v1(&log)?;
        }
        Ok(portal)
    }

    fn token(&mut self) -> String {
        self.tokens += 1;
        format!("{APP}_{}_{}", std::process::id(), self.tokens)
    }

    fn session_path(&self) -> ObjectPath<'_> {
        ObjectPath::try_from(self.path.as_str()).expect("checked when the session opened")
    }

    fn set_path(&mut self, path: String) -> Result<(), String> {
        ObjectPath::try_from(path.as_str()).map_err(|e| format!("session handle: {e}"))?;
        self.path = path;
        Ok(())
    }

    /// Waits for the `Response` of `request`; session signals seen meanwhile are kept.
    fn wait_response(&mut self, request: &str, wait: Duration) -> Result<(u32, Dict), String> {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.signals.recv_timeout(left.min(CANCEL_POLL)) {
                Ok(Raw::Response {
                    path,
                    code,
                    results,
                }) if path == request => return Ok((code, results)),
                Ok(Raw::Session { path, signal, at }) if path == self.path => {
                    if self.outdated(&signal, at) {
                        continue;
                    }
                    let closed = signal == Signal::Closed;
                    // Kept also for the thread that runs the session: it is over.
                    self.early.push_back(signal);
                    if closed {
                        return Err(CLOSED.into());
                    }
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {
                    let cancelled = self.attempt.cancelled();
                    if !cancelled && Instant::now() < deadline {
                        continue;
                    }
                    let _ =
                        self.conn
                            .call_method(Some(PORTAL), request, Some(REQUEST), "Close", &());
                    return Err(if cancelled {
                        CALLED_OFF.into()
                    } else {
                        "no answer from the portal".into()
                    });
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("session bus connection lost".into());
                }
            }
        }
    }

    /// Waits for the result of a method that answered with a Request handle.
    fn finish(
        &mut self,
        method: &str,
        reply: zbus::Result<Message>,
        wait: Duration,
    ) -> Result<Dict, String> {
        let request = request_of(reply.map_err(call_err(method))?)?;
        let (code, results) = self.wait_response(&request, wait)?;
        check_code(method, code)?;
        Ok(results)
    }

    /// Before the call that may show the desktop's dialog: none once the try
    /// was called off.
    fn ask(&self) -> Result<(), String> {
        if self.attempt.cancelled() {
            return Err(CALLED_OFF.into());
        }
        self.attempt.asking();
        Ok(())
    }

    fn create_v1(&mut self, log: &impl Fn(&str)) -> Result<(), String> {
        let (handle, session) = (self.token(), self.token());
        let options: HashMap<&str, Variant> = HashMap::from([
            ("handle_token", handle.into()),
            ("session_handle_token", session.into()),
            ("capabilities", (CAP_KEYBOARD | CAP_POINTER).into()),
        ]);
        log("opening the input capture session: allow it in the dialog your desktop shows");
        self.ask()?;
        let reply = self.conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(INPUT_CAPTURE),
            "CreateSession",
            &("", options),
        );
        let results = self.finish("CreateSession", reply, DIALOG_WAIT)?;
        let path = dict_str(&results, "session_handle")
            .ok_or_else(|| "CreateSession: no session_handle".to_string())?;
        self.set_path(path)?;
        check_capabilities(dict_u32(&results, "capabilities").unwrap_or(0))
    }

    fn start_v2(&mut self, token_file: Option<&Path>, log: &impl Fn(&str)) -> Result<(), String> {
        let session = self.token();
        let options: HashMap<&str, Variant> =
            HashMap::from([("session_handle_token", session.into())]);
        let reply = self
            .conn
            .call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(INPUT_CAPTURE),
                "CreateSession2",
                &(options,),
            )
            .map_err(call_err("CreateSession2"))?;
        let results: Dict = reply
            .body()
            .deserialize()
            .map_err(|e| format!("CreateSession2: {e}"))?;
        let path = dict_str(&results, "session_handle")
            .ok_or_else(|| "CreateSession2: no session_handle".to_string())?;
        self.set_path(path)?;
        if let Err(e) = clip::portal::request_clipboard(&self.conn, &self.session_path()) {
            log(&format!("clipboard not requested: {e}"));
        }

        let restore = token_file.and_then(load_token);
        let handle = self.token();
        let mut options: HashMap<&str, Variant> = HashMap::from([
            ("handle_token", handle.into()),
            ("capabilities", (CAP_KEYBOARD | CAP_POINTER).into()),
            ("persist_mode", PERSIST_UNTIL_REVOKED.into()),
        ]);
        if let Some(t) = &restore {
            options.insert("restore_token", t.as_str().into());
        }
        log(if restore.is_some() {
            "starting the input capture session with the saved permission"
        } else {
            "starting the input capture session: allow it in the dialog your desktop shows"
        });
        // With a token too: the desktop asks when it no longer takes it.
        self.ask()?;
        let reply = self.conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(INPUT_CAPTURE),
            "Start",
            &(self.session_path(), "", options),
        );
        let started = self.finish("Start", reply, DIALOG_WAIT);
        let attempt = self.attempt.clone();
        let results = match started {
            Ok(r) => r,
            Err(e) => {
                if let Some(p) = token_file {
                    attempt.with_token(|| {
                        let _ = forget_token(p);
                    });
                }
                return Err(e);
            }
        };
        if let Some(p) = token_file {
            attempt.with_token(|| {
                let token = dict_str(&results, "restore_token").and_then(|t| parse_token(&t));
                let saved = match token {
                    Some(t) => save_token(p, &t),
                    None => {
                        log(
                            "the portal gave no restore token: the desktop will ask again next time",
                        );
                        forget_token(p)
                    }
                };
                if let Err(e) = saved {
                    log(&format!("restore token {}: {e}", p.display()));
                }
            });
        }
        self.clipboard = dict_bool(&results, "clipboard_enabled").unwrap_or(false);
        let caps = dict_u32(&results, "capabilities").unwrap_or(0);
        if let Err(e) = check_capabilities(caps) {
            if let Some(p) = token_file {
                attempt.with_token(|| {
                    let _ = forget_token(p);
                });
            }
            return Err(e);
        }
        Ok(())
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    /// The connection that created the session; the portal accepts clipboard
    /// calls for this session only from it.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn path(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(self.path.as_str()).expect("checked when the session opened")
    }

    /// Whether `Start` granted clipboard access (version 2 only).
    pub fn clipboard_enabled(&self) -> bool {
        self.clipboard
    }

    /// The monitors as zones, and the zone set the barriers have to name.
    pub fn zones(&mut self) -> Result<(Vec<Rect>, u32), String> {
        let handle = self.token();
        let options: HashMap<&str, Variant> = HashMap::from([("handle_token", handle.into())]);
        let reply = self.conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(INPUT_CAPTURE),
            "GetZones",
            &(self.session_path(), options),
        );
        let results = self.finish("GetZones", reply, CALL_WAIT)?;
        // What the portal said of the zones before this answer is in it. The
        // KDE portal says it once for every `GetZones` there was.
        self.early.retain(|s| *s != Signal::ZonesChanged);
        let zone_set =
            dict_u32(&results, "zone_set").ok_or_else(|| "GetZones: no zone_set".to_string())?;
        Ok((dict_zones(&results, "zones"), zone_set))
    }

    /// Replaces the barriers; returns the ids the portal refused.
    pub fn set_barriers(
        &mut self,
        barriers: &[Barrier],
        zone_set: u32,
    ) -> Result<Vec<u32>, String> {
        let handle = self.token();
        let options: HashMap<&str, Variant> = HashMap::from([("handle_token", handle.into())]);
        let list: Vec<HashMap<&str, Variant>> = barriers
            .iter()
            .map(|b| {
                HashMap::from([
                    ("barrier_id", Variant::from(b.id)),
                    ("position", Variant::from(b.position)),
                ])
            })
            .collect();
        let reply = self.conn.call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(INPUT_CAPTURE),
            "SetPointerBarriers",
            &(self.session_path(), options, list, zone_set),
        );
        let results = self.finish("SetPointerBarriers", reply, CALL_WAIT)?;
        self.set = Some((barriers.to_vec(), zone_set));
        Ok(dict_u32_list(&results, "failed_barriers"))
    }

    /// The libei socket that carries captured input.
    pub fn connect_to_eis(&self) -> Result<OwnedFd, String> {
        let none: HashMap<&str, Variant> = HashMap::new();
        let reply = self
            .conn
            .call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(INPUT_CAPTURE),
                "ConnectToEIS",
                &(self.session_path(), none),
            )
            .map_err(call_err("ConnectToEIS"))?;
        let fd: zbus::OwnedFd = reply
            .body()
            .deserialize()
            .map_err(|e| format!("ConnectToEIS: {e}"))?;
        Ok(fd.into())
    }

    fn simple(&self, method: &str, options: HashMap<&str, Variant>) -> Result<Message, String> {
        self.conn
            .call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some(INPUT_CAPTURE),
                method,
                &(self.session_path(), options),
            )
            .map_err(call_err(method))
    }

    /// Puts the barriers up. A `Disabled` from before the portal answered
    /// this is not told: the session was enabled after it. The KDE portal
    /// takes the capture down to set the barriers of a session that is
    /// enabled, which the desktop says `Disabled` of: barriers placed again
    /// for that were taken down the same way, and so on without end.
    pub fn enable(&mut self) -> Result<(), String> {
        let answer = self.simple("Enable", HashMap::new())?;
        self.enabled_at = Some(answer.recv_position());
        self.early.retain(|s| *s != Signal::Disabled);
        Ok(())
    }

    /// Whether the session signal that came at `at` is a `Disabled` from
    /// before the session was last enabled.
    fn outdated(&self, signal: &Signal, at: Sequence) -> bool {
        *signal == Signal::Disabled && self.enabled_at.is_some_and(|e| at < e)
    }

    pub fn disable(&self) -> Result<(), String> {
        self.simple("Disable", HashMap::new()).map(drop)
    }

    /// Takes the barriers down. At `Disable` the KDE portal has KWin enable
    /// the capture anew: the barriers stayed up, and the cursor that came to
    /// one was caught, with the keyboard, and nothing said of it. To set
    /// barriers it does take the capture down, so the ones there were are set
    /// again.
    pub fn take_down(&mut self) -> Result<(), String> {
        self.disable()?;
        let Some((barriers, zone_set)) = self.set.clone() else {
            return Ok(());
        };
        if self.set_barriers(&barriers, zone_set).is_ok() {
            return Ok(());
        }
        // The monitors changed just now: it takes barriers with the number
        // of the zones there are only.
        let (_, zone_set) = self.zones()?;
        self.set_barriers(&barriers, zone_set).map(drop)
    }

    /// Ends the capture `id` and puts the pointer at `cursor` (zone coordinates).
    pub fn release(&self, id: Option<u32>, cursor: Option<(f64, f64)>) -> Result<(), String> {
        let mut options: HashMap<&str, Variant> = HashMap::new();
        if let Some(id) = id {
            options.insert("activation_id", id.into());
        }
        if let Some(c) = cursor {
            options.insert("cursor_position", Variant::from(c));
        }
        self.simple("Release", options).map(drop)
    }

    /// Woken after each signal from the portal and when the bus connection
    /// ends, for a thread that waits on other things too. Others may wake it
    /// as well; [`next_signal`](Portal::next_signal) with no wait tells what
    /// came.
    pub fn waker(&self) -> Arc<Wake> {
        self.wake.clone()
    }

    /// The next session signal, waiting at most `wait`. `Err` once the bus
    /// connection is gone.
    pub fn next_signal(&mut self, wait: Duration) -> Result<Option<Signal>, String> {
        if let Some(s) = self.early.pop_front() {
            return Ok(Some(s));
        }
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.signals.recv_timeout(left) {
                Ok(Raw::Session { path, signal, at }) if path == self.path => {
                    if !self.outdated(&signal, at) {
                        return Ok(Some(signal));
                    }
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("session bus connection lost".into());
                }
            }
        }
    }
}

fn check_capabilities(caps: u32) -> Result<(), String> {
    let want = CAP_KEYBOARD | CAP_POINTER;
    if caps & want != want {
        return Err(format!(
            "the session was granted capabilities {caps:#x}, keyboard and pointer are needed"
        ));
    }
    Ok(())
}

impl Drop for Portal {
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

#[cfg(test)]
mod tests {
    use super::*;
    use proto::bus::block_on;
    use zbus::message::Type;

    #[test]
    fn no_input_capture_portal_says_what_to_do() {
        assert_eq!(check_version(Ok(1)), Ok(1));
        assert_eq!(check_version(Ok(2)), Ok(2));
        let e = check_version(Err(
            "org.freedesktop.DBus.Error.InvalidArgs: No such interface".into(),
        ))
        .unwrap_err();
        assert!(
            e.starts_with("the desktop has no input capture portal (org."),
            "{e}"
        );
        assert!(e.contains("too old for a Floe server on Wayland"), "{e}");
        assert!(e.contains("Ubuntu on Xorg"), "{e}");
    }

    #[test]
    fn a_try_called_off_leaves_the_restore_token_alone() {
        let a = Attempt::default();
        let mut ran = 0;
        a.with_token(|| ran += 1);
        assert_eq!(ran, 1);
        a.cancel();
        a.with_token(|| ran += 1);
        assert_eq!(ran, 1);
    }

    /// Runs on a bus of its own with a portal that shows its dialog and never
    /// answers, so run it alone:
    /// `cargo test -p server --lib -- --ignored on_a_real_bus`.
    #[test]
    #[ignore = "needs dbus-daemon"]
    fn on_a_real_bus_a_try_called_off_closes_its_request() {
        use std::io::{BufRead, BufReader};
        let mut daemon = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        // SAFETY: run alone, no other thread reads the environment now.
        unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", address.trim()) };
        let bus = Connection::session().unwrap();
        block_on(bus.inner().request_name(PORTAL)).unwrap();
        let request = "/org/freedesktop/portal/desktop/request/1";
        let (told, calls) = mpsc::channel();
        let served = bus.clone();
        thread::spawn(move || {
            for m in Messages::all(&served.clone()).flatten() {
                let h = m.header();
                if h.message_type() != Type::MethodCall {
                    continue;
                }
                let member = h.member().unwrap().to_string();
                let path = |p: &str| OwnedObjectPath::try_from(p).unwrap();
                let _ = match member.as_str() {
                    "Get" => block_on(served.inner().reply(&h, &Variant::from(2u32))),
                    "CreateSession2" => {
                        let d = HashMap::from([(
                            "session_handle",
                            Variant::from("/org/freedesktop/portal/desktop/session/1"),
                        )]);
                        block_on(served.inner().reply(&h, &d))
                    }
                    "Start" => block_on(served.inner().reply(&h, &path(request))),
                    _ => block_on(served.inner().reply(&h, &())),
                };
                let at = h.path().map(|p| p.to_string()).unwrap_or_default();
                if told.send((member, at)).is_err() {
                    return;
                }
            }
        });
        let called = |name: &str| loop {
            let (member, at) = calls.recv_timeout(Duration::from_secs(5)).unwrap();
            if member == name {
                return at;
            }
        };

        let token = std::env::temp_dir().join(format!("floe-test-token-{}", std::process::id()));
        save_token(&token, "old").unwrap();
        let attempt = Arc::new(Attempt::default());
        let opening = {
            let (attempt, token) = (attempt.clone(), token.clone());
            thread::spawn(move || Portal::open(Some(&token), attempt, |_| {}).err())
        };
        called("Start");
        assert!(attempt.asked());
        // The next server got a token of its own.
        save_token(&token, "new").unwrap();
        let t = Instant::now();
        attempt.cancel();
        assert_eq!(called("Close"), request);
        assert_eq!(opening.join().unwrap().as_deref(), Some("called off"));
        println!("over {:?} after it was called off", t.elapsed());
        assert!(t.elapsed() < Duration::from_secs(1));
        assert_eq!(load_token(&token).as_deref(), Some("new"));

        // Called off before the dialog: it does not come up.
        let attempt = Arc::new(Attempt::default());
        attempt.cancel();
        let failed = Portal::open(Some(&token), attempt.clone(), |_| {}).err();
        assert_eq!(failed.as_deref(), Some("called off"));
        assert!(!attempt.asked());
        bus.call_method(Some(PORTAL), "/end", None::<&str>, "End", &())
            .unwrap();
        loop {
            let (member, _) = calls.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_ne!(member, "Start");
            if member == "End" {
                break;
            }
        }
        forget_token(&token).unwrap();
        daemon.kill().unwrap();
        daemon.wait().unwrap();
    }

    #[test]
    fn a_cancelled_dialog_is_told_apart_from_a_broken_portal() {
        assert_eq!(check_code("Start", 0), Ok(()));
        assert!(cancelled(&check_code("Start", 1).unwrap_err()));
        let broke = check_code("CreateSession", 2).unwrap_err();
        assert_eq!(broke, "CreateSession: the portal ended the request (2)");
        assert!(!cancelled(&broke));
        assert!(!cancelled("no answer from the portal"));
    }

    fn rect(left: i32, top: i32, w: i32, h: i32) -> Rect {
        Rect {
            left,
            top,
            right: left + w,
            bottom: top + h,
        }
    }

    #[test]
    fn barriers_sit_on_the_outer_edge_of_the_desktop() {
        let one = [rect(0, 0, 1024, 768)];
        assert_eq!(
            barriers_for(Side::Right, &one),
            [Barrier {
                id: 1,
                zone: one[0],
                position: (1024, 0, 1024, 767)
            }]
        );
        assert_eq!(barriers_for(Side::Left, &one)[0].position, (0, 0, 0, 767));
        assert_eq!(barriers_for(Side::Top, &one)[0].position, (0, 0, 1023, 0));
        assert_eq!(
            barriers_for(Side::Bottom, &one)[0].position,
            (0, 768, 1023, 768)
        );

        // Two monitors side by side, the right one taller and higher.
        let two = [rect(0, 0, 1920, 1080), rect(1920, -200, 1280, 1440)];
        let right = barriers_for(Side::Right, &two);
        assert_eq!(right.len(), 1);
        assert_eq!(right[0].zone, two[1]);
        assert_eq!(right[0].position, (3200, -200, 3200, 1239));
        let left = barriers_for(Side::Left, &two);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].position, (0, 0, 0, 1079));
        let top = barriers_for(Side::Top, &two);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].position, (1920, -200, 3199, -200));
        let bottom = barriers_for(Side::Bottom, &two);
        assert_eq!(bottom.len(), 1);
        assert_eq!(bottom[0].position, (1920, 1240, 3199, 1240));

        // Two monitors of equal height: both have a top edge on the border.
        let even = [rect(0, 0, 1920, 1080), rect(1920, 0, 1920, 1080)];
        let top = barriers_for(Side::Top, &even);
        assert_eq!(
            top.iter().map(|b| (b.id, b.position)).collect::<Vec<_>>(),
            [(1, (0, 0, 1919, 0)), (2, (1920, 0, 3839, 0))]
        );
        assert!(barriers_for(Side::Right, &[]).is_empty());
        assert!(barriers_for(Side::Right, &[rect(0, 0, 0, 10)]).is_empty());
    }

    #[test]
    fn signals_and_zones_are_read_from_the_portal_dicts() {
        let mut d = Dict::new();
        d.insert("activation_id".into(), OwnedVariant::from(7u32));
        d.insert("barrier_id".into(), OwnedVariant::from(2u32));
        d.insert(
            "cursor_position".into(),
            OwnedVariant::try_from(Variant::from((1024.0f64, 400.5f64))).unwrap(),
        );
        assert_eq!(
            parse_signal("Activated", &d),
            Some(Signal::Activated {
                id: Some(7),
                cursor: Some((1024.0, 400.5)),
                barrier: Some(2)
            })
        );
        assert_eq!(
            parse_signal("Deactivated", &d),
            Some(Signal::Deactivated { id: Some(7) })
        );
        assert_eq!(
            parse_signal("Disabled", &Dict::new()),
            Some(Signal::Disabled)
        );
        assert_eq!(parse_signal("Other", &d), None);

        let mut z = Dict::new();
        z.insert(
            "zones".into(),
            OwnedVariant::try_from(Variant::from(vec![
                (1024u32, 768u32, 0i32, 0i32),
                (800, 600, 1024, -100),
            ]))
            .unwrap(),
        );
        z.insert(
            "failed_barriers".into(),
            OwnedVariant::try_from(Variant::from(vec![3u32])).unwrap(),
        );
        assert_eq!(
            dict_zones(&z, "zones"),
            [rect(0, 0, 1024, 768), rect(1024, -100, 800, 600)]
        );
        assert_eq!(dict_u32_list(&z, "failed_barriers"), [3]);
        assert!(dict_zones(&z, "missing").is_empty());
    }

    #[test]
    fn token_file_round_trip_and_rejects_junk() {
        let dir = std::env::temp_dir().join(format!("{APP}-ic-token-test-{}", std::process::id()));
        let path = dir.join("input-capture-token");
        assert_eq!(load_token(&path), None);
        save_token(&path, "abc-123").unwrap();
        assert_eq!(load_token(&path).as_deref(), Some("abc-123"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(save_token(&path, "has space").is_err());
        assert_eq!(load_token(&path).as_deref(), Some("abc-123"));
        forget_token(&path).unwrap();
        forget_token(&path).unwrap();
        assert_eq!(load_token(&path), None);
        fs::remove_dir(&dir).unwrap();
    }

    /// A desktop portal on a bus of its own that takes calls and does not
    /// answer those of `mute`.
    struct MutePortal {
        daemon: std::process::Child,
        address: String,
        bus: Connection,
        /// The members called, with who called.
        calls: Receiver<(String, String)>,
        /// The number of its zones now: barriers with another are refused.
        zone_set: Arc<std::sync::atomic::AtomicU32>,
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
            let zone_set = Arc::new(std::sync::atomic::AtomicU32::new(7));
            let zone_now = zone_set.clone();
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
                        "CreateSession2" => {
                            let d = HashMap::from([("session_handle", session.as_str())]);
                            let d: HashMap<_, _> =
                                d.into_iter().map(|(k, v)| (k, Variant::from(v))).collect();
                            block_on(c.reply(&h, &d))
                        }
                        "Start" => block_on(c.reply(&h, &request)),
                        // As the KDE portal: the zones changed, said before
                        // the answer that has them.
                        "GetZones" => {
                            let r = block_on(c.reply(&h, &request));
                            said(c, "ZonesChanged");
                            let zones = Variant::from(vec![(1920u32, 1080u32, 0i32, 0i32)]);
                            let results = HashMap::from([
                                ("zone_set", Variant::from(zone_now.load(Ordering::Relaxed))),
                                ("zones", zones),
                            ]);
                            let to = None::<zbus::names::BusName>;
                            let _ = block_on(c.emit_signal(
                                to,
                                &request,
                                REQUEST,
                                "Response",
                                &(0u32, results),
                            ));
                            r
                        }
                        "SetPointerBarriers" => {
                            let r = block_on(c.reply(&h, &request));
                            type Call = (OwnedObjectPath, Dict, Vec<Dict>, u32);
                            let (.., of): Call = m.body().deserialize().unwrap();
                            let code = u32::from(of != zone_now.load(Ordering::Relaxed)) * 2;
                            let none = Variant::from(Vec::<u32>::new());
                            let results = HashMap::from([("failed_barriers", none)]);
                            let to = None::<zbus::names::BusName>;
                            let _ = block_on(c.emit_signal(
                                to,
                                &request,
                                REQUEST,
                                "Response",
                                &(code, results),
                            ));
                            r
                        }
                        // And the capture it took down, said before the
                        // answer that it is up.
                        "Enable" => {
                            said(c, "Disabled");
                            block_on(c.reply(&h, &()))
                        }
                        _ => block_on(c.reply(&h, &())),
                    };
                    let wait = match member.as_str() {
                        "Start" => dialog,
                        _ => None,
                    };
                    let Some(wait) = wait else { continue };
                    let results = HashMap::from([
                        ("session_handle", Variant::from(session)),
                        ("capabilities", Variant::from(3u32)),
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
                zone_set,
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

    /// The portal on `c` says `member` of its session.
    fn said(c: &zbus::Connection, member: &str) {
        let session = OwnedObjectPath::try_from(format!("{PORTAL_PATH}/session/1")).unwrap();
        let to = None::<zbus::names::BusName>;
        let options = HashMap::<&str, Variant>::new();
        block_on(c.emit_signal(to, PORTAL_PATH, INPUT_CAPTURE, member, &(session, options)))
            .unwrap();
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

    #[test]
    fn a_session_the_portal_does_not_answer_for_is_given_up_on_and_closed() {
        let Some(portal) = MutePortal::start(&["CreateSession2"], None) else {
            return;
        };
        let address = portal.address.clone();
        let failed = soon(move || {
            let bus = Builder::address(address.as_str());
            Portal::open_on(bus, None, Arc::default(), |_| {}).err()
        });
        assert!(failed.unwrap().starts_with("CreateSession2: "));
        // One it opens after all goes with its caller.
        assert!(portal.sees_end_of(&portal.called("CreateSession2")));

        let Some(portal) = MutePortal::start(&["Get"], None) else {
            return;
        };
        let address = portal.address.clone();
        let failed = soon(move || {
            let bus = Builder::address(address.as_str());
            Portal::open_on(bus, None, Arc::default(), |_| {}).err()
        });
        assert_eq!(failed.as_deref(), Some(NO_REPLY));
    }

    /// With a monitor of a KDE server gone, the barriers were placed again
    /// hundreds of times a second for as long as it ran: for the `Disabled`
    /// that came of placing them. And its portal says `ZonesChanged` once
    /// for every time the zones were asked for.
    #[test]
    fn what_the_portal_said_before_its_answer_is_not_told_after_it() {
        let Some(portal) = MutePortal::start(&[], Some(Duration::ZERO)) else {
            return;
        };
        let address = portal.address.clone();
        let mut opened = soon(move || {
            let bus = Builder::address(address.as_str());
            Portal::open_on(bus, None, Arc::default(), |_| {})
        })
        .unwrap();
        let none = Duration::from_millis(300);
        let some = Duration::from_secs(5);
        assert_eq!(opened.zones().unwrap().1, 7);
        assert_eq!(opened.next_signal(none), Ok(None));
        opened.enable().unwrap();
        assert_eq!(opened.next_signal(none), Ok(None));
        // What it says after is told, and so is what it said of the zones
        // before the capture was enabled.
        said(portal.bus.inner(), "Disabled");
        assert_eq!(opened.next_signal(some), Ok(Some(Signal::Disabled)));
        said(portal.bus.inner(), "ZonesChanged");
        opened.enable().unwrap();
        assert_eq!(opened.next_signal(some), Ok(Some(Signal::ZonesChanged)));
        assert_eq!(opened.next_signal(none), Ok(None));
    }

    /// On KDE the mouse and the keyboard of the server were caught at the
    /// edge to a client that had gone, and with the cursor to cross by the
    /// hotkey only: its portal leaves the barriers up at `Disable`.
    #[test]
    fn barriers_taken_down_are_set_again_after_the_disable() {
        let Some(portal) = MutePortal::start(&[], Some(Duration::ZERO)) else {
            return;
        };
        let address = portal.address.clone();
        let mut opened = soon(move || {
            let bus = Builder::address(address.as_str());
            Portal::open_on(bus, None, Arc::default(), |_| {})
        })
        .unwrap();
        // None were set: nothing to take down.
        opened.take_down().unwrap();
        portal.called("Disable");
        let (zones, zone_set) = opened.zones().unwrap();
        let barriers = barriers_for(Side::Right, &zones);
        assert_eq!(barriers.len(), 1);
        assert_eq!(opened.set_barriers(&barriers, zone_set), Ok(Vec::new()));
        opened.enable().unwrap();
        portal.called("Enable");
        opened.take_down().unwrap();
        portal.called("Disable");
        portal.called("SetPointerBarriers");
        // The monitors change as they are taken down: the zones are asked
        // for again, and the barriers set with their number.
        opened.enable().unwrap();
        portal.zone_set.store(8, Ordering::Relaxed);
        opened.take_down().unwrap();
        for member in [
            "Disable",
            "SetPointerBarriers",
            "GetZones",
            "SetPointerBarriers",
        ] {
            portal.called(member);
        }
        assert_eq!(opened.set.as_ref().map(|s| s.1), Some(8));
    }

    #[test]
    fn a_portal_that_no_longer_answers_does_not_hold_up_the_end() {
        // The user takes longer than a call may.
        let dialog = REPLY_WAIT + Duration::from_millis(500);
        let Some(portal) = MutePortal::start(&["Disable", "Close"], Some(dialog)) else {
            return;
        };
        let address = portal.address.clone();
        let opened = soon(move || {
            let bus = Builder::address(address.as_str());
            Portal::open_on(bus, None, Arc::default(), |_| {})
        });
        let opened = opened.unwrap();
        let caller = portal.called("Start");
        let failed = soon(move || {
            let r = opened.disable();
            drop(opened);
            r
        });
        assert!(failed.unwrap_err().starts_with("Disable: "));
        assert!(portal.sees_end_of(&caller));
    }
}
