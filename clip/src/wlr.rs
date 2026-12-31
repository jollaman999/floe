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
//! its own, so a slow program does not hold up the connection. The clipboard
//! thread sleeps in `poll` on the Wayland socket and on a [`Wake`] that
//! [`Clipboard::set`] and dropping the clipboard use, so it does not wake up
//! while nothing happens. No selection
//! is a clipboard emptied ([`Gate::emptied`]; the compositor also gives none
//! when the program that copied goes away), and a copy offering
//! [`mark::KDE_HINT`] as `secret` is not read ([`Gate::secret`]). What the
//! peer sent is offered by a data source; programs that paste it get the
//! bytes written to their pipe, again on a thread of their own. What the
//! clipboard held when this side started is not reported, as on the other
//! backends.
//!
//! Whether somebody used this computer since the peer put something (see
//! [`crate::used`]) is told through `ext_idle_notify_v1`, on compositors that
//! have it: once, by the first key or move after it.

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use proto::wake::Wake;
use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_callback, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::data_control::v1::client as ext;
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::{self, ExtIdleNotifierV1},
};
use wayland_protocols_wlr::data_control::v1::client as zwlr;

use crate::convert::{normalize_html, normalize_text};
use crate::files::{self, MIME_FILES};
use crate::portal::{
    FILES_MAX, PIPE_WAIT, POLLOUT, list_too_long, offer, offer_files, parse_files, pick,
    pick_files, read_all, ready, write_all,
};
use crate::{ClipError, Clipboard, Formats, Gate, MIME_HTML, MIME_TEXT, OnChange, mark};

/// How often requests the compositor has no room for are tried again; only
/// while it does not read.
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

/// Whether the seat was used since a change of the peer's.
struct InUse {
    /// When it began to be watched, right after the change.
    since: Instant,
    seen: Arc<AtomicU8>,
}

/// Of [`InUse::seen`]: nothing heard yet, not used since, used.
const NOT_KNOWN: u8 = 0;
const UNUSED: u8 = 1;
const USED: u8 = 2;

/// What the Wayland events update; owned by the clipboard thread.
struct State {
    requests: Arc<Requests>,
    gate: Arc<Gate>,
    /// Offers announced and not yet made the selection, with their types.
    offers: HashMap<ObjectId, (Offer, Vec<String>)>,
    /// This side's data source while it is the selection, and its data by
    /// every type offered.
    own: Option<(Source, Arc<HashMap<String, Arc<[u8]>>>)>,
    /// To be destroyed once there is room for the requests.
    offers_done: Vec<Offer>,
    sources_done: Vec<Source>,
    uses_done: Vec<ExtIdleNotificationV1>,
    /// Whether this computer was used since the peer changed the clipboard.
    in_use: Arc<Mutex<Option<InUse>>>,
    /// The compositor answered the `wl_display.sync` of [`Owner::work`].
    synced: bool,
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
            self.offers_done.push(offer);
            return;
        }
        let generation = self.gate.begin_read();
        let (requests, gate) = (self.requests.clone(), self.gate.clone());
        let r = thread::Builder::new()
            .name("clip-read".into())
            .spawn(move || {
                let read = read_offer(&requests, &offer, &types);
                let _ = requests.wait(BARE, 0, || offer.destroy());
                match read {
                    Read::Formats(formats, left) => {
                        gate.deliver_part(generation, formats, left);
                    }
                    Read::Secret(text) => {
                        gate.secret(generation, mark::KDE_HINT, text);
                    }
                }
            });
        if let Err(e) = r {
            proto::logln!("clip: reading the clipboard: {e}");
            self.gate.deliver(generation, Formats::new());
        }
    }

    /// The primary selection is not shared.
    fn primary_selection(&mut self, offer: Option<ObjectId>) {
        if let Some((offer, _)) = offer.and_then(|id| self.offers.remove(&id)) {
            self.offers_done.push(offer);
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
                    proto::logln!("clip: serving clipboard {mime}: {e}");
                }
            });
        if let Err(e) = r {
            proto::logln!("clip: serving the clipboard: {e}");
        }
    }

    /// Another program took the selection, or the source was replaced.
    fn cancelled(&mut self, source: ObjectId) {
        if self.own.as_ref().is_some_and(|(s, _)| s.id() == source) {
            if let Some((s, _)) = self.own.take() {
                self.sources_done.push(s);
            }
        }
    }
}

/// What [`read_offer`] read.
enum Read {
    /// What was read, and the types too large for it.
    Formats(Formats, Vec<&'static str>),
    /// Offered with [`mark::KDE_HINT`] as `secret`, with its text (empty
    /// when not read), for its digest only (see `Gate::secret`).
    Secret(Vec<u8>),
}

/// Reads the types worth sharing from `offer`: the file list, else text, HTML
/// and PNG.
fn read_offer(requests: &Requests, offer: &Offer, types: &[String]) -> Read {
    if let Some(hint) = mark::kde_hint(types) {
        // Not read, it is taken for a secret: a copy kept back rather
        // than a password sent.
        let secret = match receive(requests, offer, hint, 64) {
            Ok(v) => mark::kde_secret(&v),
            Err(e) => {
                proto::logln!("clip: reading clipboard {hint}: {e}");
                true
            }
        };
        if secret {
            let text = pick(types)
                .into_iter()
                .find(|(c, _)| *c == MIME_TEXT)
                .and_then(|(_, mime)| receive(requests, offer, &mime, proto::MAX_FRAME_LEN).ok())
                .unwrap_or_default();
            return Read::Secret(text);
        }
    }
    let mut formats = Formats::new();
    let mut left = Vec::new();
    if let Some(mime) = pick_files(types) {
        let paths = receive(requests, offer, mime, FILES_MAX).map(|d| parse_files(mime, &d));
        match paths {
            Ok(Some(paths)) => formats.push((MIME_FILES.to_owned(), files::uri_list(&paths))),
            Ok(None) => {}
            Err(e) if e.kind() == ErrorKind::InvalidData => {
                proto::logln!("clip: clipboard {mime} {e}; not sent");
                list_too_long();
            }
            Err(e) => proto::logln!("clip: reading clipboard {mime}: {e}"),
        }
    }
    for (canonical, mime) in pick(types) {
        match receive(requests, offer, &mime, proto::MAX_FRAME_LEN) {
            Ok(data) => {
                let data = match canonical {
                    MIME_TEXT => normalize_text(&data),
                    MIME_HTML => normalize_html(&data),
                    _ => data,
                };
                formats.push((canonical.to_owned(), data));
            }
            Err(e) if e.kind() == ErrorKind::InvalidData => {
                proto::logln!("clip: clipboard {mime} {e}; not sent");
                left.push(canonical);
            }
            Err(e) => proto::logln!("clip: reading clipboard {mime}: {e}"),
        }
    }
    Read::Formats(formats, left)
}

/// The bytes `offer` gives as `mime`, at most `limit` of them.
fn receive(requests: &Requests, offer: &Offer, mime: &str, limit: usize) -> io::Result<Vec<u8>> {
    let (reader, writer) = io::pipe()?;
    requests.wait(with_type(mime), 1, || offer.receive(mime, &writer))?;
    // Only the program writing it may hold the write end, or the end of the
    // data never shows.
    drop(writer);
    read_all(OwnedFd::from(reader), limit, PIPE_WAIT)
}

/// Most bytes and file descriptors of requests written and not taken by the
/// socket: the buffers of libwayland up to 1.22. A request with no room
/// there while the socket is full breaks the connection.
const BUFFER: usize = 4096;
const BUFFER_FDS: usize = 28;
/// A socket that is writable takes a full [`BUFFER`]. After this many
/// refusals in a row from one, the connection is broken: libwayland repeats
/// the error of a request it had no room for, which is the same one as for a
/// full socket.
const REFUSALS: u32 = 8;

/// Makes the requests on the connection, of every thread, so none is made
/// that has no room.
struct Requests {
    conn: Connection,
    unsent: Mutex<Unsent>,
}

/// What the library may still hold, at most.
#[derive(Default)]
struct Unsent {
    bytes: usize,
    fds: usize,
    /// Flushes in a row that a writable socket refused.
    refused: u32,
}

impl Requests {
    fn new(conn: Connection) -> Requests {
        Requests {
            conn,
            unsent: Mutex::default(),
        }
    }

    /// Runs `make`, whose requests have `bytes` and `fds`; false, with
    /// `make` not run, while there is no room.
    fn make(&self, bytes: usize, fds: usize, make: impl FnOnce()) -> io::Result<bool> {
        let mut u = self.unsent.lock().unwrap_or_else(|e| e.into_inner());
        if (u.bytes + bytes > BUFFER || u.fds + fds > BUFFER_FDS) && !self.send(&mut u)? {
            return Ok(false);
        }
        u.bytes += bytes;
        u.fds += fds;
        make();
        Ok(true)
    }

    /// Hands the requests to the compositor; false when the socket did not
    /// take them all.
    fn flush(&self) -> io::Result<bool> {
        self.send(&mut self.unsent.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn send(&self, u: &mut Unsent) -> io::Result<bool> {
        match self.conn.flush() {
            Ok(()) => {
                *u = Unsent::default();
                Ok(true)
            }
            Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
                if ready(&self.conn.as_fd(), POLLOUT, Duration::ZERO)? {
                    u.refused += 1;
                } else {
                    u.refused = 0;
                }
                if u.refused >= REFUSALS {
                    return Err(io::Error::other("a request found no room"));
                }
                Ok(false)
            }
            Err(e) => Err(io::Error::other(e)),
        }
    }

    /// [`Requests::make`] and [`Requests::flush`], waiting for a compositor
    /// that does not read, at most [`PIPE_WAIT`].
    fn wait(&self, bytes: usize, fds: usize, make: impl FnOnce()) -> io::Result<()> {
        let end = Instant::now() + PIPE_WAIT;
        let mut make = Some(make);
        loop {
            if make.is_some() {
                self.make(bytes, fds, || {
                    if let Some(make) = make.take() {
                        make();
                    }
                })?;
            }
            if self.flush()? && make.is_none() {
                return Ok(());
            }
            if Instant::now() >= end {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "the compositor stopped reading",
                ));
            }
            thread::sleep(TICK);
        }
    }
}

/// Bytes of a request with a new object or an object, and of one with
/// nothing.
const WITH_OBJECT: usize = 12;
const BARE: usize = 8;

/// Bytes of a request with the type `mime`.
fn with_type(mime: &str) -> usize {
    8 + 4 + (mime.len() + 1).next_multiple_of(4)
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

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.synced = true;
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

impl Dispatch<ExtIdleNotifierV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtIdleNotifierV1,
        _: ext_idle_notifier_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtIdleNotificationV1, Arc<AtomicU8>> for State {
    fn event(
        state: &mut Self,
        watch: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        seen: &Arc<AtomicU8>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_idle_notification_v1::Event;
        match event {
            Event::Idled if seen.load(Ordering::Acquire) == NOT_KNOWN => {
                seen.store(UNUSED, Ordering::Release);
            }
            // Told of each move from now on, unless it goes.
            Event::Resumed if seen.swap(USED, Ordering::AcqRel) != USED => {
                state.uses_done.push(watch.clone());
            }
            _ => {}
        }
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
    /// Wakes the clipboard thread for what `sets` and `stop` carry.
    wake: Arc<Wake>,
    thread: Option<JoinHandle<()>>,
    protocol: &'static str,
    #[cfg(test)]
    requests: Arc<Requests>,
    #[cfg(test)]
    qh: QueueHandle<State>,
}

impl WlrClipboard {
    /// Connects to the compositor (`WAYLAND_DISPLAY`) and takes the
    /// clipboard of its first seat. Fails when the compositor offers no
    /// data-control protocol.
    pub fn new() -> Result<Self, ClipError> {
        Self::start(Owner::connect(Arc::new(Gate::new()))?)
    }

    fn start(mut owner: Owner) -> Result<Self, ClipError> {
        let gate = owner.state.gate.clone();
        #[cfg(test)]
        let (requests, qh) = (owner.state.requests.clone(), owner.queue.handle());
        let protocol = owner.manager.name();
        let stop = Arc::new(AtomicBool::new(false));
        let (sets, rx) = mpsc::channel();
        let wake = Arc::new(Wake::new().map_err(os)?);
        let (stop2, wake2) = (stop.clone(), wake.clone());
        let thread = thread::Builder::new()
            .name("wlr-clipboard".into())
            .spawn(move || owner.run(&rx, &stop2, &wake2))
            .map_err(os)?;
        Ok(WlrClipboard {
            gate,
            sets,
            stop,
            wake,
            thread: Some(thread),
            protocol,
            #[cfg(test)]
            requests,
            #[cfg(test)]
            qh,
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
        self.wake.wake();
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

    fn put(
        &mut self,
        formats: Formats,
        fp: Option<u64>,
        wanted: &dyn Fn() -> bool,
    ) -> Result<bool, ClipError> {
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
        // Nothing to offer: the clipboard thread empties the selection.
        self.sets
            .send(Formats::new())
            .map_err(|_| ClipError::Closed)?;
        self.wake.wake();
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
    seat: wl_seat::WlSeat,
    /// Tells when the seat is used, where the compositor does.
    notifier: Option<ExtIdleNotifierV1>,
    /// What it was asked of last.
    watched: Option<ExtIdleNotificationV1>,
    /// What the peer sent, not made the selection yet.
    next: Option<Next>,
    /// Emptying the clipboard, which waits for [`State::synced`].
    emptying: bool,
    /// The peer changed the clipboard, and [`Owner::watch_use`] is to come.
    unwatched: bool,
    /// There was no room for every request; they are tried again after
    /// [`TICK`].
    unsent: bool,
}

/// What becomes of the selection.
enum Next {
    /// A source with this data by type, offering these types.
    Put(Arc<HashMap<String, Arc<[u8]>>>, Vec<&'static str>),
    /// None, if this side's source is still the selection.
    Empty,
}

impl Owner {
    /// Connects to the compositor (`WAYLAND_DISPLAY`) and takes the
    /// clipboard of its first seat, reporting to `gate`.
    fn connect(gate: Arc<Gate>) -> Result<Self, ClipError> {
        Self::on(Connection::connect_to_env().map_err(os)?, gate)
    }

    /// [`Owner::connect`] on `conn`.
    fn on(conn: Connection, gate: Arc<Gate>) -> Result<Self, ClipError> {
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
            requests: Arc::new(Requests::new(conn.clone())),
            gate,
            offers: HashMap::new(),
            own: None,
            offers_done: Vec::new(),
            sources_done: Vec::new(),
            uses_done: Vec::new(),
            in_use: Arc::default(),
            synced: false,
            starting: true,
            ended: None,
        };
        let notifier: Option<ExtIdleNotifierV1> = globals.bind(&qh, 1..=2, ()).ok();
        if notifier.is_some() {
            let in_use = state.in_use.clone();
            state.gate.sharing().used_as(Arc::new(move |at| {
                let in_use = in_use.lock().unwrap_or_else(|e| e.into_inner());
                in_use
                    .as_ref()
                    .is_some_and(|u| u.since >= at && u.seen.load(Ordering::Acquire) == UNUSED)
            }));
        }
        let device = manager.device(&seat, &qh);
        // The selection held now comes in this round trip.
        queue.roundtrip(&mut state).map_err(os)?;
        state.starting = false;
        Ok(Owner {
            queue,
            state,
            manager,
            device,
            seat,
            notifier,
            watched: None,
            next: None,
            emptying: false,
            unwatched: false,
            unsent: false,
        })
    }

    fn run(&mut self, sets: &Receiver<Formats>, stop: &AtomicBool, wake: &Wake) {
        while !stop.load(Ordering::Acquire) {
            if let Err(e) = self.pump() {
                proto::logln!("clip: Wayland connection: {e}");
                return;
            }
            if let Some(why) = &self.state.ended {
                proto::logln!("clip: {why}");
                return;
            }
            // One at a time, in order.
            if self.next.is_none() && !self.emptying {
                match sets.try_recv() {
                    Ok(items) => {
                        self.take(items);
                        continue;
                    }
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => break,
                }
            }
            // Every event that came is dispatched now, so the next one comes
            // through the socket.
            let retry = self.unsent.then_some(TICK);
            if let Err(e) = wake.wait(self.queue.as_fd(), retry) {
                proto::logln!("clip: waiting for the Wayland connection: {e}");
                return;
            }
        }
        if let Some((s, _)) = self.state.own.take() {
            let _ = self.state.requests.make(BARE, 0, || s.destroy());
        }
        let _ = self.state.requests.flush();
    }

    /// Dispatches the events that came in, without waiting for more, and
    /// makes the requests there is room for.
    fn pump(&mut self) -> Result<(), String> {
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| e.to_string())?;
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| e.to_string())?;
        self.work().map_err(|e| e.to_string())
    }

    /// Makes the requests that wait, as far as there is room, and hands
    /// them to the compositor.
    fn work(&mut self) -> io::Result<()> {
        self.unsent = !self.make_requests()? | !self.state.requests.flush()?;
        Ok(())
    }

    /// False when there was no room for all of them.
    fn make_requests(&mut self) -> io::Result<bool> {
        let requests = self.state.requests.clone();
        if self.emptying && self.state.synced {
            if let Some((own, _)) = &self.state.own {
                let empty = || {
                    self.device.unset_selection();
                    own.destroy();
                };
                if !requests.make(WITH_OBJECT + BARE, 0, empty)? {
                    return Ok(false);
                }
                self.state.own = None;
            }
            self.emptying = false;
            self.unwatched = true;
        }
        match &self.next {
            Some(Next::Empty) => {
                // Another program may have taken the selection, the source's
                // `cancelled` not read yet: emptying would drop what it put.
                // It comes before the answer to this.
                let qh = self.queue.handle();
                let display = requests.conn.display();
                let sync = || {
                    display.sync(&qh, ());
                };
                if !requests.make(WITH_OBJECT, 0, sync)? {
                    return Ok(false);
                }
                self.state.synced = false;
                self.emptying = true;
            }
            Some(Next::Put(data, types)) => {
                let offers: usize = types.iter().map(|t| with_type(t)).sum();
                let mut source = None;
                let put = || {
                    let s = self.manager.source(&self.queue.handle());
                    for t in types {
                        s.offer(t);
                    }
                    self.device.set_selection(&s);
                    source = Some(s);
                };
                if !requests.make(2 * WITH_OBJECT + offers, 0, put)? {
                    return Ok(false);
                }
                let old = std::mem::replace(&mut self.state.own, source.map(|s| (s, data.clone())));
                self.state.sources_done.extend(old.map(|(s, _)| s));
                self.unwatched = true;
            }
            None => {}
        }
        self.next = None;
        if self.unwatched && !self.watch_use()? {
            return Ok(false);
        }
        while let Some(o) = self.state.offers_done.last() {
            if !requests.make(BARE, 0, || o.destroy())? {
                return Ok(false);
            }
            self.state.offers_done.pop();
        }
        while let Some(s) = self.state.sources_done.last() {
            if !requests.make(BARE, 0, || s.destroy())? {
                return Ok(false);
            }
            self.state.sources_done.pop();
        }
        while let Some(w) = self.state.uses_done.last() {
            if !requests.make(BARE, 0, || w.destroy())? {
                return Ok(false);
            }
            self.state.uses_done.pop();
        }
        Ok(true)
    }

    /// Asks to be told when the seat is used from now on, the peer having
    /// changed the clipboard. False when there was no room.
    fn watch_use(&mut self) -> io::Result<bool> {
        if let Some(n) = &self.notifier {
            let seen = Arc::new(AtomicU8::new(NOT_KNOWN));
            let (qh, seat) = (self.queue.handle(), &self.seat);
            let mut watch = None;
            let since = Instant::now();
            let ask = || {
                let seen = seen.clone();
                // The later one also while a video holds the screen on.
                watch = Some(if n.version() >= 2 {
                    n.get_input_idle_notification(0, seat, &qh, seen)
                } else {
                    n.get_idle_notification(0, seat, &qh, seen)
                });
            };
            if !self.state.requests.make(WITH_OBJECT + 8, 0, ask)? {
                return Ok(false);
            }
            let in_use = Some(InUse { since, seen });
            *self.state.in_use.lock().unwrap_or_else(|e| e.into_inner()) = in_use;
            let old = std::mem::replace(&mut self.watched, watch);
            // One used since is on its way out already.
            self.state.uses_done.extend(old.filter(|w| {
                w.data::<Arc<AtomicU8>>()
                    .is_some_and(|s| s.swap(USED, Ordering::AcqRel) != USED)
            }));
        }
        self.unwatched = false;
        Ok(true)
    }

    /// Makes `items` from the peer the selection; none empties it, if this
    /// side's source is still the selection. Without room now, that is done
    /// later (see [`Owner::work`]).
    fn take(&mut self, items: Formats) {
        self.next = Some(if items.is_empty() {
            Next::Empty
        } else {
            let (data, types) = match files::files_of(&items) {
                Some(paths) => offer_files(&paths, mark::kde_secret_in(&items)),
                None => offer(items),
            };
            Next::Put(Arc::new(data), types)
        });
        if let Err(e) = self.work() {
            proto::logln!("clip: setting the clipboard: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixStream;
    use std::sync::MutexGuard;
    use wayland_client::ConnectError;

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

    /// A mouse of the compositor's seat (`zwlr_virtual_pointer_v1`).
    struct Mouse;

    macro_rules! no_events {
        ($($of:ty),*) => {$(
            impl Dispatch<$of, ()> for Mouse {
                fn event(
                    _: &mut Self,
                    _: &$of,
                    _: <$of as Proxy>::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                }
            }
        )*};
    }
    use wayland_protocols_wlr::virtual_pointer::v1::client::{
        zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    };
    no_events!(ZwlrVirtualPointerManagerV1, ZwlrVirtualPointerV1);

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Mouse {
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

    /// What a program puts back over the peer's newer copy is not reported,
    /// what is copied after the mouse moved is. Needs a compositor with
    /// data-control, idle notifications and virtual pointers
    /// (`WAYLAND_DISPLAY`).
    #[test]
    fn a_change_with_nobody_there_is_told_from_a_copy() {
        let _compositor = compositor();
        let mouse = Connection::connect_to_env().ok().and_then(|conn| {
            let (globals, mut queue) = registry_queue_init::<Mouse>(&conn).ok()?;
            let qh = queue.handle();
            let has = |n: &str| {
                globals
                    .contents()
                    .with_list(|l| l.iter().any(|g| g.interface == n))
            };
            let m: ZwlrVirtualPointerManagerV1 = globals.bind(&qh, 1..=1, ()).ok()?;
            let mouse = m.create_virtual_pointer(None, &qh, ());
            queue.roundtrip(&mut Mouse).ok()?;
            has("ext_idle_notifier_v1").then_some((queue, mouse))
        });
        let (Some((mut queue, mouse)), Ok(mut clip)) = (mouse, WlrClipboard::new()) else {
            eprintln!("no compositor for this here: wlroots idle test skipped");
            return;
        };
        let seen: Arc<Mutex<Vec<Formats>>> = Arc::default();
        let s = seen.clone();
        clip.watch(Box::new(move |f| {
            s.lock().unwrap().push(f);
            true
        }));
        let mut program = WlrClipboard::new().unwrap();
        let wait = || thread::sleep(Duration::from_millis(400));
        program.set(text("before")).unwrap();
        wait();
        assert_eq!(*seen.lock().unwrap(), [text("before")]);
        for used in [false, true] {
            clip.set(text("newer")).unwrap();
            wait();
            if used {
                mouse.motion(0, 5.0, 5.0);
                mouse.frame();
                queue.roundtrip(&mut Mouse).unwrap();
                wait();
            }
            program.set(text("before")).unwrap();
            wait();
            let got = seen.lock().unwrap().len();
            assert_eq!(got, 1 + usize::from(used), "used: {used}");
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

    /// The compositor's end of a Wayland connection with a seat and
    /// `ext_data_control_v1`. It reads nothing by itself once it is made.
    struct Compositor {
        stream: UnixStream,
        unread: Vec<u8>,
        /// The interface of each object the client made.
        objects: HashMap<u32, String>,
        /// The source of each `set_selection`.
        selections: Vec<u32>,
        sources: Vec<u32>,
        /// Requests for the data of an offer, and offers destroyed.
        received: usize,
        offers_done: usize,
    }

    fn word(b: &[u8], i: usize) -> u32 {
        u32::from_ne_bytes(b[i * 4..i * 4 + 4].try_into().unwrap())
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for State {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Compositor {
        fn event(&mut self, object: u32, opcode: u32, args: &[u8]) {
            let mut m = object.to_ne_bytes().to_vec();
            m.extend((((args.len() as u32 + 8) << 16) | opcode).to_ne_bytes());
            m.extend(args);
            self.stream.write_all(&m).unwrap();
        }

        fn request(&mut self, object: u32, opcode: u32, args: &[u8]) {
            let interface = self.objects.get(&object).cloned().unwrap_or_default();
            match (interface.as_str(), opcode) {
                ("wl_display", 0) => self.event(word(args, 0), 0, &[0; 4]),
                ("wl_display", 1) => {
                    let registry = word(args, 0);
                    self.objects.insert(registry, "wl_registry".into());
                    for (i, name) in ["wl_seat", "ext_data_control_manager_v1"]
                        .into_iter()
                        .enumerate()
                    {
                        let mut a = (i as u32 + 1).to_ne_bytes().to_vec();
                        a.extend((name.len() as u32 + 1).to_ne_bytes());
                        a.extend(name.as_bytes());
                        a.push(0);
                        a.resize(a.len().next_multiple_of(4), 0);
                        a.extend(1u32.to_ne_bytes());
                        self.event(registry, 0, &a);
                    }
                }
                ("wl_registry", 0) => {
                    let len = word(args, 1) as usize;
                    let name = String::from_utf8(args[8..8 + len - 1].to_vec()).unwrap();
                    self.objects.insert(word(args, args.len() / 4 - 1), name);
                }
                ("ext_data_control_manager_v1", 0) => self.sources.push(word(args, 0)),
                ("ext_data_control_manager_v1", 1) => {
                    self.objects.insert(word(args, 0), "device".into());
                }
                ("device", 0) => self.selections.push(word(args, 0)),
                ("offer", 0) => self.received += 1,
                ("offer", 1) => self.offers_done += 1,
                _ => {}
            }
        }

        fn object(&self, interface: &str) -> u32 {
            let mut all = self.objects.iter();
            *all.find(|(_, i)| *i == interface).unwrap().0
        }

        /// Reads until nothing more came for `quiet`.
        fn read(&mut self, quiet: Duration) {
            self.stream.set_read_timeout(Some(quiet)).unwrap();
            let mut buf = [0u8; 4096];
            while let Ok(n) = self.stream.read(&mut buf) {
                if n == 0 {
                    return;
                }
                self.unread.extend(&buf[..n]);
                while self.unread.len() >= 8 {
                    let len = (word(&self.unread, 1) >> 16) as usize;
                    if self.unread.len() < len {
                        break;
                    }
                    let m: Vec<u8> = self.unread.drain(..len).collect();
                    self.request(word(&m, 0), word(&m, 1) & 0xffff, &m[8..]);
                }
            }
        }
    }

    /// Held by a test that runs a clipboard thread on a [`Compositor`], for
    /// [`the_clipboard_thread_sleeps_while_nothing_happens`]. `None`, with a
    /// note, where floe uses the system's libwayland and there is none.
    fn on_a_compositor() -> Option<(MutexGuard<'static, ()>, WlrClipboard, Compositor)> {
        let guard = compositor();
        let (ours, theirs) = UnixStream::pair().unwrap();
        let conn = match Connection::from_socket(ours) {
            Err(e @ ConnectError::NoWaylandLib) => {
                eprintln!("no libwayland-client here ({e}): wlroots clipboard test skipped");
                return None;
            }
            c => c.unwrap(),
        };
        let made = Arc::new(AtomicBool::new(false));
        let made2 = made.clone();
        let answering = thread::spawn(move || {
            let mut c = Compositor {
                stream: theirs,
                unread: Vec::new(),
                objects: HashMap::from([(1, "wl_display".to_owned())]),
                selections: Vec::new(),
                sources: Vec::new(),
                received: 0,
                offers_done: 0,
            };
            while !made2.load(Ordering::Acquire) {
                c.read(Duration::from_millis(10));
            }
            c
        });
        let owner = Owner::on(conn, Arc::new(Gate::new()));
        made.store(true, Ordering::Release);
        let c = answering.join().unwrap();
        Some((guard, WlrClipboard::start(owner.unwrap()).unwrap(), c))
    }

    /// Reads until `done`, however long the machine takes.
    fn read_until(comp: &mut Compositor, done: impl Fn(&Compositor) -> bool) {
        let end = Instant::now() + Duration::from_secs(30);
        while !done(comp) {
            assert!(
                Instant::now() < end,
                "it never came: {:?}",
                comp.selections.len()
            );
            comp.read(Duration::from_millis(20));
        }
    }

    /// Copies until the socket is full and there is no room in the buffer
    /// either; returns how many.
    fn stall(clip: &mut WlrClipboard) -> usize {
        for n in 1..100_000 {
            clip.set(text(&format!("copy {n}"))).unwrap();
            if n % 100 == 0 {
                thread::sleep(Duration::from_millis(5));
                let u = clip.requests.unsent.lock().unwrap();
                if u.bytes > BUFFER / 2 {
                    return n;
                }
            }
        }
        panic!("the socket never filled up");
    }

    #[test]
    fn copies_wait_for_a_compositor_that_does_not_read() {
        let Some((_guard, mut clip, mut comp)) = on_a_compositor() else {
            return;
        };
        let n = stall(&mut clip);
        assert!(!clip.thread.as_ref().unwrap().is_finished());
        read_until(&mut comp, |c| c.selections.len() == n);
        assert_eq!(comp.selections, comp.sources);
    }

    /// Programs copying while the compositor does not read: each offer is
    /// asked for its data on a thread of its own, with a pipe, and
    /// libwayland up to 1.22 keeps no more than 28 descriptors.
    #[test]
    fn many_offers_read_at_once_wait_for_room() {
        let Some((_guard, mut clip, mut comp)) = on_a_compositor() else {
            return;
        };
        let device = comp.object("device");
        // Nothing of this side's is the selection, so the offers are read.
        let requests = clip.requests.clone();
        let more = || {
            requests.conn.display().get_registry(&clip.qh, ());
        };
        while requests.make(WITH_OBJECT, 0, more).unwrap() && requests.flush().unwrap() {}
        for i in 0..100u32 {
            let offer = 0xff00_0000 + i;
            comp.event(device, 0, &offer.to_ne_bytes());
            let mut mime = 11u32.to_ne_bytes().to_vec();
            mime.extend(b"text/plain\0\0");
            comp.event(offer, 0, &mime);
            comp.event(device, 1, &offer.to_ne_bytes());
            comp.objects.insert(offer, "offer".into());
        }
        let end = Instant::now() + Duration::from_secs(30);
        while requests.unsent.lock().unwrap().fds < BUFFER_FDS {
            assert!(Instant::now() < end, "the offers are not read");
            thread::sleep(Duration::from_millis(1));
        }
        read_until(&mut comp, |c| c.offers_done == 100);
        assert!(comp.received >= 100, "{} asked for", comp.received);
        assert!(!clip.thread.as_ref().unwrap().is_finished());
        clip.set(text("after")).unwrap();
        let n = comp.selections.len();
        read_until(&mut comp, |c| c.selections.len() == n + 1);
    }

    /// What the peer emptied while the compositor did not read is emptied
    /// once it reads: it may be a password.
    #[test]
    fn emptying_waits_for_a_compositor_that_does_not_read() {
        let Some((_guard, mut clip, mut comp)) = on_a_compositor() else {
            return;
        };
        let n = stall(&mut clip);
        let last = text(&format!("copy {n}"));
        assert_eq!(clip.clear(crate::fingerprint(&last).unwrap()), Ok(true));
        read_until(&mut comp, |c| c.selections.last() == Some(&0));
        assert_eq!(comp.selections.len(), n + 1);
        // And what comes next is put.
        clip.set(text("next")).unwrap();
        read_until(&mut comp, |c| c.selections.len() == n + 2);
        assert_eq!(comp.selections.last(), comp.sources.last());
    }

    /// Requests libwayland had no room for break its connection, with the
    /// error of a full socket: the clipboard thread ends rather than trying
    /// again forever. From 1.23 on there is room.
    #[test]
    fn a_broken_connection_ends_the_clipboard_thread() {
        let Some((_guard, mut clip, mut comp)) = on_a_compositor() else {
            return;
        };
        let n = stall(&mut clip);
        for _ in 0..1000 {
            // Not counted.
            clip.requests.conn.display().get_registry(&clip.qh, ());
        }
        let end = Instant::now() + Duration::from_secs(30);
        while !clip.thread.as_ref().unwrap().is_finished() && comp.selections.len() < n {
            assert!(Instant::now() < end, "neither goes on nor ends");
            comp.read(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_clipboard_thread_sleeps_while_nothing_happens() {
        /// How often the clipboard threads went to sleep so far.
        fn sleeps() -> u64 {
            let mut n = 0;
            for t in std::fs::read_dir("/proc/self/task").unwrap() {
                let dir = t.unwrap().path();
                let read = |f| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
                if read("comm").trim() == "wlr-clipboard" {
                    n += read("status")
                        .lines()
                        .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))
                        .map_or(0, |v| v.trim().parse::<u64>().unwrap());
                }
            }
            n
        }
        let Some((_guard, mut clip, mut comp)) = on_a_compositor() else {
            return;
        };
        // On a busy machine it may still be starting at first.
        let idle = (0..10).any(|_| {
            let before = sleeps();
            thread::sleep(Duration::from_millis(500));
            let idle = sleeps() - before;
            eprintln!("the clipboard thread woke up {idle} times in 500 ms");
            idle <= 2
        });
        assert!(idle);

        // A copy still goes to the compositor.
        clip.set(text("hello")).unwrap();
        read_until(&mut comp, |c| c.selections.len() == 1);
        // Dropping it ends its thread, which sleeps without limit.
        drop(clip);
    }
}
