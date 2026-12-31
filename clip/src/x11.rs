//! X11: the `CLIPBOARD` selection, through x11rb.
//!
//! Read and written: UTF-8 text (`UTF8_STRING`, `text/plain;charset=utf-8`),
//! HTML (`text/html`), PNG (`image/png`) and copied files (GNOME Files'
//! `x-special/gnome-copied-files`, Caja's `x-special/mate-copied-files` and
//! `text/uri-list`, read as [`MIME_FILES`]; offered under all three and as
//! their paths in text).
//! XFixes reports each new owner of the selection; a change whose owner is
//! this side's own window is this side's own and is not reported, and no
//! owner is a clipboard emptied ([`Gate::emptied`]). A copy offering
//! [`mark::KDE_HINT`] as `secret` is not read ([`Gate::secret`]). Large
//! contents are read in pieces (`INCR`); contents this side offers are
//! written in one property, up to what the X server takes in one request.
//!
//! The selection thread sleeps in `poll` on its X connection and on a
//! [`Wake`] that [`Clipboard::set`] and dropping the clipboard use, so it
//! does not wake up while nothing happens.

use std::collections::VecDeque;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use proto::wake::{self, Wake};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Property,
    SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::convert::{normalize_html, normalize_text};
use crate::files::{self, MIME_FILES};
use crate::portal::{FILES_MAX, GNOME_FILES, MATE_FILES, list_too_long};
use crate::{ClipError, Clipboard, Formats, Gate, MIME_HTML, MIME_PNG, MIME_TEXT, OnChange, mark};

/// How long a read waits for the owner of the selection to answer.
const READ_WAIT: Duration = Duration::from_secs(2);
/// How long contents read in pieces (`INCR`) may take in all, each piece
/// within [`READ_WAIT`]: enough for a large picture over a slow connection.
const INCR_WAIT: Duration = Duration::from_secs(120);
/// How many types of one copy may fail to be read before the rest of them
/// is not asked for: each can take [`READ_WAIT`], and meanwhile no program
/// gets what this side offers.
const FAILS_MAX: usize = 2;
/// How many windows of requests given up on are kept for a late answer.
const LATE_MAX: usize = 8;

fn os(e: impl std::fmt::Display) -> ClipError {
    ClipError::Os(e.to_string())
}

struct Atoms {
    clipboard: Atom,
    targets: Atom,
    utf8: Atom,
    text_utf8: Atom,
    html: Atom,
    png: Atom,
    gnome_files: Atom,
    mate_files: Atom,
    uri_list: Atom,
    kde_hint: Atom,
    incr: Atom,
    prop: Atom,
}

impl Atoms {
    fn new(conn: &RustConnection) -> Result<Atoms, ClipError> {
        let atom = |name: &[u8]| -> Result<Atom, ClipError> {
            Ok(conn
                .intern_atom(false, name)
                .map_err(os)?
                .reply()
                .map_err(os)?
                .atom)
        };
        Ok(Atoms {
            clipboard: atom(b"CLIPBOARD")?,
            targets: atom(b"TARGETS")?,
            utf8: atom(b"UTF8_STRING")?,
            text_utf8: atom(b"text/plain;charset=utf-8")?,
            html: atom(b"text/html")?,
            png: atom(b"image/png")?,
            gnome_files: atom(GNOME_FILES.as_bytes())?,
            mate_files: atom(MATE_FILES.as_bytes())?,
            uri_list: atom(MIME_FILES.as_bytes())?,
            kde_hint: atom(mark::KDE_HINT.as_bytes())?,
            incr: atom(b"INCR")?,
            prop: atom(b"FLOE_SELECTION")?,
        })
    }
}

/// A connection with a window of its own, which owns or reads the selection.
fn open() -> Result<(RustConnection, Window, Atoms), ClipError> {
    let (conn, screen) = x11rb::connect(None).map_err(os)?;
    let root = conn.setup().roots[screen].root;
    let window = own_window(&conn, root)?;
    let atoms = Atoms::new(&conn)?;
    conn.flush().map_err(os)?;
    Ok((conn, window, atoms))
}

/// Makes a window that is never shown, told of changes to its properties.
fn own_window(conn: &RustConnection, root: Window) -> Result<Window, ClipError> {
    let window = conn.generate_id().map_err(os)?;
    conn.create_window(
        0,
        window,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .map_err(os)?;
    Ok(window)
}

/// The connection that reads the selection.
type Reader = (RustConnection, Asking, Atoms);

fn open_reader() -> Result<Reader, ClipError> {
    let (conn, window, atoms) = open()?;
    Ok((
        conn,
        Asking {
            window,
            late: VecDeque::new(),
            incr_wait: INCR_WAIT,
        },
        atoms,
    ))
}

/// The window that asks for the selection. After a request that got no
/// answer in time the next one goes from a new window, so an answer that
/// still comes is not taken for the next one's.
struct Asking {
    window: Window,
    /// The windows of requests given up on, oldest first. They stay until
    /// their answer came: a program writing to a window that is gone gets
    /// an X error, which ends some.
    late: VecDeque<Window>,
    /// [`INCR_WAIT`].
    incr_wait: Duration,
}

impl Asking {
    fn renew(&mut self, conn: &RustConnection) -> Result<(), ClipError> {
        let new = own_window(conn, conn.setup().roots[0].root)?;
        self.late
            .push_back(std::mem::replace(&mut self.window, new));
        if self.late.len() > LATE_MAX
            && let Some(old) = self.late.pop_front()
        {
            conn.destroy_window(old).map_err(os)?;
        }
        conn.flush().map_err(os)
    }

    /// An answer came to `window`, which was given up on.
    fn answered(&mut self, conn: &RustConnection, window: Window) {
        if let Some(i) = self.late.iter().position(|w| *w == window) {
            self.late.remove(i);
            let _ = conn.destroy_window(window);
        }
    }
}

pub struct X11Clipboard {
    gate: Arc<Gate>,
    sets: Sender<Formats>,
    stop: Arc<AtomicBool>,
    /// Wakes the selection thread for what `sets` and `stop` carry.
    wake: Arc<Wake>,
    thread: Option<JoinHandle<()>>,
}

impl X11Clipboard {
    pub fn new() -> Result<Self, ClipError> {
        let (conn, window, atoms) = open()?;
        conn.xfixes_query_version(5, 0)
            .map_err(os)?
            .reply()
            .map_err(|e| os(format!("no XFixes extension: {e}")))?;
        conn.xfixes_select_selection_input(
            window,
            atoms.clipboard,
            xfixes::SelectionEventMask::SET_SELECTION_OWNER,
        )
        .map_err(os)?;
        conn.flush().map_err(os)?;
        let reader = open_reader()?;
        let gate = Arc::new(Gate::new());
        gate.sharing()
            .used_as(crate::used::by(crate::used::x11_idle));
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Wake::new().map_err(os)?);
        let (sets, rx) = mpsc::channel();
        let mut owner = Owner {
            conn,
            window,
            atoms,
            reader,
            gate: gate.clone(),
            offered: Vec::new(),
        };
        let (stop2, wake2) = (stop.clone(), wake.clone());
        let thread = thread::Builder::new()
            .name("x11-clipboard".into())
            .spawn(move || owner.run(&rx, &stop2, &wake2))
            .map_err(os)?;
        Ok(X11Clipboard {
            gate,
            sets,
            stop,
            wake,
            thread: Some(thread),
        })
    }
}

impl Drop for X11Clipboard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.wake();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Clipboard for X11Clipboard {
    fn sharing(&self) -> Option<crate::Sharing> {
        Some(self.gate.sharing())
    }

    fn watch(&mut self, on_change: OnChange) {
        self.gate.watch(on_change);
    }

    fn put(
        &mut self,
        formats: Formats,
        fp: Option<u64>,
        wanted: &dyn Fn() -> bool,
    ) -> Result<bool, ClipError> {
        let items = match files::files_of(&formats) {
            Some(paths) => offer_files(&paths, mark::kde_secret_in(&formats)),
            None => crate::usable(formats)?,
        };
        if !self.gate.peer_put(fp, wanted) {
            return Ok(false);
        }
        self.sets.send(items).map_err(|_| ClipError::Closed)?;
        self.wake.wake();
        Ok(true)
    }

    fn clear(&mut self, fp: u64) -> Result<bool, ClipError> {
        if !self.gate.peer_clear(fp) {
            return Ok(false);
        }
        // Nothing to offer: the selection thread lets the selection go.
        self.sets
            .send(Formats::new())
            .map_err(|_| ClipError::Closed)?;
        self.wake.wake();
        Ok(true)
    }
}

/// What to offer for copied files: GNOME's and MATE's own types, which file
/// managers paste (Caja only its own), `text/uri-list` and, for anything that
/// takes only text, the paths one per line. With `secret`, also
/// [`mark::KDE_HINT`] as `secret`, for clipboard history (KDE's Klipper)
/// not to keep them (see [`mark::kde_secret_hint`]).
fn offer_files(paths: &[PathBuf], secret: bool) -> Formats {
    let text: Vec<String> = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let copied = files::gnome_copied_files(paths);
    let mut offered = vec![
        (GNOME_FILES.to_owned(), copied.clone()),
        (MATE_FILES.to_owned(), copied),
        (MIME_FILES.to_owned(), files::uri_list(paths)),
        (MIME_TEXT.to_owned(), text.join("\n").into_bytes()),
    ];
    if secret {
        offered.push(mark::kde_secret_hint());
    }
    offered
}

/// The selection thread: takes the selection for what the peer sent, answers
/// other programs asking for it, and reads it when another program takes it.
struct Owner {
    conn: RustConnection,
    window: Window,
    atoms: Atoms,
    reader: Reader,
    gate: Arc<Gate>,
    /// What this side offers while it owns the selection.
    offered: Formats,
}

impl Owner {
    fn run(&mut self, sets: &Receiver<Formats>, stop: &AtomicBool, wake: &Wake) {
        loop {
            loop {
                match sets.try_recv() {
                    Ok(items) => self.take(items),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            // After the requests: taking the selection may queue events.
            loop {
                match self.conn.poll_for_event() {
                    Ok(Some(ev)) => self.event(ev),
                    Ok(None) => break,
                    Err(e) => {
                        proto::logln!("clip: X connection: {e}");
                        return;
                    }
                }
            }
            if stop.load(Ordering::Acquire) {
                return;
            }
            // Nothing queued on the connection now, so the next event comes
            // through its socket.
            if let Err(e) = wake.wait(self.conn.stream().as_fd(), None) {
                proto::logln!("clip: waiting for the X connection: {e}");
                return;
            }
        }
    }

    /// Takes the selection for `items`; none leaves it with no owner, empty,
    /// unless another program took it since.
    fn take(&mut self, items: Formats) {
        if items.is_empty() && !self.owns() {
            self.offered = items;
            return;
        }
        let owner = if items.is_empty() {
            x11rb::NONE
        } else {
            self.window
        };
        self.offered = items;
        let r = self
            .conn
            .set_selection_owner(owner, self.atoms.clipboard, x11rb::CURRENT_TIME)
            .map(|_| ())
            .and_then(|_| self.conn.flush().map_err(Into::into));
        if let Err(e) = r {
            proto::logln!("clip: taking the X clipboard: {e}");
        }
    }

    fn event(&mut self, ev: Event) {
        match ev {
            Event::XfixesSelectionNotify(ev) => {
                if ev.owner == self.window {
                    return;
                }
                let generation = self.gate.begin_read();
                // Only a new owner is asked for, so none is a program
                // emptying the selection, not one going away.
                if ev.owner == x11rb::NONE {
                    self.gate.emptied(generation);
                    return;
                }
                match read(&mut self.reader) {
                    Ok(Read::Formats(formats, left)) => {
                        self.gate.deliver_part(generation, formats, left);
                    }
                    Ok(Read::Secret(text)) => {
                        self.gate.secret(generation, mark::KDE_HINT, text);
                    }
                    Err(e) => {
                        proto::logln!("clip: reading the X clipboard: {e}");
                        self.gate.deliver(generation, Formats::new());
                    }
                }
            }
            Event::SelectionRequest(req) => self.answer(&req),
            Event::SelectionClear(_) => {
                // Emptying the clipboard sends one too, read only after
                // what was put next took the selection again: it stays.
                if !self.owns() {
                    self.offered.clear();
                }
            }
            _ => {}
        }
    }

    /// Whether this side's window owns the selection now.
    fn owns(&self) -> bool {
        self.conn
            .get_selection_owner(self.atoms.clipboard)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.owner == self.window)
    }

    /// The bytes offered as `target`.
    fn offered_as(&self, target: Atom) -> Option<&[u8]> {
        let a = &self.atoms;
        let mime = if target == a.utf8 || target == a.text_utf8 {
            MIME_TEXT
        } else if target == a.html {
            MIME_HTML
        } else if target == a.png {
            MIME_PNG
        } else if target == a.gnome_files {
            GNOME_FILES
        } else if target == a.mate_files {
            MATE_FILES
        } else if target == a.uri_list {
            MIME_FILES
        } else if target == a.kde_hint {
            mark::KDE_HINT
        } else {
            return None;
        };
        self.offered
            .iter()
            .find(|(m, _)| m == mime)
            .map(|(_, b)| b.as_slice())
    }

    fn answer(&self, req: &SelectionRequestEvent) {
        let property = if req.property == x11rb::NONE {
            req.target
        } else {
            req.property
        };
        let ok = req.selection == self.atoms.clipboard
            && req.owner == self.window
            && self.write_target(req.requestor, property, req.target);
        let reply = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: if ok { property } else { x11rb::NONE },
        };
        let r = self
            .conn
            .send_event(false, req.requestor, EventMask::NO_EVENT, reply)
            .map(|_| ())
            .and_then(|_| self.conn.flush().map_err(Into::into));
        if let Err(e) = r {
            proto::logln!("clip: answering for the X clipboard: {e}");
        }
    }

    fn write_target(&self, requestor: Window, property: Atom, target: Atom) -> bool {
        let a = &self.atoms;
        if target == a.targets {
            let mut atoms = vec![a.targets];
            for (mime, _) in &self.offered {
                match mime.as_str() {
                    MIME_TEXT => atoms.extend([a.utf8, a.text_utf8]),
                    MIME_HTML => atoms.push(a.html),
                    MIME_PNG => atoms.push(a.png),
                    GNOME_FILES => atoms.push(a.gnome_files),
                    MATE_FILES => atoms.push(a.mate_files),
                    MIME_FILES => atoms.push(a.uri_list),
                    mark::KDE_HINT => atoms.push(a.kde_hint),
                    _ => {}
                }
            }
            return self
                .conn
                .change_property32(
                    PropMode::REPLACE,
                    requestor,
                    property,
                    AtomEnum::ATOM,
                    &atoms,
                )
                .is_ok();
        }
        let Some(bytes) = self.offered_as(target) else {
            return false;
        };
        if bytes.len() + 64 > self.conn.maximum_request_bytes() {
            proto::logln!(
                "clip: {} bytes are more than the X server takes at once; not offered",
                bytes.len()
            );
            return false;
        }
        self.conn
            .change_property8(PropMode::REPLACE, requestor, property, target, bytes)
            .is_ok()
    }
}

/// What [`read`] read.
enum Read {
    /// What was read, and the types too large for it.
    Formats(Formats, Vec<&'static str>),
    /// Offered with [`mark::KDE_HINT`] as `secret`, with its text (empty
    /// when not read), for its digest only (see `Gate::secret`).
    Secret(Vec<u8>),
}

/// Reads what the owner of the selection offers in the three shared types;
/// of one that offers [`mark::KDE_HINT`] as `secret`, the text alone. A type
/// it does not hand over in time is left out; an error when that leaves
/// nothing.
fn read((conn, asking, atoms): &mut Reader) -> Result<Read, ClipError> {
    let targets = fetch(conn, asking, atoms, atoms.targets)?
        .map(|b| {
            b.chunks_exact(4)
                .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
                .collect::<Vec<Atom>>()
        })
        .unwrap_or_default();
    let text = [atoms.utf8, atoms.text_utf8]
        .into_iter()
        .find(|t| targets.contains(t));
    // Not read, it is taken for a secret: a copy kept back rather than a
    // password sent.
    if targets.contains(&atoms.kde_hint)
        && fetch(conn, asking, atoms, atoms.kde_hint)
            .unwrap_or_else(|e| {
                proto::logln!("clip: reading X clipboard {}: {e}", mark::KDE_HINT);
                None
            })
            .is_none_or(|v| mark::kde_secret(&v))
    {
        let text = text.and_then(|t| fetch(conn, asking, atoms, t).ok().flatten());
        return Ok(Read::Secret(text.unwrap_or_default()));
    }
    let mut out = Formats::new();
    let mut left = Vec::new();
    let mut failed = Vec::new();
    match read_files(conn, asking, atoms, &targets) {
        Ok(files) => out.extend(files.map(|f| (MIME_FILES.into(), f))),
        Err(e) => {
            proto::logln!("clip: reading X clipboard {MIME_FILES}: {e}");
            failed.push(e);
        }
    }
    let offered = |t: Atom| Some(t).filter(|t| targets.contains(t));
    for (mime, target) in [
        (MIME_TEXT, text),
        (MIME_HTML, offered(atoms.html)),
        (MIME_PNG, offered(atoms.png)),
    ] {
        let Some(target) = target.filter(|_| failed.len() < FAILS_MAX) else {
            continue;
        };
        match fetch(conn, asking, atoms, target) {
            Ok(Some(b)) => {
                let b = match mime {
                    MIME_TEXT => normalize_text(&b),
                    MIME_HTML => normalize_html(&b),
                    _ => b,
                };
                out.push((mime.into(), b));
            }
            Ok(None) => {}
            Err(e @ ClipError::TooLarge { .. }) => {
                proto::logln!("clip: X clipboard {mime}: {e}; not sent");
                left.push(mime);
            }
            Err(e) => {
                proto::logln!("clip: reading X clipboard {mime}: {e}");
                failed.push(e);
            }
        }
    }
    match failed.pop() {
        Some(e) if out.is_empty() && left.is_empty() => Err(e),
        _ => Ok(Read::Formats(out, left)),
    }
}

/// The copied files offered in `targets`, as a [`MIME_FILES`] list of local
/// paths; `None` when none are offered or they are not all local files.
fn read_files(
    conn: &RustConnection,
    asking: &mut Asking,
    atoms: &Atoms,
    targets: &[Atom],
) -> Result<Option<Vec<u8>>, ClipError> {
    let Some(target) = [atoms.gnome_files, atoms.mate_files, atoms.uri_list]
        .into_iter()
        .find(|t| targets.contains(t))
    else {
        return Ok(None);
    };
    let data = match fetch(conn, asking, atoms, target) {
        Ok(Some(data)) if data.len() <= FILES_MAX => data,
        Ok(None) => return Ok(None),
        Ok(Some(_)) | Err(ClipError::TooLarge { .. }) => {
            proto::logln!("clip: a file list longer than {FILES_MAX} bytes; not sent");
            list_too_long();
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let verb = target == atoms.gnome_files || target == atoms.mate_files;
    Ok(parse_files(verb, &data).map(|p| files::uri_list(&p)))
}

/// The paths of a file list read as GNOME's or MATE's type, whose first line
/// is a verb (`verb`), or as `text/uri-list`.
fn parse_files(verb: bool, data: &[u8]) -> Option<Vec<PathBuf>> {
    if verb {
        files::parse_gnome_copied_files(data)
    } else {
        files::parse_uri_list(data)
    }
}

/// Waits for the next event on the reader connection that `pick` takes.
fn wait<T>(
    conn: &RustConnection,
    deadline: Instant,
    mut pick: impl FnMut(&Event) -> Option<T>,
) -> Result<T, ClipError> {
    loop {
        while let Some(ev) = conn.poll_for_event().map_err(os)? {
            if let Some(t) = pick(&ev) {
                return Ok(t);
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(os("the clipboard owner did not answer"));
        }
        wake::readable(conn.stream().as_fd(), Some(left)).map_err(os)?;
    }
}

/// The selection converted to `target`, or `None` when the owner refuses.
fn fetch(
    conn: &RustConnection,
    asking: &mut Asking,
    atoms: &Atoms,
    target: Atom,
) -> Result<Option<Vec<u8>>, ClipError> {
    let got = convert(conn, asking, atoms, target);
    if got.is_err()
        && let Err(e) = asking.renew(conn)
    {
        proto::logln!("clip: a new window to read the X clipboard with: {e}");
    }
    got
}

/// [`fetch`], which leaves the window to be renewed when this fails.
fn convert(
    conn: &RustConnection,
    asking: &mut Asking,
    atoms: &Atoms,
    target: Atom,
) -> Result<Option<Vec<u8>>, ClipError> {
    let window = asking.window;
    conn.delete_property(window, atoms.prop).map_err(os)?;
    conn.convert_selection(
        window,
        atoms.clipboard,
        target,
        atoms.prop,
        x11rb::CURRENT_TIME,
    )
    .map_err(os)?;
    conn.flush().map_err(os)?;
    let deadline = Instant::now() + READ_WAIT;
    let property = wait(conn, deadline, |ev| match ev {
        Event::SelectionNotify(n) if n.requestor == window && n.target == target => {
            Some(n.property)
        }
        Event::SelectionNotify(n) if n.requestor != window => {
            asking.answered(conn, n.requestor);
            None
        }
        _ => None,
    })?;
    if property == x11rb::NONE {
        return Ok(None);
    }
    let max = proto::MAX_FRAME_LEN;
    let get = |delete: bool| -> Result<_, ClipError> {
        conn.get_property(
            delete,
            window,
            atoms.prop,
            AtomEnum::ANY,
            0,
            (max / 4 + 1) as u32,
        )
        .map_err(os)?
        .reply()
        .map_err(os)
    };
    let first = get(true)?;
    if first.type_ != atoms.incr {
        // More than was asked for is left in the property.
        let len = first.value.len() + first.bytes_after as usize;
        if len > max {
            return Err(ClipError::TooLarge { len, max });
        }
        return Ok(Some(first.value));
    }
    // INCR: the owner writes the contents piece by piece, each after the last
    // was read (deleted); an empty piece ends them.
    conn.flush().map_err(os)?;
    let mut out = Vec::new();
    let end = Instant::now() + asking.incr_wait;
    loop {
        let deadline = end.min(Instant::now() + READ_WAIT);
        wait(conn, deadline, |ev| match ev {
            Event::PropertyNotify(p)
                if p.window == window && p.atom == atoms.prop && p.state == Property::NEW_VALUE =>
            {
                Some(())
            }
            _ => None,
        })?;
        let piece = get(true)?;
        if piece.value.is_empty() {
            return Ok(Some(out));
        }
        out.extend_from_slice(&piece.value);
        if out.len() > max {
            return Err(ClipError::TooLarge {
                len: out.len(),
                max,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    /// Held by a test that uses the X server's clipboard, which the tests
    /// share.
    fn display() -> MutexGuard<'static, ()> {
        static DISPLAY: Mutex<()> = Mutex::new(());
        DISPLAY.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn copied_files_are_offered_as_gnome_and_mate_files_uris_and_paths() {
        let paths = vec![PathBuf::from("/tmp/a b.txt"), PathBuf::from("/home/u/dir")];
        let offered = offer_files(&paths, false);
        let get = |m: &str| {
            offered
                .iter()
                .find(|(t, _)| t == m)
                .map(|(_, d)| String::from_utf8(d.clone()).unwrap())
                .unwrap()
        };
        let types: Vec<&str> = offered.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(types, [GNOME_FILES, MATE_FILES, MIME_FILES, MIME_TEXT]);
        assert_eq!(
            get(GNOME_FILES),
            "copy\nfile:///tmp/a%20b.txt\nfile:///home/u/dir"
        );
        // Caja splits on new lines and wants `copy` or `cut` first, with no
        // empty line after the last URI.
        assert_eq!(get(MATE_FILES), get(GNOME_FILES));
        assert_eq!(
            get(MIME_FILES),
            "file:///tmp/a%20b.txt\r\nfile:///home/u/dir\r\n"
        );
        assert_eq!(get(MIME_TEXT), "/tmp/a b.txt\n/home/u/dir");
        // What is offered reads back as the same files.
        assert_eq!(
            parse_files(true, get(GNOME_FILES).as_bytes()),
            Some(paths.clone())
        );
        assert_eq!(parse_files(false, get(MIME_FILES).as_bytes()), Some(paths));
    }

    #[test]
    fn file_lists_from_other_programs_are_parsed() {
        let p = |s: &str| PathBuf::from(s);
        // Nautilus and Thunar: a verb, then URIs; a cut is taken as a copy.
        assert_eq!(
            parse_files(true, b"cut\nfile:///home/u/x%C3%A9.png\nfile:///etc/hosts"),
            Some(vec![p("/home/u/x\u{e9}.png"), p("/etc/hosts")])
        );
        assert_eq!(parse_files(true, b"move\nfile:///etc/hosts"), None);
        // text/uri-list, comments and a missing last line end included.
        assert_eq!(
            parse_files(false, b"# from a file manager\r\nfile:///a\r\nfile:///b"),
            Some(vec![p("/a"), p("/b")])
        );
        // Anything that is not a local file keeps the list from being shared.
        assert_eq!(
            parse_files(false, b"file:///a\nhttps://example.com/b"),
            None
        );
        assert_eq!(parse_files(false, b""), None);
    }

    /// What is put right after the clipboard was emptied stays offered: the
    /// `SelectionClear` that emptying sends this side, read after, does not
    /// take it away. Needs an X server (`DISPLAY`).
    #[test]
    fn what_is_put_right_after_emptying_stays_offered() {
        let _display = display();
        let mut clip = match X11Clipboard::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("no X server here ({e}): X11 clipboard test skipped");
                return;
            }
        };
        let first = vec![(MIME_TEXT.to_owned(), b"first".to_vec())];
        let second = vec![(MIME_TEXT.to_owned(), b"second".to_vec())];
        clip.set(first.clone()).unwrap();
        assert_eq!(clip.clear(crate::fingerprint(&first).unwrap()), Ok(true));
        clip.set(second.clone()).unwrap();
        thread::sleep(Duration::from_millis(500));
        let mut reader = open_reader().unwrap();
        let Read::Formats(got, _) = read(&mut reader).unwrap() else {
            panic!("read as a secret");
        };
        assert_eq!(got, second);
    }

    /// Emptying the clipboard leaves it to another program that took it
    /// since, its change not read yet. Needs an X server (`DISPLAY`).
    #[test]
    fn emptying_leaves_the_clipboard_another_program_took() {
        let _display = display();
        let (conn, window, atoms) = match open() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("no X server here ({e}): X11 clipboard test skipped");
                return;
            }
        };
        let mut owner = Owner {
            conn,
            window,
            atoms,
            reader: open_reader().unwrap(),
            gate: Arc::new(Gate::new()),
            offered: Formats::new(),
        };
        owner.take(vec![(MIME_TEXT.to_owned(), b"mine".to_vec())]);
        assert!(owner.owns());
        let (other, other_window, other_atoms) = open().unwrap();
        let clipboard = other_atoms.clipboard;
        other
            .set_selection_owner(other_window, clipboard, x11rb::CURRENT_TIME)
            .unwrap();
        let owner_now = || {
            other
                .get_selection_owner(clipboard)
                .unwrap()
                .reply()
                .unwrap()
                .owner
        };
        assert_eq!(owner_now(), other_window);
        owner.take(Formats::new());
        assert_eq!(owner_now(), other_window, "left to the other program");
        assert!(owner.offered.is_empty());
    }

    /// What another program copied stays there when something older of the
    /// peer's comes to be put while it is read, however long that program
    /// takes to hand it over. Needs an X server (`DISPLAY`).
    #[test]
    fn a_copy_being_read_is_not_put_over_by_an_older_one() {
        let _display = display();
        let mut clip = match X11Clipboard::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("no X server here ({e}): X11 clipboard test skipped");
                return;
            }
        };
        let text = |t: &str| vec![(MIME_TEXT.to_owned(), t.as_bytes().to_vec())];
        let newer = Arc::new(AtomicBool::new(false));
        let n = newer.clone();
        clip.watch(Box::new(move |_| {
            n.store(true, Ordering::SeqCst);
            true
        }));
        let (conn, window, atoms) = open().unwrap();
        let mut other = Owner {
            conn,
            window,
            atoms,
            reader: open_reader().unwrap(),
            gate: Arc::new(Gate::new()),
            offered: Formats::new(),
        };
        other.take(text("newer"));
        thread::sleep(Duration::from_millis(100));
        let put = thread::spawn(move || {
            let old = text("older");
            let fp = crate::fingerprint(&old);
            let r = clip.put(old, fp, &|| !newer.load(Ordering::SeqCst));
            (clip, r)
        });
        thread::sleep(Duration::from_millis(100));
        // Only now does it answer.
        let (_sets, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Wake::new().unwrap());
        let (stop2, wake2) = (stop.clone(), wake.clone());
        let answers = thread::spawn(move || other.run(&rx, &stop2, &wake2));
        let (_clip, r) = put.join().unwrap();
        thread::sleep(Duration::from_millis(100));
        let Read::Formats(got, _) = read(&mut open_reader().unwrap()).unwrap() else {
            panic!("read as a secret");
        };
        stop.store(true, Ordering::Release);
        wake.wake();
        answers.join().unwrap();
        assert_eq!(r, Ok(false));
        assert_eq!(got, text("newer"));
    }

    /// Files copied in PCManFM read as files: libfm ends both of its lists
    /// with a NUL byte. Needs an X server (`DISPLAY`).
    #[test]
    fn files_copied_in_pcmanfm_are_read() {
        let _display = display();
        let (conn, window, atoms) = match open() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("no X server here ({e}): X11 clipboard test skipped");
                return;
            }
        };
        let mut owner = Owner {
            conn,
            window,
            atoms,
            reader: open_reader().unwrap(),
            gate: Arc::new(Gate::new()),
            offered: Formats::new(),
        };
        let (sets, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Wake::new().unwrap());
        let (stop2, wake2) = (stop.clone(), wake.clone());
        let thread = thread::spawn(move || owner.run(&rx, &stop2, &wake2));
        // As PCManFM 1.4.0 (libfm 1.4.1) offered two copied files.
        let gnome = b"copy\nfile:///home/u/a.txt\nfile:///home/u/b%20c.txt\0".to_vec();
        let uris = b"file:///home/u/a.txt\r\nfile:///home/u/b%20c.txt\0".to_vec();
        let paths = vec![
            PathBuf::from("/home/u/a.txt"),
            PathBuf::from("/home/u/b c.txt"),
        ];
        let mut reader = open_reader().unwrap();
        for offered in [
            vec![
                (MIME_FILES.to_owned(), uris.clone()),
                (GNOME_FILES.to_owned(), gnome),
            ],
            vec![(MIME_FILES.to_owned(), uris)],
        ] {
            sets.send(offered).unwrap();
            wake.wake();
            thread::sleep(Duration::from_millis(500));
            let Read::Formats(got, _) = read(&mut reader).unwrap() else {
                panic!("read as a secret");
            };
            assert_eq!(files::files_of(&got), Some(paths.clone()));
        }
        stop.store(true, Ordering::Release);
        wake.wake();
        thread.join().unwrap();
    }

    /// Files put with [`mark::kde_secret_hint`] offer it, for clipboard
    /// history to leave them out; without it they read back as files.
    /// Needs an X server (`DISPLAY`).
    #[test]
    fn files_put_with_the_kde_hint_offer_it() {
        let _display = display();
        let mut clip = match X11Clipboard::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("no X server here ({e}): X11 clipboard test skipped");
                return;
            }
        };
        let paths = vec![PathBuf::from("/tmp/floe-x11-hint/a.bin")];
        let listed = vec![(MIME_FILES.to_owned(), files::uri_list(&paths))];
        let mut kept_out = listed.clone();
        kept_out.push(mark::kde_secret_hint());
        clip.set(kept_out).unwrap();
        thread::sleep(Duration::from_millis(500));
        let mut reader = open_reader().unwrap();
        assert!(matches!(read(&mut reader).unwrap(), Read::Secret(_)));

        clip.set(listed.clone()).unwrap();
        thread::sleep(Duration::from_millis(500));
        let Read::Formats(got, _) = read(&mut reader).unwrap() else {
            panic!("read as a secret");
        };
        assert_eq!(files::files_of(&got), Some(paths));
    }

    /// A program's window owning the selection, to answer by hand.
    struct Program {
        conn: RustConnection,
        window: Window,
        atoms: Atoms,
    }

    impl Program {
        /// `None` when there is no X server.
        fn open() -> Option<Program> {
            match open() {
                Ok((conn, window, atoms)) => Some(Program {
                    conn,
                    window,
                    atoms,
                }),
                Err(e) => {
                    eprintln!("no X server here ({e}): X11 clipboard test skipped");
                    None
                }
            }
        }

        fn copy(&self) {
            self.conn
                .set_selection_owner(self.window, self.atoms.clipboard, x11rb::CURRENT_TIME)
                .unwrap();
            self.conn.get_input_focus().unwrap().reply().unwrap();
        }

        /// The next request, `None` when none comes for a second.
        fn asked(&self) -> Option<SelectionRequestEvent> {
            let deadline = Instant::now() + Duration::from_secs(1);
            wait(&self.conn, deadline, |ev| match ev {
                Event::SelectionRequest(r) => Some(*r),
                _ => None,
            })
            .ok()
        }

        /// Answers `req` with its property holding `bytes` as `type_`.
        fn answer(&self, req: &SelectionRequestEvent, type_: Atom, format: u8, bytes: &[u8]) {
            let units = bytes.len() as u32 / u32::from(format / 8);
            self.conn
                .change_property(
                    PropMode::REPLACE,
                    req.requestor,
                    req.property,
                    type_,
                    format,
                    units,
                    bytes,
                )
                .unwrap()
                .check()
                .expect("the window that asked is still there");
            self.notify(req);
        }

        /// Tells that the property of `req` holds the answer.
        fn notify(&self, req: &SelectionRequestEvent) {
            let notify = SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: req.time,
                requestor: req.requestor,
                selection: req.selection,
                target: req.target,
                property: req.property,
            };
            self.conn
                .send_event(false, req.requestor, EventMask::NO_EVENT, notify)
                .unwrap();
            self.conn.flush().unwrap();
        }

        /// Answers `req` for a copied `text`.
        fn answer_text(&self, req: &SelectionRequestEvent, text: &str) {
            if req.target == self.atoms.targets {
                let utf8 = self.atoms.utf8.to_ne_bytes();
                self.answer(req, AtomEnum::ATOM.into(), 32, &utf8);
            } else {
                self.answer(req, req.target, 8, text.as_bytes());
            }
        }
    }

    /// A program that answers only after the read gave up on it leaves the
    /// copies after it to be read as they are. Needs an X server
    /// (`DISPLAY`).
    #[test]
    fn a_late_answer_is_not_taken_for_the_next_one() {
        let _display = display();
        let Some(program) = Program::open() else {
            return;
        };
        let mut reader = open_reader().unwrap();
        program.copy();
        assert!(read(&mut reader).is_err(), "no answer in time");
        // It answers before the next copy is read.
        let first = program.asked().unwrap();
        program.answer_text(&first, "late");
        let answers = thread::spawn(move || {
            while let Some(req) = program.asked() {
                thread::sleep(Duration::from_millis(20));
                program.answer_text(&req, "next");
            }
        });
        for _ in 0..2 {
            let Read::Formats(got, _) = read(&mut reader).unwrap() else {
                panic!("read as a secret");
            };
            assert_eq!(got, [(MIME_TEXT.to_owned(), b"next".to_vec())]);
        }
        assert!(reader.1.late.is_empty(), "the window answered to is gone");
        answers.join().unwrap();
    }

    /// What reading a copy of text, HTML and a picture gives, the program
    /// answering only for the types of `given`; `None` without an X server.
    fn read_given(given: &[(&'static str, usize)]) -> Option<(Result<Read, ClipError>, Duration)> {
        let program = Program::open()?;
        let mut reader = open_reader().unwrap();
        program.copy();
        let a = &program.atoms;
        let types = [(MIME_TEXT, a.utf8), (MIME_HTML, a.html), (MIME_PNG, a.png)];
        let given = given.to_vec();
        let answers = thread::spawn(move || {
            let mut asked = Vec::new();
            let deadline = Instant::now() + READ_WAIT * 4;
            while Instant::now() < deadline {
                let Some(req) = program.asked() else {
                    if asked.is_empty() || asked.last() == Some(&MIME_PNG) {
                        break;
                    }
                    continue;
                };
                if req.target == program.atoms.targets {
                    let all: Vec<u8> = types.iter().flat_map(|t| t.1.to_ne_bytes()).collect();
                    program.answer(&req, AtomEnum::ATOM.into(), 32, &all);
                    continue;
                }
                let mime = types.iter().find(|t| t.1 == req.target).unwrap().0;
                asked.push(mime);
                if let Some((_, len)) = given.iter().find(|(m, _)| *m == mime) {
                    // One property, whatever the X server takes at once.
                    for piece in vec![b'x'; *len].chunks(2 << 20) {
                        let (to, prop) = (req.requestor, req.property);
                        let mode = PropMode::APPEND;
                        let conn = &program.conn;
                        conn.change_property8(mode, to, prop, req.target, piece)
                            .unwrap();
                    }
                    program.notify(&req);
                }
            }
        });
        let started = Instant::now();
        let got = read(&mut reader);
        let took = started.elapsed();
        answers.join().unwrap();
        Some((got, took))
    }

    /// A type the copying program does not hand over in time, or that is too
    /// large, is left out, and the others are read. Needs an X server
    /// (`DISPLAY`).
    #[test]
    fn a_type_not_handed_over_leaves_the_others_to_be_read() {
        let _display = display();
        // Some X servers start over once no program is connected.
        let kept = open();
        let of = |mime: &str, len: usize| (mime.to_owned(), vec![b'x'; len]);
        let Some((got, _)) = read_given(&[(MIME_TEXT, 5), (MIME_PNG, 9)]) else {
            return;
        };
        let Ok(Read::Formats(got, left)) = got else {
            panic!("nothing read");
        };
        assert_eq!(got, [of(MIME_TEXT, 5), of(MIME_PNG, 9)]);
        assert!(left.is_empty(), "{left:?}");

        // A program that hangs is not asked for all of them.
        let (got, took) = read_given(&[]).unwrap();
        assert!(matches!(got, Err(ClipError::Os(_))));
        assert!(took < READ_WAIT * 3, "{took:?}");

        // In one property, more than may be sent.
        let over = proto::MAX_FRAME_LEN + 4;
        let (got, _) = read_given(&[(MIME_TEXT, 5), (MIME_HTML, 7), (MIME_PNG, over)]).unwrap();
        let Ok(Read::Formats(got, left)) = got else {
            panic!("nothing read");
        };
        assert_eq!(got, [of(MIME_TEXT, 5), of(MIME_HTML, 7)]);
        assert_eq!(left, [MIME_PNG]);
        drop(kept);
    }

    /// Contents that go on coming piece by piece without an end are given
    /// up on. Needs an X server (`DISPLAY`).
    #[test]
    fn pieces_that_never_end_are_given_up_on() {
        let _display = display();
        let Some(program) = Program::open() else {
            return;
        };
        let mut reader = open_reader().unwrap();
        reader.1.incr_wait = Duration::from_millis(600);
        program.copy();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let pieces = thread::spawn(move || {
            let req = program.asked().unwrap();
            program.answer(&req, program.atoms.incr, 32, &1u32.to_ne_bytes());
            let started = Instant::now();
            while !stop2.load(Ordering::Acquire) && started.elapsed() < Duration::from_secs(4) {
                thread::sleep(Duration::from_millis(100));
                program
                    .conn
                    .change_property8(
                        PropMode::REPLACE,
                        req.requestor,
                        req.property,
                        req.target,
                        b"x",
                    )
                    .unwrap();
                program.conn.flush().unwrap();
            }
        });
        let started = Instant::now();
        let (conn, asking, atoms) = &mut reader;
        assert!(fetch(conn, asking, atoms, atoms.png).is_err());
        let took = started.elapsed();
        stop.store(true, Ordering::Release);
        pieces.join().unwrap();
        assert!(took < Duration::from_secs(2), "gave up after {took:?}");
    }

    /// What reading the files a program copied gives, their list handed
    /// over in pieces of 1 MiB; `None` without an X server.
    fn read_in_pieces(list: Vec<u8>) -> Option<Read> {
        let program = Program::open()?;
        let mut reader = open_reader().unwrap();
        program.copy();
        let answers = thread::spawn(move || {
            let req = program.asked().unwrap();
            let targets = program.atoms.uri_list.to_ne_bytes();
            program.answer(&req, AtomEnum::ATOM.into(), 32, &targets);
            let req = program.asked().unwrap();
            let mask = x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE);
            program
                .conn
                .change_window_attributes(req.requestor, &mask)
                .unwrap();
            program.answer(&req, program.atoms.incr, 32, &1u32.to_ne_bytes());
            for piece in list.chunks(1 << 20).chain([&[][..]]) {
                let deadline = Instant::now() + READ_WAIT;
                let read = wait(&program.conn, deadline, |ev| match ev {
                    Event::PropertyNotify(p)
                        if p.atom == req.property && p.state == Property::DELETE =>
                    {
                        Some(())
                    }
                    _ => None,
                });
                if read.is_err() {
                    return;
                }
                let r = program.conn.change_property8(
                    PropMode::REPLACE,
                    req.requestor,
                    req.property,
                    req.target,
                    piece,
                );
                r.unwrap().check().unwrap();
            }
        });
        let got = read(&mut reader).unwrap();
        answers.join().unwrap();
        Some(got)
    }

    /// As many copied files as one copy may have are read, with paths of a
    /// usual length. Needs an X server (`DISPLAY`).
    #[test]
    fn a_list_of_as_many_files_as_a_copy_takes_is_read() {
        let _display = display();
        let paths: Vec<PathBuf> = (0..files::MAX_ENTRIES)
            .map(|i| {
                format!("/home/user/Pictures/a folder of many pictures/picture {i:06}.jpeg").into()
            })
            .collect();
        let list = files::uri_list(&paths);
        assert!(list.len() > 8 << 20, "{}", list.len());
        let Some(got) = read_in_pieces(list) else {
            return;
        };
        let Read::Formats(got, _) = got else {
            panic!("read as a secret");
        };
        assert!(files::files_of(&got) == Some(paths));
    }

    /// A list of files longer than is read is not sent, and the user hears
    /// of it. Needs an X server (`DISPLAY`).
    #[test]
    fn a_list_of_files_too_long_to_read_is_told() {
        let _display = display();
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = told.clone();
        files::report_to(Some(Arc::new(move |n: &files::Notice| {
            t.lock().unwrap().push(n.to_owned());
        })));
        let got = read_in_pieces(vec![b'a'; FILES_MAX + 1]);
        files::report_to(None);
        let Some(got) = got else {
            return;
        };
        assert!(matches!(got, Read::Formats(f, _) if f.is_empty()));
        assert!(
            told.lock()
                .unwrap()
                .iter()
                .any(|n| matches!(n, files::Notice::NotSent { .. }))
        );
    }
}
