//! Linux: the desktop clipboard through the xdg desktop portal, for GNOME on
//! Wayland, where a program without a window has no other way to it.
//!
//! The Clipboard portal has no session of its own; it joins a RemoteDesktop
//! session, which the input side opens. One session for both means one
//! permission dialog. The session owner does this:
//!
//! 1. `RemoteDesktop.CreateSession`.
//! 2. [`request_clipboard`] on the same connection and session, then
//!    `RemoteDesktop.SelectDevices`. It must come before `Start`.
//! 3. `RemoteDesktop.Start`; its results say `clipboard_enabled`.
//! 4. When that is true, [`PortalClipboard::attach`] with the connection and the
//!    session path.
//!
//! The portal accepts clipboard calls only from the connection that created the
//! session, so the same [`zbus::blocking::Connection`] must be passed (an async
//! `zbus::Connection` converts with `.into()`). This module never closes the
//! connection or the session.
//!
//! The server joins an InputCapture session (version 2) the same way. The
//! portal lets it read the clipboard only while it captures input; see
//! [`Refresh`]. A clipboard nobody took a [`Refresh`] of reads a change it
//! could not read again by itself, a few times ([`Unread`]).
//!
//! The portal tells the types of each change: none is a clipboard emptied
//! ([`Gate::emptied`]), and a copy offering [`mark::KDE_HINT`] is read as
//! that type first, so a secret is not read ([`Gate::secret`]). Whether the
//! desktop passes the type on is up to its portal.

use std::collections::HashMap;
use std::ffi::{c_int, c_ulong};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::{Duration, Instant};

use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type;
use zbus::zvariant::{self, ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{MatchRule, Message};

use crate::convert::{normalize_html, normalize_text};
use crate::files::{self, MIME_FILES};
use crate::{
    ClipError, Clipboard, Delivery, Formats, Gate, MIME_HTML, MIME_PNG, MIME_TEXT, OnChange, mark,
};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const CLIPBOARD: &str = "org.freedesktop.portal.Clipboard";
const SESSION: &str = "org.freedesktop.portal.Session";
const DBUS: &str = "org.freedesktop.DBus";

/// Longest wait for the other end of a clipboard pipe to take or give more.
pub(crate) const PIPE_WAIT: Duration = Duration::from_secs(5);

/// Types offered for each canonical type, preferred first. The first is also
/// the one asked for when reading, if offered.
const TEXT_TYPES: &[&str] = &[MIME_TEXT, "text/plain", "UTF8_STRING"];
const HTML_TYPES: &[&str] = &[MIME_HTML];
const PNG_TYPES: &[&str] = &[MIME_PNG];
/// GNOME Files' own type for copied files: `copy` or `cut`, then URIs.
pub(crate) const GNOME_FILES: &str = "x-special/gnome-copied-files";
/// MATE's Caja's own type for copied files, the only one it pastes: the same
/// contents as [`GNOME_FILES`].
pub(crate) const MATE_FILES: &str = "x-special/mate-copied-files";
/// Largest file list read, from the clipboard or from a drag: room for
/// [`files::MAX_ENTRIES`] paths of 160 bytes. A change of the clipboard may
/// be no larger ([`Gate::deliver`]).
pub const FILES_MAX: usize = proto::MAX_FRAME_LEN;
/// How many times a change that could not be read is read again by itself,
/// and the wait before the first time, doubled each time after ([`Unread`]).
const READ_AGAIN: u32 = 3;
const READ_AGAIN_WAIT: Duration = Duration::from_secs(1);
/// Longest a `SetSelection` waits for its owner change: an owner change
/// coming before it, sooner than this after the call, was made before the
/// call and is overtaken by it (see [`Owning`]).
const OVERTAKEN: Duration = Duration::from_secs(1);

fn types_of(canonical: &str) -> &'static [&'static str] {
    match canonical {
        MIME_TEXT => TEXT_TYPES,
        MIME_HTML => HTML_TYPES,
        _ => PNG_TYPES,
    }
}

type Dict = HashMap<String, OwnedValue>;

fn call_err(e: zbus::Error) -> ClipError {
    match e {
        zbus::Error::MethodError(name, text, _) => {
            ClipError::Portal(format!("{name}: {}", text.unwrap_or_default()))
        }
        e => ClipError::Portal(e.to_string()),
    }
}

/// `Clipboard.RequestClipboard` on `session`; call it before `Start`, on the
/// connection that created the session.
pub fn request_clipboard(conn: &Connection, session: &ObjectPath<'_>) -> Result<(), ClipError> {
    let none: HashMap<&str, Value> = HashMap::new();
    conn.call_method(
        Some(PORTAL),
        PORTAL_PATH,
        Some(CLIPBOARD),
        "RequestClipboard",
        &(session, none),
    )
    .map_err(call_err)?;
    Ok(())
}

/// What the portal thread and the writers share.
struct Shared {
    conn: Connection,
    session: OwnedObjectPath,
    /// Unique bus name of the portal; signals from anyone else are dropped.
    portal: String,
    gate: Gate,
    /// What this session offers, by every type offered.
    offered: Mutex<HashMap<String, Arc<[u8]>>>,
    closed: AtomicBool,
    /// Read generation of the latest change another program made.
    latest: AtomicU64,
    /// The latest change when it could not be read.
    unread: Mutex<Unread>,
    /// A read failed and was logged; the next failures are not, until a
    /// read works (see [`read_failed`]).
    read_failing: AtomicBool,
    owning: Mutex<Owning>,
    reading: Mutex<Reading>,
}

/// The latest change another program made when it could not be read, to
/// read again: through a [`Refresh`], or when nobody took one, by itself
/// [`READ_AGAIN`] times.
struct Unread {
    /// Its types.
    types: Option<Vec<String>>,
    /// Times it was read again by itself.
    again: u32,
    /// Read again by itself.
    by_itself: bool,
}

impl Default for Unread {
    fn default() -> Self {
        Unread {
            types: None,
            again: 0,
            by_itself: true,
        }
    }
}

impl Unread {
    /// A newer change came: the one kept is not read again.
    fn newer(&mut self) {
        self.types = None;
        self.again = 0;
    }

    /// The change offering `types` could not be read: kept, and when it is
    /// read again by itself, returns the wait before.
    fn failed(&mut self, types: Vec<String>) -> Option<Duration> {
        self.types = Some(types);
        if !self.by_itself || self.again >= READ_AGAIN {
            return None;
        }
        let wait = READ_AGAIN_WAIT * 2u32.pow(self.again);
        self.again += 1;
        Some(wait)
    }

    /// The change kept, to read again now.
    fn take(&mut self) -> Option<Vec<String>> {
        self.types.take()
    }
}

/// Changes are read one at a time: GNOME refuses a read while one of the
/// same session goes on ("Tried to read in parallel"), and the newer
/// change, the one that counts, would be lost.
#[derive(Default)]
struct Reading {
    /// A thread is reading.
    busy: bool,
    /// The change to read once it is done: its types and read generation.
    next: Option<(Vec<String>, u64)>,
}

impl Reading {
    /// A change to read came: returns it when it is to be read now, or
    /// keeps it for after the read going on, in place of one kept before.
    fn begin(&mut self, types: Vec<String>, generation: u64) -> Option<(Vec<String>, u64)> {
        if self.busy {
            self.next = Some((types, generation));
            return None;
        }
        self.busy = true;
        Some((types, generation))
    }

    /// A read is done: returns the change kept to read next, if any.
    fn done(&mut self) -> Option<(Vec<String>, u64)> {
        let next = self.next.take();
        self.busy = next.is_some();
        next
    }
}

/// Whether this session owns the clipboard, as its owner changes tell.
///
/// Each `SetSelection` offering types is told back as an owner change
/// with `session_is_owner`. An owner change that is not this session's
/// and comes while one is awaited was made before that call: emptying
/// the clipboard right before putting the next copy is told only after
/// (GNOME also puts back the last text it kept, as another owner). It is
/// dropped, not read as a change another program made.
///
/// Emptying while another program owns the clipboard empties what that
/// program put (KDE), so it is emptied only while this session owns it.
#[derive(Default)]
struct Owning {
    /// `SetSelection` calls offering types not told back yet.
    awaited: u32,
    /// When the last of them was made.
    since: Option<Instant>,
    owner: bool,
}

impl Owning {
    /// A `SetSelection` offering types is made at `now`.
    fn set(&mut self, now: Instant) {
        self.awaited += 1;
        self.since = Some(now);
        self.owner = true;
    }

    /// The `SetSelection` failed.
    fn failed(&mut self) {
        self.awaited = self.awaited.saturating_sub(1);
    }

    /// This session emptied the clipboard.
    fn emptied(&mut self) {
        self.owner = false;
    }

    /// An owner change came at `now`; returns whether it is to be taken
    /// as the clipboard's state, not one overtaken by a `SetSelection`.
    fn changed(&mut self, is_owner: bool, now: Instant) -> bool {
        if is_owner {
            self.awaited = self.awaited.saturating_sub(1);
            self.owner = true;
            return true;
        }
        if self.awaited > 0
            && self
                .since
                .is_some_and(|t| now.duration_since(t) < OVERTAKEN)
        {
            return false;
        }
        self.awaited = 0;
        self.owner = false;
        true
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The clipboard of a RemoteDesktop session opened elsewhere.
///
/// A thread reads the portal's signals. It ends when the connection closes, or
/// at the next portal signal after this value is dropped or the session closes;
/// until then it keeps a clone of the connection.
pub struct PortalClipboard {
    shared: Arc<Shared>,
}

impl PortalClipboard {
    /// Joins the clipboard of `session`, which was started with clipboard access
    /// on `conn` (see the module comment).
    pub fn attach(
        conn: impl Into<Connection>,
        session: OwnedObjectPath,
    ) -> Result<Self, ClipError> {
        let conn = conn.into();
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .path_namespace(PORTAL_PATH)
            .map_err(call_err)?
            .build();
        // Subscribed before anything else, so no signal after this is missed.
        let iter = MessageIterator::for_match_rule(rule, &conn, Some(64)).map_err(call_err)?;
        let reply = conn
            .call_method(
                Some(DBUS),
                "/org/freedesktop/DBus",
                Some(DBUS),
                "GetNameOwner",
                &(PORTAL,),
            )
            .map_err(call_err)?;
        let portal: String = reply.body().deserialize().map_err(call_err)?;
        let shared = Arc::new(Shared {
            conn,
            session,
            portal,
            gate: Gate::new(),
            offered: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            latest: AtomicU64::new(0),
            unread: Mutex::default(),
            read_failing: AtomicBool::new(false),
            owning: Mutex::new(Owning::default()),
            reading: Mutex::new(Reading::default()),
        });
        let s = shared.clone();
        thread::Builder::new()
            .name("clip-portal".into())
            .spawn(move || signals(iter, s))
            .map_err(|e| ClipError::Portal(e.to_string()))?;
        Ok(Self { shared })
    }
}

impl PortalClipboard {
    /// A handle that reads the latest change again if it could not be read
    /// when it came. Taken, the clipboard no longer does so by itself: the
    /// holder knows when a read can work.
    pub fn refresher(&self) -> Refresh {
        lock(&self.shared.unread).by_itself = false;
        Refresh(Arc::downgrade(&self.shared))
    }
}

/// Reads again a change that could not be read when it came. The portal lets
/// an InputCapture session read the clipboard only while it captures input,
/// so the server calls [`Refresh::refresh`] when a capture starts. The
/// clipboard reads again by itself with one too ([`Unread`]).
#[derive(Clone)]
pub struct Refresh(Weak<Shared>);

impl Refresh {
    pub fn refresh(&self) {
        let Some(s) = self.0.upgrade() else {
            return;
        };
        if s.closed.load(Ordering::Relaxed) {
            return;
        }
        let Some(types) = lock(&s.unread).take() else {
            return;
        };
        start_read(&s, types);
    }
}

/// Reads the change offering `types` on a thread of its own, after the
/// read going on, if any (see [`Reading`]).
fn start_read(s: &Arc<Shared>, types: Vec<String>) {
    let generation = s.gate.begin_read();
    s.latest.store(generation, Ordering::Relaxed);
    let Some((types, generation)) = lock(&s.reading).begin(types, generation) else {
        return;
    };
    let reader = s.clone();
    let spawned = thread::Builder::new()
        .name("clip-read".into())
        .spawn(move || read_changes(&reader, types, generation));
    if let Err(e) = spawned {
        proto::logln!("clip: clipboard change not read: {e}");
        let _ = lock(&s.reading).done();
        s.gate.deliver(generation, Vec::new());
    }
}

/// Reads the change offering `types`, then each one kept meanwhile.
fn read_changes(s: &Arc<Shared>, mut types: Vec<String>, mut generation: u64) {
    loop {
        read_change(s, &types, generation);
        match lock(&s.reading).done() {
            Some((t, g)) => (types, generation) = (t, g),
            None => return,
        }
    }
}

impl Drop for PortalClipboard {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Relaxed);
    }
}

impl Clipboard for PortalClipboard {
    fn sharing(&self) -> Option<crate::Sharing> {
        Some(self.shared.gate.sharing())
    }

    fn watch(&mut self, on_change: OnChange) {
        self.shared.gate.watch(on_change);
    }

    fn put(
        &mut self,
        formats: Formats,
        fp: Option<u64>,
        wanted: &dyn Fn() -> bool,
    ) -> Result<bool, ClipError> {
        let s = &self.shared;
        if s.closed.load(Ordering::Relaxed) {
            return Err(ClipError::Closed);
        }
        let (offered, types) = match files::files_of(&formats) {
            Some(paths) => offer_files(&paths, mark::kde_secret_in(&formats)),
            None => offer(crate::usable(formats)?),
        };
        if !s.gate.peer_put(fp, wanted) {
            return Ok(false);
        }
        // In place before the call, so a transfer asked for right after finds it.
        *lock(&s.offered) = offered;
        lock(&s.owning).set(Instant::now());
        if let Err(e) = set_selection(s, types) {
            lock(&s.owning).failed();
            lock(&s.offered).clear();
            return Err(e);
        }
        Ok(true)
    }

    fn clear(&mut self, fp: u64) -> Result<bool, ClipError> {
        let s = &self.shared;
        if s.closed.load(Ordering::Relaxed) {
            return Err(ClipError::Closed);
        }
        // Another program took it, its change not read yet.
        if !lock(&s.owning).owner || !s.gate.peer_clear(fp) {
            return Ok(false);
        }
        set_selection(s, Vec::new())?;
        lock(&s.owning).emptied();
        lock(&s.offered).clear();
        Ok(true)
    }
}

/// The options of `Clipboard.SetSelection` offering `types`. No types is
/// no `mime_types` at all: GNOME refuses an empty list (the portal does
/// not say so) and keeps offering what was there, while without the key
/// this session stops owning the clipboard.
fn selection_options<'a>(types: Vec<&'a str>) -> HashMap<&'static str, Value<'a>> {
    if types.is_empty() {
        return HashMap::new();
    }
    HashMap::from([("mime_types", types.into())])
}

/// `Clipboard.SetSelection`: this session offers `types`, or when there
/// are none, stops owning the clipboard.
fn set_selection(s: &Shared, types: Vec<&str>) -> Result<(), ClipError> {
    let options = selection_options(types);
    s.conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(CLIPBOARD),
            "SetSelection",
            &(&s.session, options),
        )
        .map(|_| ())
        .map_err(call_err)
}

/// Every type to offer for canonical `items`, in order, and the data of each.
pub(crate) fn offer(items: Formats) -> (HashMap<String, Arc<[u8]>>, Vec<&'static str>) {
    let mut map = HashMap::new();
    let mut types = Vec::new();
    for (mime, data) in items {
        let data: Arc<[u8]> = data.into();
        for &t in types_of(&mime) {
            map.insert(t.to_owned(), data.clone());
            types.push(t);
        }
    }
    (map, types)
}

/// What to offer for copied files: GNOME's and MATE's own types, which
/// GNOME Files and Caja paste, and `text/uri-list` for everything else.
/// With `secret`, also [`mark::KDE_HINT`] as `secret`, for clipboard
/// history (KDE's Klipper) not to keep them (see [`mark::kde_secret_hint`]).
pub(crate) fn offer_files(
    paths: &[std::path::PathBuf],
    secret: bool,
) -> (HashMap<String, Arc<[u8]>>, Vec<&'static str>) {
    let copied: Arc<[u8]> = Arc::from(files::gnome_copied_files(paths));
    let mut map = HashMap::from([
        (GNOME_FILES.to_owned(), copied.clone()),
        (MATE_FILES.to_owned(), copied),
        (MIME_FILES.to_owned(), Arc::from(files::uri_list(paths))),
    ]);
    let mut types = vec![GNOME_FILES, MATE_FILES, MIME_FILES];
    if secret {
        let (hint, value) = mark::kde_secret_hint();
        map.insert(hint, Arc::from(value));
        types.push(mark::KDE_HINT);
    }
    (map, types)
}

/// The offered type to read a file list from, if any.
pub(crate) fn pick_files(offered: &[String]) -> Option<&String> {
    [GNOME_FILES, MATE_FILES, MIME_FILES]
        .into_iter()
        .find_map(|want| offered.iter().find(|have| have.eq_ignore_ascii_case(want)))
}

/// The paths of a file list read as `mime`, one of the types [`pick_files`]
/// picks.
pub(crate) fn parse_files(mime: &str, data: &[u8]) -> Option<Vec<std::path::PathBuf>> {
    if mime.eq_ignore_ascii_case(GNOME_FILES) || mime.eq_ignore_ascii_case(MATE_FILES) {
        files::parse_gnome_copied_files(data)
    } else {
        files::parse_uri_list(data)
    }
}

/// For each canonical type, the offered type to read it as.
pub(crate) fn pick(offered: &[String]) -> Vec<(&'static str, String)> {
    [MIME_TEXT, MIME_HTML, MIME_PNG]
        .into_iter()
        .filter_map(|c| {
            types_of(c).iter().find_map(|want| {
                offered
                    .iter()
                    .find(|have| have.eq_ignore_ascii_case(want))
                    .map(|have| (c, have.clone()))
            })
        })
        .collect()
}

#[derive(Debug)]
enum Signal {
    OwnerChanged {
        session: String,
        mime_types: Vec<String>,
        is_owner: bool,
    },
    Transfer {
        session: String,
        mime: String,
        serial: u32,
    },
    Closed {
        session: String,
    },
}

fn dict_bool(d: &Dict, key: &str) -> Option<bool> {
    match &**d.get(key)? {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

fn dict_strs(d: &Dict, key: &str) -> Vec<String> {
    d.get(key).map(|v| strs(v)).unwrap_or_default()
}

/// The strings of an array of strings. xdg-desktop-portal 1.18 (GNOME 45 and
/// 46) sends `mime_types` wrapped in a structure, `(as)`; later ones send the
/// array, `as`.
fn strs(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a
            .iter()
            .filter_map(|v| match v {
                Value::Str(s) => Some(s.to_string()),
                _ => None,
            })
            .collect(),
        Value::Structure(s) => s.fields().iter().flat_map(strs).collect(),
        Value::Value(v) => strs(v),
        _ => Vec::new(),
    }
}

/// `SelectionOwnerChanged` options: offered types, and whether this session
/// is the owner.
fn parse_owner(options: &Dict) -> (Vec<String>, bool) {
    (
        dict_strs(options, "mime_types"),
        dict_bool(options, "session_is_owner").unwrap_or(false),
    )
}

/// The signal in `msg` if it comes from `portal`.
fn signal_of(msg: &Message, portal: &str) -> Option<Signal> {
    let h = msg.header();
    if h.sender().map(|s| s.as_str()) != Some(portal) {
        return None;
    }
    let iface = h.interface()?.as_str();
    let member = h.member()?.as_str();
    let body = msg.body();
    Some(match (iface, member) {
        (CLIPBOARD, "SelectionOwnerChanged") => {
            let (session, options): (OwnedObjectPath, Dict) = body.deserialize().ok()?;
            let (mime_types, is_owner) = parse_owner(&options);
            Signal::OwnerChanged {
                session: session.to_string(),
                mime_types,
                is_owner,
            }
        }
        (CLIPBOARD, "SelectionTransfer") => {
            let (session, mime, serial): (OwnedObjectPath, String, u32) =
                body.deserialize().ok()?;
            Signal::Transfer {
                session: session.to_string(),
                mime,
                serial,
            }
        }
        (SESSION, "Closed") => Signal::Closed {
            session: h.path()?.to_string(),
        },
        _ => return None,
    })
}

fn signals(iter: MessageIterator, s: Arc<Shared>) {
    for m in iter {
        if s.closed.load(Ordering::Relaxed) {
            return;
        }
        let Ok(msg) = m else {
            return;
        };
        let Some(signal) = signal_of(&msg, &s.portal) else {
            continue;
        };
        let ours = |session: &str| session == s.session.as_str();
        match signal {
            Signal::OwnerChanged {
                session,
                mime_types,
                is_owner,
            } if ours(&session) => {
                if !lock(&s.owning).changed(is_owner, Instant::now()) || is_owner {
                    continue;
                }
                lock(&s.unread).newer();
                lock(&s.reading).next = None;
                if mime_types.is_empty() {
                    let generation = s.gate.begin_read();
                    s.latest.store(generation, Ordering::Relaxed);
                    s.gate.emptied(generation);
                    continue;
                }
                start_read(&s, mime_types);
            }
            Signal::Transfer {
                session,
                mime,
                serial,
            } if ours(&session) => {
                let data = lock(&s.offered).get(&mime).cloned();
                let s = s.clone();
                let _ = thread::Builder::new()
                    .name("clip-write".into())
                    .spawn(move || serve(&s, &mime, serial, data));
            }
            Signal::Closed { session } if ours(&session) => {
                proto::logln!("clip: the portal closed the clipboard session");
                s.closed.store(true, Ordering::Relaxed);
                return;
            }
            _ => {}
        }
    }
}

/// Reads what another program offers and reports it.
fn read_change(s: &Arc<Shared>, offered: &[String], generation: u64) {
    if let Some(hint) = mark::kde_hint(offered) {
        // Not read, it is taken for a secret: a copy kept back rather
        // than a password sent.
        let secret = match read_selection(s, hint, 64) {
            Ok(v) => mark::kde_secret(&v),
            Err(e) => {
                read_failed(s, hint, &e);
                true
            }
        };
        if secret {
            // Read for its digest only (see `Gate::secret`).
            let text = pick(offered)
                .into_iter()
                .find(|(c, _)| *c == MIME_TEXT)
                .and_then(|(_, mime)| read_selection(s, &mime, proto::MAX_FRAME_LEN).ok())
                .unwrap_or_default();
            s.gate.secret(generation, mark::KDE_HINT, text);
            return;
        }
    }
    let mut formats = Vec::new();
    let mut failed = false;
    if let Some(mime) = pick_files(offered) {
        let paths = read_selection(s, mime, FILES_MAX).map(|d| parse_files(mime, &d));
        match paths {
            Ok(Some(paths)) => formats.push((MIME_FILES.to_owned(), files::uri_list(&paths))),
            Ok(None) => {}
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                proto::logln!("clip: clipboard {mime} {e}; not sent");
                list_too_long();
            }
            Err(e) => {
                read_failed(s, mime, &e);
                failed = true;
            }
        }
    }
    for (canonical, mime) in pick(offered) {
        match read_selection(s, &mime, proto::MAX_FRAME_LEN) {
            Ok(data) => {
                let data = match canonical {
                    MIME_TEXT => normalize_text(&data),
                    MIME_HTML => normalize_html(&data),
                    _ => data,
                };
                formats.push((canonical.to_owned(), data));
            }
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                proto::logln!("clip: clipboard {mime} {e}; not sent");
                s.gate.deliver(generation, Vec::new());
                return;
            }
            Err(e) => {
                read_failed(s, &mime, &e);
                failed = true;
            }
        }
    }
    if failed && formats.is_empty() && s.latest.load(Ordering::Relaxed) == generation {
        let again = lock(&s.unread).failed(offered.to_vec());
        if let Some(wait) = again {
            read_again_after(s, wait);
        }
    }
    let nothing = !failed && formats.is_empty();
    match deliver(&s.gate, generation, formats) {
        Delivery::Empty if nothing => proto::logln!(
            "clip: clipboard change not sent: none of its types is shared ({})",
            offered.join(", ")
        ),
        d => {
            if let Some(why) = unsent(d) {
                proto::logln!("clip: clipboard change not sent: {why}");
            }
        }
    }
}

/// Tells the user that copied files, or those of a drag, are not sent: their
/// list is longer than [`FILES_MAX`].
pub fn list_too_long() {
    files::report(&files::Notice::NotSent {
        why: files::Reason::Failed(files::Fault::Listing(format!(
            "the list of files is longer than {FILES_MAX} bytes"
        ))),
    });
}

/// [`Gate::deliver`] for a change that may hold files. What came with them
/// (their paths as text) is left out where both are too much for one change,
/// and the user is told when the files alone are.
pub(crate) fn deliver(gate: &Gate, generation: u64, mut formats: Formats) -> Delivery {
    let is_files = |(m, _): &(String, Vec<u8>)| m == MIME_FILES;
    let files = formats.iter().any(is_files);
    if files && crate::offer_len(&formats) > proto::MAX_FRAME_LEN {
        formats.retain(is_files);
    }
    let d = gate.deliver(generation, formats);
    if files && d == Delivery::TooLarge {
        list_too_long();
    }
    d
}

/// Reads the change kept in [`Unread`] again after `wait`, if no newer
/// change came and nothing read it since.
fn read_again_after(s: &Arc<Shared>, wait: Duration) {
    proto::logln!(
        "clip: clipboard change not read: reading it again in {} s",
        wait.as_secs()
    );
    let again = Refresh(Arc::downgrade(s));
    let spawned = thread::Builder::new()
        .name("clip-read-again".into())
        .spawn(move || {
            thread::sleep(wait);
            again.refresh();
        });
    if let Err(e) = spawned {
        proto::logln!("clip: clipboard change not read again: {e}");
    }
}

/// Why a change read was not sent, for those not told elsewhere.
fn unsent(d: Delivery) -> Option<&'static str> {
    Some(match d {
        Delivery::Echo => "the peer holds it already",
        Delivery::Stale => "the clipboard changed again while it was read",
        Delivery::NoWatcher => "nothing is connected yet",
        _ => return None,
    })
}

/// Logs that reading the clipboard as `mime` failed, unless a read failed
/// before and none worked since. On GNOME reading a change fails
/// ("Internal error") once the clipboard changed again, as it does when
/// Floe took it since.
fn read_failed(s: &Shared, mime: &str, e: &io::Error) {
    if !s.read_failing.swap(true, Ordering::Relaxed) {
        proto::logln!(
            "clip: reading clipboard {mime}: {e} (more failures not logged until a read works)"
        );
    }
}

/// Answers a `SelectionTransfer` with `data`, or a failure without it.
fn serve(s: &Shared, mime: &str, serial: u32, data: Option<Arc<[u8]>>) {
    let result = match data {
        None => Err(format!("{mime} not offered")),
        Some(d) => write_selection(s, serial, &d),
    };
    if let Err(e) = &result {
        proto::logln!("clip: serving clipboard {mime}: {e}");
    }
    let _ = s.conn.call_method(
        Some(PORTAL),
        PORTAL_PATH,
        Some(CLIPBOARD),
        "SelectionWriteDone",
        &(&s.session, serial, result.is_ok()),
    );
}

fn write_selection(s: &Shared, serial: u32, data: &[u8]) -> Result<usize, String> {
    let reply = s
        .conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(CLIPBOARD),
            "SelectionWrite",
            &(&s.session, serial),
        )
        .map_err(|e| format!("SelectionWrite: {e}"))?;
    let fd: zvariant::OwnedFd = reply.body().deserialize().map_err(|e| e.to_string())?;
    write_all(OwnedFd::from(fd), data, PIPE_WAIT).map_err(|e| e.to_string())
}

fn read_selection(s: &Shared, mime: &str, limit: usize) -> io::Result<Vec<u8>> {
    let reply = s
        .conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(CLIPBOARD),
            "SelectionRead",
            &(&s.session, mime),
        )
        .map_err(|e| io::Error::other(format!("SelectionRead: {e}")))?;
    let fd: zvariant::OwnedFd = reply.body().deserialize().map_err(io::Error::other)?;
    let data = read_all(OwnedFd::from(fd), limit, PIPE_WAIT)?;
    s.read_failing.store(false, Ordering::Relaxed);
    Ok(data)
}

// ---- pipes ----

const POLLIN: i16 = 1;
pub(crate) const POLLOUT: i16 = 4;
/// Writes of at most this many bytes to a pipe that polls writable do not
/// block.
const PIPE_BUF: usize = 4096;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
}

/// Waits for `fd` to be ready for `events`; false on timeout.
pub(crate) fn ready(fd: &impl AsRawFd, events: i16, wait: Duration) -> io::Result<bool> {
    let mut pfd = PollFd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    };
    let ms = wait.as_millis().min(c_int::MAX as u128) as c_int;
    loop {
        // SAFETY: pfd lives across the call.
        let n = unsafe { poll(&mut pfd, 1, ms) };
        if n >= 0 {
            return Ok(n > 0);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "the other end stopped")
}

/// Writes all of `data` to `fd`, giving up when no progress is possible
/// for `wait`.
pub(crate) fn write_all(fd: OwnedFd, data: &[u8], wait: Duration) -> io::Result<usize> {
    let mut file = File::from(fd);
    let mut done = 0;
    while done < data.len() {
        if !ready(&file, POLLOUT, wait)? {
            return Err(timed_out());
        }
        let end = data.len().min(done + PIPE_BUF);
        match file.write(&data[done..end]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => done += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// Reads `fd` to its end, failing with `InvalidData` past `limit` bytes or
/// `TimedOut` when nothing comes for `wait`.
pub(crate) fn read_all(fd: OwnedFd, limit: usize, wait: Duration) -> io::Result<Vec<u8>> {
    let mut file = File::from(fd);
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        if !ready(&file, POLLIN, wait)? {
            return Err(timed_out());
        }
        match file.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) if out.len() + n > limit => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("is larger than {limit} bytes"),
                ));
            }
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {

    /// Text too much for one change along with the files stays behind; it
    /// goes with them where both fit.
    #[test]
    fn files_go_without_their_text_when_both_are_too_much() {
        let gate = super::Gate::new();
        let (tx, rx) = std::sync::mpsc::channel();
        gate.watch(Box::new(move |f| tx.send(f).is_ok()));
        let files = |uri: &str| (super::MIME_FILES.to_string(), uri.as_bytes().to_vec());
        let text = |len| (crate::MIME_TEXT.to_string(), vec![b'a'; len]);
        let sent = |formats| {
            let d = super::deliver(&gate, gate.begin_read(), formats);
            assert_eq!(d, super::Delivery::Sent);
            rx.try_recv().unwrap()
        };
        let both = vec![files("file:///tmp/a"), text(10)];
        assert_eq!(sent(both.clone()), both);
        let long = vec![files("file:///tmp/b"), text(proto::MAX_FRAME_LEN)];
        assert_eq!(sent(long), [files("file:///tmp/b")]);
    }

    #[test]
    fn a_change_not_read_is_read_again_by_itself_a_few_times() {
        let t = |m: &str| vec![m.to_string()];
        let secs = |n| Some(std::time::Duration::from_secs(n));
        let mut u = super::Unread::default();
        assert_eq!(u.take(), None);
        assert_eq!(u.failed(t("a")), secs(1));
        assert_eq!(u.take(), Some(t("a")));
        assert_eq!(u.take(), None, "once");
        assert_eq!(u.failed(t("a")), secs(2));
        assert_eq!(u.failed(t("a")), secs(4));
        assert_eq!(u.failed(t("a")), None, "given up on");
        assert_eq!(u.take(), Some(t("a")), "still kept");
        // A newer change: read again from the start.
        u.failed(t("a"));
        u.newer();
        assert_eq!(u.take(), None);
        assert_eq!(u.failed(t("b")), secs(1));
        // Read again only through a refresh once one is taken.
        u.newer();
        u.by_itself = false;
        assert_eq!(u.failed(t("c")), None);
        assert_eq!(u.take(), Some(t("c")));
    }

    #[test]
    fn changes_are_read_one_at_a_time_the_newest_kept_for_after() {
        let t = |m: &str| vec![m.to_string()];
        let mut r = super::Reading::default();
        assert_eq!(r.begin(t("a"), 1), Some((t("a"), 1)));
        // Two more while it is read: only the newest is read next.
        assert_eq!(r.begin(t("b"), 2), None);
        assert_eq!(r.begin(t("c"), 3), None);
        assert_eq!(r.done(), Some((t("c"), 3)));
        assert_eq!(r.begin(t("d"), 4), None);
        assert_eq!(r.done(), Some((t("d"), 4)));
        assert_eq!(r.done(), None);
        // Nothing going on: the next is read at once.
        assert_eq!(r.begin(t("e"), 5), Some((t("e"), 5)));
        assert_eq!(r.done(), None);
    }

    #[test]
    fn no_types_to_offer_is_a_selection_without_mime_types() {
        assert!(super::selection_options(Vec::new()).is_empty());
        let types = vec!["text/plain;charset=utf-8", "text/plain"];
        let options = super::selection_options(types.clone());
        assert_eq!(options.len(), 1);
        assert_eq!(
            options.get("mime_types"),
            Some(&zbus::zvariant::Value::from(types))
        );
    }

    #[test]
    fn offered_types_are_read_bare_or_wrapped_in_a_structure() {
        use zbus::zvariant::{OwnedValue, StructureBuilder, Value};
        let types = vec!["text/plain;charset=utf-8", "text/uri-list"];
        let bare: OwnedValue = Value::from(types.clone()).try_into().unwrap();
        let wrapped: OwnedValue = Value::Structure(
            StructureBuilder::new()
                .add_field(types.clone())
                .build()
                .unwrap(),
        )
        .try_into()
        .unwrap();
        for v in [bare, wrapped] {
            let d: super::Dict = std::collections::HashMap::from([("mime_types".to_string(), v)]);
            assert_eq!(super::parse_owner(&d).0, types);
        }
    }
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn owner_changes_a_set_overtook_are_dropped() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut o = Owning::default();
        assert!(!o.owner);
        // Emptied, then the next copy put right after: the emptying and
        // GNOME putting back its text are told after the second call.
        o.set(ms(0));
        assert!(o.changed(true, ms(5)));
        o.emptied();
        assert!(!o.owner);
        o.set(ms(100));
        assert!(!o.changed(false, ms(105)), "the emptying");
        assert!(!o.changed(false, ms(110)), "GNOME's text put back");
        assert!(o.owner);
        assert!(o.changed(true, ms(115)));
        // Another program copies.
        assert!(o.changed(false, ms(2000)));
        assert!(!o.owner);
        // A set whose owner change never comes holds changes back only
        // for a while.
        o.set(ms(3000));
        assert!(!o.changed(false, ms(3100)));
        assert!(o.changed(false, ms(3000) + OVERTAKEN));
        assert!(!o.owner);
        assert!(o.changed(false, ms(5000)), "nothing awaited any more");
        // A failed call is not awaited.
        o.set(ms(6000));
        o.failed();
        assert!(o.changed(false, ms(6001)));
    }

    fn dict(items: &[(&str, Value)]) -> Dict {
        items
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OwnedValue::try_from(v.clone()).unwrap()))
            .collect()
    }

    #[test]
    fn owner_changed_options() {
        let o = dict(&[
            ("mime_types", Value::from(vec![MIME_TEXT, "text/html"])),
            ("session_is_owner", Value::from(true)),
        ]);
        assert_eq!(
            parse_owner(&o),
            (vec![MIME_TEXT.to_owned(), "text/html".to_owned()], true)
        );
        assert_eq!(parse_owner(&dict(&[])), (Vec::new(), false));
        let wrong = dict(&[("mime_types", Value::from(MIME_TEXT))]);
        assert_eq!(parse_owner(&wrong), (Vec::new(), false));
    }

    #[test]
    fn an_offer_names_every_alias_in_order() {
        let (map, types) = offer(vec![
            (MIME_TEXT.into(), b"t".to_vec()),
            (MIME_PNG.into(), b"p".to_vec()),
        ]);
        assert_eq!(types, [MIME_TEXT, "text/plain", "UTF8_STRING", MIME_PNG]);
        assert_eq!(&*map["UTF8_STRING"], b"t");
        assert_eq!(&*map[MIME_PNG], b"p");
        assert_eq!(map.len(), 4);
        let v = Value::from(types);
        assert_eq!(v.value_signature().to_string(), "as");
    }

    #[test]
    fn files_are_offered_for_gnome_files_and_caja_and_read_back() {
        use std::path::PathBuf;
        let paths = vec![PathBuf::from("/c/in/a b.txt"), PathBuf::from("/c/in/d")];
        let (map, types) = offer_files(&paths, false);
        assert_eq!(types, [GNOME_FILES, MATE_FILES, MIME_FILES]);
        assert_eq!(map.len(), 3);
        // A copy still coming in: kept out of clipboard history.
        let (kept_out, types) = offer_files(&paths, true);
        assert_eq!(types, [GNOME_FILES, MATE_FILES, MIME_FILES, mark::KDE_HINT]);
        assert_eq!(&*kept_out[mark::KDE_HINT], b"secret");
        assert!(mark::kde_secret(&kept_out[mark::KDE_HINT]));
        assert_eq!(kept_out[MIME_FILES], map[MIME_FILES]);
        for t in [GNOME_FILES, MATE_FILES] {
            assert_eq!(&*map[t], b"copy\nfile:///c/in/a%20b.txt\nfile:///c/in/d");
            assert_eq!(parse_files(t, &map[t]).unwrap(), paths);
        }
        assert_eq!(parse_files(MIME_FILES, &map[MIME_FILES]).unwrap(), paths);
        let offered: Vec<String> = ["text/plain", "text/uri-list", MATE_FILES, GNOME_FILES]
            .map(String::from)
            .to_vec();
        assert_eq!(pick_files(&offered).map(String::as_str), Some(GNOME_FILES));
        assert_eq!(
            pick_files(&offered[..3]).map(String::as_str),
            Some(MATE_FILES)
        );
        assert_eq!(
            pick_files(&offered[..2]).map(String::as_str),
            Some("text/uri-list")
        );
        assert_eq!(pick_files(&offered[..1]), None);
        // Caja's type with its verb line: a cut is read as a copy, and a
        // list without one is not taken for a URI list.
        assert_eq!(
            parse_files("X-Special/Mate-Copied-Files", b"cut\nfile:///c/in/d"),
            Some(vec![PathBuf::from("/c/in/d")])
        );
        assert_eq!(parse_files(MATE_FILES, b"file:///c/in/d"), None);
    }

    #[test]
    fn the_preferred_offered_type_is_read() {
        let offered: Vec<String> = ["image/png", "TEXT/PLAIN", "UTF8_STRING", "text/uri-list"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            pick(&offered),
            vec![
                (MIME_TEXT, "TEXT/PLAIN".to_owned()),
                (MIME_PNG, "image/png".to_owned())
            ]
        );
        assert_eq!(pick(&["x/y".to_owned()]), vec![]);
    }

    #[test]
    fn a_pipe_is_read_to_its_end_within_the_limit() {
        let (mut w, r) = UnixStream::pair().unwrap();
        w.write_all(b"hello").unwrap();
        drop(w);
        let got = read_all(OwnedFd::from(r), 5, Duration::from_secs(1)).unwrap();
        assert_eq!(got, b"hello");

        let (mut w, r) = UnixStream::pair().unwrap();
        w.write_all(b"hello!").unwrap();
        drop(w);
        let e = read_all(OwnedFd::from(r), 5, Duration::from_secs(1)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);

        let (w, r) = UnixStream::pair().unwrap();
        let e = read_all(OwnedFd::from(r), 5, Duration::from_millis(50)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        drop(w);
    }

    #[test]
    fn a_pipe_gets_everything_or_a_timeout() {
        let (w, mut r) = UnixStream::pair().unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let reader = thread::spawn(move || {
            let mut got = Vec::new();
            r.read_to_end(&mut got).unwrap();
            got
        });
        let n = write_all(OwnedFd::from(w), &data, Duration::from_secs(1)).unwrap();
        assert_eq!(n, data.len());
        assert_eq!(reader.join().unwrap(), data);

        let (w, r) = UnixStream::pair().unwrap();
        let e = write_all(OwnedFd::from(w), &data, Duration::from_millis(50)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        drop(r);
    }
}
