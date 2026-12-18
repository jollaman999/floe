//! X11: the `CLIPBOARD` selection, through x11rb.
//!
//! Read and written: UTF-8 text (`UTF8_STRING`, `text/plain;charset=utf-8`),
//! HTML (`text/html`) and PNG (`image/png`). Copied files are not shared.
//! XFixes reports each new owner of the selection; a change whose owner is
//! this side's own window is this side's own and is not reported. Large
//! contents are read in pieces (`INCR`); contents this side offers are
//! written in one property, up to what the X server takes in one request.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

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
use crate::{ClipError, Clipboard, Formats, Gate, MIME_HTML, MIME_PNG, MIME_TEXT, OnChange};

/// How long a read waits for the owner of the selection to answer.
const READ_WAIT: Duration = Duration::from_secs(2);
/// How often the selection thread looks for requests from this side.
const TICK: Duration = Duration::from_millis(20);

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
            incr: atom(b"INCR")?,
            prop: atom(b"FLOE_SELECTION")?,
        })
    }
}

/// A connection with a window of its own, which owns or reads the selection.
fn open() -> Result<(RustConnection, Window, Atoms), ClipError> {
    let (conn, screen) = x11rb::connect(None).map_err(os)?;
    let root = conn.setup().roots[screen].root;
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
    let atoms = Atoms::new(&conn)?;
    conn.flush().map_err(os)?;
    Ok((conn, window, atoms))
}

pub struct X11Clipboard {
    gate: Arc<Gate>,
    sets: Sender<Formats>,
    stop: Arc<AtomicBool>,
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
        let reader = open()?;
        let gate = Arc::new(Gate::new());
        let stop = Arc::new(AtomicBool::new(false));
        let (sets, rx) = mpsc::channel();
        let mut owner = Owner {
            conn,
            window,
            atoms,
            reader,
            gate: gate.clone(),
            offered: Vec::new(),
        };
        let stop2 = stop.clone();
        let thread = thread::Builder::new()
            .name("x11-clipboard".into())
            .spawn(move || owner.run(&rx, &stop2))
            .map_err(os)?;
        Ok(X11Clipboard {
            gate,
            sets,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for X11Clipboard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Clipboard for X11Clipboard {
    fn watch(&mut self, on_change: OnChange) {
        self.gate.watch(on_change);
    }

    fn set(&mut self, formats: Formats) -> Result<(), ClipError> {
        let items = crate::usable(formats)?;
        self.gate.peer_set(&items);
        self.sets.send(items).map_err(|_| ClipError::Closed)
    }
}

/// The selection thread: takes the selection for what the peer sent, answers
/// other programs asking for it, and reads it when another program takes it.
struct Owner {
    conn: RustConnection,
    window: Window,
    atoms: Atoms,
    reader: (RustConnection, Window, Atoms),
    gate: Arc<Gate>,
    /// What this side offers while it owns the selection.
    offered: Formats,
}

impl Owner {
    fn run(&mut self, sets: &Receiver<Formats>, stop: &AtomicBool) {
        while !stop.load(Ordering::Acquire) {
            loop {
                match self.conn.poll_for_event() {
                    Ok(Some(ev)) => self.event(ev),
                    Ok(None) => break,
                    Err(e) => {
                        eprintln!("clip: X connection: {e}");
                        return;
                    }
                }
            }
            match sets.recv_timeout(TICK) {
                Ok(items) => self.take(items),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn take(&mut self, items: Formats) {
        self.offered = items;
        let r = self
            .conn
            .set_selection_owner(self.window, self.atoms.clipboard, x11rb::CURRENT_TIME)
            .map(|_| ())
            .and_then(|_| self.conn.flush().map_err(Into::into));
        if let Err(e) = r {
            eprintln!("clip: taking the X clipboard: {e}");
        }
    }

    fn event(&mut self, ev: Event) {
        match ev {
            Event::XfixesSelectionNotify(ev) => {
                if ev.owner == self.window || ev.owner == x11rb::NONE {
                    return;
                }
                let generation = self.gate.begin_read();
                match read(&self.reader) {
                    Ok(formats) => {
                        self.gate.deliver(generation, formats);
                    }
                    Err(e) => eprintln!("clip: reading the X clipboard: {e}"),
                }
            }
            Event::SelectionRequest(req) => self.answer(&req),
            Event::SelectionClear(_) => self.offered.clear(),
            _ => {}
        }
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
            eprintln!("clip: answering for the X clipboard: {e}");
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
            eprintln!(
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

/// Reads what the owner of the selection offers in the three shared types.
fn read((conn, window, atoms): &(RustConnection, Window, Atoms)) -> Result<Formats, ClipError> {
    let targets = fetch(conn, *window, atoms, atoms.targets)?
        .map(|b| {
            b.chunks_exact(4)
                .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
                .collect::<Vec<Atom>>()
        })
        .unwrap_or_default();
    let mut out = Formats::new();
    let text = [atoms.utf8, atoms.text_utf8]
        .into_iter()
        .find(|t| targets.contains(t));
    if let Some(t) = text
        && let Some(b) = fetch(conn, *window, atoms, t)?
    {
        out.push((MIME_TEXT.into(), normalize_text(&b)));
    }
    if targets.contains(&atoms.html)
        && let Some(b) = fetch(conn, *window, atoms, atoms.html)?
    {
        out.push((MIME_HTML.into(), normalize_html(&b)));
    }
    if targets.contains(&atoms.png)
        && let Some(b) = fetch(conn, *window, atoms, atoms.png)?
    {
        out.push((MIME_PNG.into(), b));
    }
    Ok(out)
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
        if Instant::now() >= deadline {
            return Err(os("the clipboard owner did not answer"));
        }
        thread::sleep(Duration::from_millis(2));
    }
}

/// The selection converted to `target`, or `None` when the owner refuses.
fn fetch(
    conn: &RustConnection,
    window: Window,
    atoms: &Atoms,
    target: Atom,
) -> Result<Option<Vec<u8>>, ClipError> {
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
        return Ok(Some(first.value));
    }
    // INCR: the owner writes the contents piece by piece, each after the last
    // was read (deleted); an empty piece ends them.
    conn.flush().map_err(os)?;
    let mut out = Vec::new();
    loop {
        let deadline = Instant::now() + READ_WAIT;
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
