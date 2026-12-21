//! wlroots desktops (Sway, Hyprland, river, Wayfire): the clipboard through
//! the data-control protocol, `ext_data_control_v1` or, on compositors without
//! it, `zwlr_data_control_v1`, on a Wayland connection of its own.
//!
//! Read and written: text, HTML and PNG, and copied files (`text/uri-list`,
//! GNOME Files' `x-special/gnome-copied-files` and Caja's
//! `x-special/mate-copied-files`), offered under the same types as on the
//! portal (see `crate::portal`).
//!
//! The selection is the seat's clipboard. A change is read when the
//! compositor announces a selection that is not this side's own (its data
//! source still in place); each type is read through a pipe on a thread of
//! its own, so a slow program does not hold up the connection. No selection
//! is a clipboard emptied ([`Gate::emptied`]; the compositor also gives none
//! when the program that copied goes away), and a copy offering
//! [`mark::KDE_HINT`] as `secret` is not read ([`Gate::secret`]). What the
//! peer sent is offered by a data source; programs that paste it get the
//! bytes written to their pipe, again on a thread of their own. What the
//! clipboard held when this side started is not reported, as on the other
//! backends.

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::data_control::v1::client as ext;
use wayland_protocols_wlr::data_control::v1::client as zwlr;

use crate::convert::{normalize_html, normalize_text};
use crate::files::{self, MIME_FILES};
use crate::portal::{
    FILES_MAX, PIPE_WAIT, offer, offer_files, parse_files, pick, pick_files, read_all, write_all,
};
use crate::{ClipError, Clipboard, Formats, Gate, MIME_HTML, MIME_TEXT, OnChange, mark};

/// How often the clipboard thread looks for requests from this side and for
/// Wayland events.
const TICK: Duration = Duration::from_millis(20);

fn os(e: impl std::fmt::Display) -> ClipError {
    ClipError::Os(e.to_string())
}

/// The data-control manager the compositor offers.
#[derive(Clone)]
enum Manager {
    Ext(ext::ext_data_control_manager_v1::ExtDataControlManagerV1),
    Wlr(zwlr::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1),
}

enum Device {
    Ext(ext::ext_data_control_device_v1::ExtDataControlDeviceV1),
    Wlr(zwlr::zwlr_data_control_device_v1::ZwlrDataControlDeviceV1),
}

#[derive(Clone)]
enum Source {
    Ext(ext::ext_data_control_source_v1::ExtDataControlSourceV1),
    Wlr(zwlr::zwlr_data_control_source_v1::ZwlrDataControlSourceV1),
}

/// What another program offers; it lives until [`Offer::destroy`].
#[derive(Clone)]
enum Offer {
    Ext(ext::ext_data_control_offer_v1::ExtDataControlOfferV1),
    Wlr(zwlr::zwlr_data_control_offer_v1::ZwlrDataControlOfferV1),
}

impl Manager {
    fn name(&self) -> &'static str {
        match self {
            Manager::Ext(_) => "ext_data_control_v1",
            Manager::Wlr(_) => "zwlr_data_control_v1",
        }
    }

    fn device(&self, seat: &wl_seat::WlSeat, qh: &QueueHandle<State>) -> Device {
        match self {
            Manager::Ext(m) => Device::Ext(m.get_data_device(seat, qh, ())),
            Manager::Wlr(m) => Device::Wlr(m.get_data_device(seat, qh, ())),
        }
    }

    fn source(&self, qh: &QueueHandle<State>) -> Source {
        match self {
            Manager::Ext(m) => Source::Ext(m.create_data_source(qh, ())),
            Manager::Wlr(m) => Source::Wlr(m.create_data_source(qh, ())),
        }
    }
}

impl Device {
    fn set_selection(&self, source: &Source) {
        match (self, source) {
            (Device::Ext(d), Source::Ext(s)) => d.set_selection(Some(s)),
            (Device::Wlr(d), Source::Wlr(s)) => d.set_selection(Some(s)),
            // A source always comes from the same manager as the device.
            _ => {}
        }
    }

    /// Leaves the clipboard empty.
    fn unset_selection(&self) {
        match self {
            Device::Ext(d) => d.set_selection(None),
            Device::Wlr(d) => d.set_selection(None),
        }
    }
}

impl Source {
    fn id(&self) -> ObjectId {
        match self {
            Source::Ext(s) => s.id(),
            Source::Wlr(s) => s.id(),
        }
    }

    fn offer(&self, mime: &str) {
        match self {
            Source::Ext(s) => s.offer(mime.to_owned()),
            Source::Wlr(s) => s.offer(mime.to_owned()),
        }
    }

    fn destroy(&self) {
        match self {
            Source::Ext(s) => s.destroy(),
            Source::Wlr(s) => s.destroy(),
        }
    }
}

impl Offer {
    fn id(&self) -> ObjectId {
        match self {
            Offer::Ext(o) => o.id(),
            Offer::Wlr(o) => o.id(),
        }
    }

    fn receive(&self, mime: &str, fd: impl AsFd) {
        match self {
            Offer::Ext(o) => o.receive(mime.to_owned(), fd.as_fd()),
            Offer::Wlr(o) => o.receive(mime.to_owned(), fd.as_fd()),
        }
    }

    fn destroy(&self) {
        match self {
            Offer::Ext(o) => o.destroy(),
            Offer::Wlr(o) => o.destroy(),
        }
    }
}

/// What the Wayland events update; owned by the clipboard thread.
struct State {
    conn: Connection,
    gate: Arc<Gate>,
    /// Offers announced and not yet made the selection, with their types.
    offers: HashMap<ObjectId, (Offer, Vec<String>)>,
    /// This side's data source while it is the selection, and its data by
    /// every type offered.
    own: Option<(Source, Arc<HashMap<String, Arc<[u8]>>>)>,
    /// Still taking in what the clipboard held at the start.
    starting: bool,
    /// Why the clipboard stopped working, once it did.
    ended: Option<String>,
}

impl State {
    fn data_offer(&mut self, offer: Offer) {
        self.offers.insert(offer.id(), (offer, Vec::new()));
    }

    fn offered_type(&mut self, offer: ObjectId, mime: String) {
        if let Some((_, types)) = self.offers.get_mut(&offer) {
            types.push(mime);
        }
    }

    /// A new selection; `None` when the clipboard was emptied.
    fn selection(&mut self, offer: Option<ObjectId>) {
        let Some(id) = offer else {
            if !self.starting && self.own.is_none() {
                let generation = self.gate.begin_read();
                self.gate.emptied(generation);
            }
            return;
        };
        let Some((offer, types)) = self.offers.remove(&id) else {
            return;
        };
        if self.starting || self.own.is_some() {
            // What was there before, or this side's own source.
            offer.destroy();
            return;
        }
        let generation = self.gate.begin_read();
        let (conn, gate) = (self.conn.clone(), self.gate.clone());
        let r = thread::Builder::new()
            .name("clip-read".into())
            .spawn(move || {
                let read = read_offer(&conn, &offer, &types);
                offer.destroy();
                let _ = conn.flush();
                match read {
                    Read::Formats(formats) => {
                        gate.deliver(generation, formats);
                    }
                    Read::Secret(text) => {
                        gate.secret(generation, mark::KDE_HINT, text);
                    }
                    Read::TooLarge => {
                        gate.deliver(generation, Formats::new());
                    }
                }
            });
        if let Err(e) = r {
            eprintln!("clip: reading the clipboard: {e}");
        }
    }

    /// The primary selection is not shared.
    fn primary_selection(&mut self, offer: Option<ObjectId>) {
        if let Some((offer, _)) = offer.and_then(|id| self.offers.remove(&id)) {
            offer.destroy();
        }
    }

    /// A program pastes what this side offers as `mime`.
    fn send(&mut self, source: ObjectId, mime: String, fd: OwnedFd) {
        let data = match &self.own {
            Some((s, data)) if s.id() == source => data.get(&mime).cloned(),
            _ => None,
        };
        let Some(data) = data else {
            // Dropping the pipe tells the program there is nothing.
            return;
        };
        let r = thread::Builder::new()
            .name("clip-write".into())
            .spawn(move || {
                if let Err(e) = write_all(fd, &data, PIPE_WAIT) {
                    eprintln!("clip: serving clipboard {mime}: {e}");
                }
            });
        if let Err(e) = r {
            eprintln!("clip: serving the clipboard: {e}");
        }
    }

    /// Another program took the selection, or the source was replaced.
    fn cancelled(&mut self, source: ObjectId) {
        if self.own.as_ref().is_some_and(|(s, _)| s.id() == source) {
            if let Some((s, _)) = self.own.take() {
                s.destroy();
            }
        }
    }
}

/// What [`read_offer`] read.
enum Read {
    Formats(Formats),
    /// Offered with [`mark::KDE_HINT`] as `secret`, with its text (empty
    /// when not read), for its digest only (see `Gate::secret`).
    Secret(Vec<u8>),
    /// A type larger than may be sent.
    TooLarge,
}

/// Reads the types worth sharing from `offer`: the file list, else text, HTML
/// and PNG.
fn read_offer(conn: &Connection, offer: &Offer, types: &[String]) -> Read {
    if let Some(hint) = mark::kde_hint(types) {
        // Not read, it is taken for a secret: a copy kept back rather
        // than a password sent.
        let secret = match receive(conn, offer, hint, 64) {
            Ok(v) => mark::kde_secret(&v),
            Err(e) => {
                eprintln!("clip: reading clipboard {hint}: {e}");
                true
            }
        };
        if secret {
            let text = pick(types)
                .into_iter()
                .find(|(c, _)| *c == MIME_TEXT)
                .and_then(|(_, mime)| receive(conn, offer, &mime, proto::MAX_FRAME_LEN).ok())
                .unwrap_or_default();
            return Read::Secret(text);
        }
    }
    let mut formats = Formats::new();
    if let Some(mime) = pick_files(types) {
        let paths = receive(conn, offer, mime, FILES_MAX).map(|d| parse_files(mime, &d));
        match paths {
            Ok(Some(paths)) => formats.push((MIME_FILES.to_owned(), files::uri_list(&paths))),
            Ok(None) => {}
            Err(e) => eprintln!("clip: reading clipboard {mime}: {e}"),
        }
    }
    for (canonical, mime) in pick(types) {
        match receive(conn, offer, &mime, proto::MAX_FRAME_LEN) {
            Ok(data) => {
                let data = match canonical {
                    MIME_TEXT => normalize_text(&data),
                    MIME_HTML => normalize_html(&data),
                    _ => data,
                };
                formats.push((canonical.to_owned(), data));
            }
            Err(e) if e.kind() == ErrorKind::InvalidData => {
                eprintln!("clip: clipboard {mime} {e}; not sent");
                return Read::TooLarge;
            }
            Err(e) => eprintln!("clip: reading clipboard {mime}: {e}"),
        }
    }
    Read::Formats(formats)
}

/// The bytes `offer` gives as `mime`, at most `limit` of them.
fn receive(conn: &Connection, offer: &Offer, mime: &str, limit: usize) -> io::Result<Vec<u8>> {
    let (reader, writer) = io::pipe()?;
    offer.receive(mime, &writer);
    conn.flush().map_err(io::Error::other)?;
    // Only the program writing it may hold the write end, or the end of the
    // data never shows.
    drop(writer);
    read_all(OwnedFd::from(reader), limit, PIPE_WAIT)
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// The `Dispatch` implementations of one data-control protocol; both have the
/// same requests and events.
macro_rules! data_control {
    ($variant:ident, $proto:ident, $manager:ident, $Manager:ident, $device:ident, $Device:ident,
     $source:ident, $Source:ident, $offer:ident, $Offer:ident) => {
        impl Dispatch<$proto::$manager::$Manager, ()> for State {
            fn event(
                _: &mut Self,
                _: &$proto::$manager::$Manager,
                _: $proto::$manager::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }

        impl Dispatch<$proto::$device::$Device, ()> for State {
            fn event(
                state: &mut Self,
                _: &$proto::$device::$Device,
                event: $proto::$device::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                use $proto::$device::Event;
                match event {
                    Event::DataOffer { id } => state.data_offer(Offer::$variant(id)),
                    Event::Selection { id } => state.selection(id.map(|o| o.id())),
                    Event::PrimarySelection { id } => {
                        state.primary_selection(id.map(|o| o.id()))
                    }
                    Event::Finished => {
                        state.ended = Some("the compositor ended the clipboard device".into())
                    }
                    _ => {}
                }
            }

            event_created_child!(State, $proto::$device::$Device, [
                $proto::$device::EVT_DATA_OFFER_OPCODE => ($proto::$offer::$Offer, ()),
            ]);
        }

        impl Dispatch<$proto::$offer::$Offer, ()> for State {
            fn event(
                state: &mut Self,
                offer: &$proto::$offer::$Offer,
                event: $proto::$offer::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let $proto::$offer::Event::Offer { mime_type } = event {
                    state.offered_type(offer.id(), mime_type);
                }
            }
        }

        impl Dispatch<$proto::$source::$Source, ()> for State {
            fn event(
                state: &mut Self,
                source: &$proto::$source::$Source,
                event: $proto::$source::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                use $proto::$source::Event;
                match event {
                    Event::Send { mime_type, fd } => state.send(source.id(), mime_type, fd),
                    Event::Cancelled => state.cancelled(source.id()),
                    _ => {}
                }
            }
        }
    };
}

data_control!(
    Ext,
    ext,
    ext_data_control_manager_v1,
    ExtDataControlManagerV1,
    ext_data_control_device_v1,
    ExtDataControlDeviceV1,
    ext_data_control_source_v1,
    ExtDataControlSourceV1,
    ext_data_control_offer_v1,
    ExtDataControlOfferV1
);
data_control!(
    Wlr,
    zwlr,
    zwlr_data_control_manager_v1,
    ZwlrDataControlManagerV1,
    zwlr_data_control_device_v1,
    ZwlrDataControlDeviceV1,
    zwlr_data_control_source_v1,
    ZwlrDataControlSourceV1,
    zwlr_data_control_offer_v1,
    ZwlrDataControlOfferV1
);

/// The clipboard of a wlroots desktop. Dropping it stops its thread.
pub struct WlrClipboard {
    gate: Arc<Gate>,
    sets: Sender<Formats>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    protocol: &'static str,
}

impl WlrClipboard {
    /// Connects to the compositor (`WAYLAND_DISPLAY`) and takes the
    /// clipboard of its first seat. Fails when the compositor offers no
    /// data-control protocol.
    pub fn new() -> Result<Self, ClipError> {
        let gate = Arc::new(Gate::new());
        let mut owner = Owner::connect(gate.clone())?;
        let protocol = owner.manager.name();
        let stop = Arc::new(AtomicBool::new(false));
        let (sets, rx) = mpsc::channel();
        let stop2 = stop.clone();
        let thread = thread::Builder::new()
            .name("wlr-clipboard".into())
            .spawn(move || owner.run(&rx, &stop2))
            .map_err(os)?;
        Ok(WlrClipboard {
            gate,
            sets,
            stop,
            thread: Some(thread),
            protocol,
        })
    }

    /// The data-control protocol in use, for the log.
    pub fn protocol(&self) -> &'static str {
        self.protocol
    }
}

impl Drop for WlrClipboard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Clipboard for WlrClipboard {
    fn sharing(&self) -> Option<crate::Sharing> {
        Some(self.gate.sharing())
    }

    fn watch(&mut self, on_change: OnChange) {
        self.gate.watch(on_change);
    }

    fn set(&mut self, formats: Formats) -> Result<(), ClipError> {
        let items = match files::files_of(&formats) {
            Some(paths) => {
                let mut items = vec![(MIME_FILES.to_owned(), files::uri_list(&paths))];
                if mark::kde_secret_in(&formats) {
                    items.push(mark::kde_secret_hint());
                }
                items
            }
            None => crate::usable(formats)?,
        };
        self.gate.peer_set(&items);
        self.sets.send(items).map_err(|_| ClipError::Closed)
    }

    fn clear(&mut self, fp: u64) -> Result<bool, ClipError> {
        if !self.gate.peer_clear(fp) {
            return Ok(false);
        }
        // Nothing to offer: the clipboard thread empties the selection.
        self.sets
            .send(Formats::new())
            .map_err(|_| ClipError::Closed)?;
        Ok(true)
    }
}

/// The clipboard thread: reads the Wayland events and makes what the peer
/// sent the selection.
struct Owner {
    queue: EventQueue<State>,
    state: State,
    manager: Manager,
    device: Device,
}

impl Owner {
    /// Connects to the compositor (`WAYLAND_DISPLAY`) and takes the
    /// clipboard of its first seat, reporting to `gate`.
    fn connect(gate: Arc<Gate>) -> Result<Self, ClipError> {
        let conn = Connection::connect_to_env().map_err(os)?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(os)?;
        let qh = queue.handle();
        let manager = match globals.bind(&qh, 1..=1, ()) {
            Ok(m) => Manager::Ext(m),
            Err(_) => Manager::Wlr(
                globals
                    .bind(&qh, 1..=2, ())
                    .map_err(|_| os("the compositor has no data-control protocol (ext or wlr)"))?,
            ),
        };
        let seat: wl_seat::WlSeat = globals
            .bind(&qh, 1..=1, ())
            .map_err(|_| os("the compositor has no seat"))?;
        let mut state = State {
            conn: conn.clone(),
            gate,
            offers: HashMap::new(),
            own: None,
            starting: true,
            ended: None,
        };
        let device = manager.device(&seat, &qh);
        // The selection held now comes in this round trip.
        queue.roundtrip(&mut state).map_err(os)?;
        state.starting = false;
        Ok(Owner {
            queue,
            state,
            manager,
            device,
        })
    }

    fn run(&mut self, sets: &Receiver<Formats>, stop: &AtomicBool) {
        while !stop.load(Ordering::Acquire) {
            match sets.recv_timeout(TICK) {
                Ok(items) => self.take(items),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if let Err(e) = self.pump() {
                eprintln!("clip: Wayland connection: {e}");
                return;
            }
            if let Some(why) = &self.state.ended {
                eprintln!("clip: {why}");
                return;
            }
        }
        if let Some((s, _)) = self.state.own.take() {
            s.destroy();
        }
        let _ = self.queue.flush();
    }

    /// Dispatches the events that came in, without waiting for more.
    fn pump(&mut self) -> Result<(), String> {
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| e.to_string())?;
        self.queue.flush().map_err(|e| e.to_string())?;
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Makes `items` from the peer the selection; none empties it, if this
    /// side's source is still the selection.
    fn take(&mut self, items: Formats) {
        if items.is_empty() {
            // Another program may have taken the selection, the source's
            // `cancelled` not read yet: emptying would drop what it put.
            if let Err(e) = self.queue.roundtrip(&mut self.state) {
                eprintln!("clip: emptying the clipboard: {e}");
                return;
            }
            if let Some((own, _)) = self.state.own.take() {
                self.device.unset_selection();
                own.destroy();
                if let Err(e) = self.queue.flush() {
                    eprintln!("clip: emptying the clipboard: {e}");
                }
            }
            return;
        }
        let (data, types) = match files::files_of(&items) {
            Some(paths) => offer_files(&paths, mark::kde_secret_in(&items)),
            None => offer(items),
        };
        let source = self.manager.source(&self.queue.handle());
        for t in &types {
            source.offer(t);
        }
        self.device.set_selection(&source);
        if let Some((old, _)) = self.state.own.replace((source, Arc::new(data))) {
            old.destroy();
        }
        if let Err(e) = self.queue.flush() {
            eprintln!("clip: setting the clipboard: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};
    use std::time::Instant;

    /// Held by a test that uses the compositor's clipboard, which the
    /// tests share.
    fn compositor() -> MutexGuard<'static, ()> {
        static COMPOSITOR: Mutex<()> = Mutex::new(());
        COMPOSITOR.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn text(t: &str) -> Formats {
        vec![(MIME_TEXT.to_owned(), t.as_bytes().to_vec())]
    }

    /// Dispatches the events of `owner` for `wait`.
    fn pump_for(owner: &mut Owner, wait: Duration) {
        let end = Instant::now() + wait;
        while Instant::now() < end {
            owner.pump().unwrap();
            thread::sleep(TICK);
        }
    }

    /// What is put right after the clipboard was emptied stays offered,
    /// and is given to a program that pastes it. Needs a compositor with
    /// data-control (`WAYLAND_DISPLAY`).
    #[test]
    fn what_is_put_right_after_emptying_stays_offered() {
        let _compositor = compositor();
        let mut watcher = match WlrClipboard::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("no data-control here ({e}): wlroots clipboard test skipped");
                return;
            }
        };
        let seen: Arc<Mutex<Vec<Formats>>> = Arc::default();
        let s = seen.clone();
        watcher.watch(Box::new(move |f| {
            s.lock().unwrap().push(f);
            true
        }));
        let mut clip = WlrClipboard::new().unwrap();
        let first = text("first");
        let second = text("second");
        clip.set(first.clone()).unwrap();
        thread::sleep(Duration::from_millis(300));
        assert_eq!(clip.clear(crate::fingerprint(&first).unwrap()), Ok(true));
        clip.set(second.clone()).unwrap();
        thread::sleep(Duration::from_millis(800));
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.last(), Some(&second), "{seen:?}");
    }

    /// Emptying the clipboard leaves it to another program that took it
    /// since, its change not read yet. Needs a compositor with
    /// data-control (`WAYLAND_DISPLAY`).
    #[test]
    fn emptying_leaves_the_clipboard_another_program_took() {
        let _compositor = compositor();
        let mut owner = match Owner::connect(Arc::new(Gate::new())) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("no data-control here ({e}): wlroots clipboard test skipped");
                return;
            }
        };
        owner.take(text("mine"));
        pump_for(&mut owner, Duration::from_millis(200));
        assert!(owner.state.own.is_some());
        let mut other = Owner::connect(Arc::new(Gate::new())).unwrap();
        other.take(text("theirs"));
        other.queue.roundtrip(&mut other.state).unwrap();
        assert!(other.state.own.is_some());
        // The compositor took the selection from `owner`, which has not
        // read so yet.
        owner.take(Formats::new());
        pump_for(&mut owner, Duration::from_millis(300));
        pump_for(&mut other, Duration::from_millis(300));
        assert!(other.state.own.is_some(), "left to the other program");
        assert!(owner.state.own.is_none());
    }

    /// Files put with [`mark::kde_secret_hint`] offer it, so another
    /// program reads them as a secret; without it they are read as files.
    /// Needs a compositor with data-control (`WAYLAND_DISPLAY`).
    #[test]
    fn files_put_with_the_kde_hint_offer_it() {
        let _compositor = compositor();
        let mut watcher = match WlrClipboard::new() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("no data-control here ({e}): wlroots clipboard test skipped");
                return;
            }
        };
        let seen: Arc<Mutex<Vec<Formats>>> = Arc::default();
        let s = seen.clone();
        watcher.watch(Box::new(move |f| {
            s.lock().unwrap().push(f);
            true
        }));
        let mut clip = WlrClipboard::new().unwrap();
        let paths = vec![std::path::PathBuf::from("/tmp/floe-wlr-hint/a.bin")];
        let listed = vec![(MIME_FILES.to_owned(), files::uri_list(&paths))];
        let mut kept_out = listed.clone();
        kept_out.push(mark::kde_secret_hint());
        clip.set(kept_out).unwrap();
        thread::sleep(Duration::from_millis(800));
        let got = seen.lock().unwrap().clone();
        assert!(got.iter().all(|f| files::files_of(f).is_none()), "{got:?}");

        clip.set(listed).unwrap();
        thread::sleep(Duration::from_millis(800));
        let got = seen.lock().unwrap().clone();
        assert!(
            got.iter()
                .any(|f| files::files_of(f) == Some(paths.clone())),
            "{got:?}"
        );
    }
}
