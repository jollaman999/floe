//! File drag source in an X11 session: XDND drop targets along the borders
//! that lead to clients.
//!
//! Each border gets a thin `InputOnly` override-redirect window marked
//! `XdndAware`. They are mapped only while a drag goes on (some program took
//! the `XdndSelection`, seen through XFixes) and a button is held (XInput 2
//! raw buttons), so the screen edge stays clickable otherwise. When a drag
//! that offers `text/uri-list` reaches a strip, the list is read from the
//! `XdndSelection` and its local paths go to the hub; `XdndStatus` accepts
//! the drag so the drag source keeps sending positions. A drop on a strip is
//! declined (`XdndFinished` not accepted): the files go to a client, not
//! here. Once the drag crossed to a client the strips decline it right
//! away, so letting go anywhere ends it without a drop (on a client, see
//! below, it is done there as a copy instead).
//!
//! On a client ([`X11Source::holding`]) the server puts the button-up in
//! right after the crossing, over the strip that declines it, so the drag
//! there ends by itself: a button still held when the cursor comes back is
//! the one of a drag the server carries in, and no Escape goes in for it.
//! The strip still takes that drag for a copy ([`takes`]): it drops there
//! and is done as the copy its files went to the client as, rather than
//! ending as a drag no one took, whose icon GTK flies back to where the
//! drag started. [`DragSource::crossed`] returns there once the X server
//! has that `XdndStatus` on its way to the drag source, before the
//! button-up the client puts in after it.
//!
//! The parts that are not X11 ([`parse_uri_list`], [`strips`]) are shared with
//! the Wayland source.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event as XEvent;
use x11rb::protocol::randr;
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::source::{DragSource, Edge, OnFiles};
use crate::{Log, Rect, Side};

/// How thick a drop target strip is, in pixels. The capture crosses on the
/// outermost pixel; a drag has to be over a strip a little before that.
pub const STRIP: i32 = 2;
/// Longest wait on the X connection before commands are looked at.
const POLL: Duration = Duration::from_millis(20);
/// How long the strips stay up after the last button went up, so that the
/// drop (or leave) that follows the release still reaches them.
const LINGER: Duration = Duration::from_millis(500);
/// How often mapped strips are raised again, above windows raised since.
const RAISE_EVERY: Duration = Duration::from_millis(250);
/// How long after `end_drag` the buttons are looked at: the raw events
/// that ended the drag reach this thread later than the hub's call.
const END_SETTLE: Duration = Duration::from_millis(150);
/// XDND protocol version spoken.
const XDND_VERSION: u32 = 5;
/// How long `crossed` on a client waits at most for the decline to be sent.
const DECLINE_WAIT: Duration = Duration::from_millis(200);
/// `XIAllMasterDevices`.
const ALL_MASTER_DEVICES: u16 = 1;
/// The longest `text/uri-list` read, in 32-bit units.
const LIST_MAX: u32 = 1 << 20;

/// The local paths of the `file:` URIs in a `text/uri-list` (RFC 2483):
/// lines end in CRLF (a bare LF is taken too), `#` starts a comment line,
/// the host is empty or `localhost`, `%XX` escapes are decoded. Other URIs
/// and relative paths are left out. One NUL byte at the end, as PCManFM
/// adds, is not part of the list.
pub fn parse_uri_list(data: &[u8]) -> Vec<PathBuf> {
    let data = data.strip_suffix(&[0]).unwrap_or(data);
    data.split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .filter(|l| !l.is_empty() && l[0] != b'#')
        .filter_map(file_uri_path)
        .collect()
}

fn file_uri_path(uri: &[u8]) -> Option<PathBuf> {
    let rest = strip_prefix_ignore_case(uri, b"file://")?;
    let path = if rest.first() == Some(&b'/') {
        rest
    } else {
        strip_prefix_ignore_case(rest, b"localhost")?
    };
    let mut out = Vec::with_capacity(path.len());
    let mut i = 0;
    while i < path.len() {
        if path[i] == b'%'
            && let Some(v) = path
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(path[i]);
            i += 1;
        }
    }
    if out.is_empty() || out[0] != b'/' || out.contains(&0) {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(out)))
}

fn strip_prefix_ignore_case<'a>(s: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    (s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix))
        .then(|| &s[prefix.len()..])
}

/// The drop target strips for `edges` on a desktop of `monitors`: along the
/// `side` border of monitor `server_monitor`, or of every monitor that lies
/// on the outer border of the desktop on that side when it is `None`.
/// Thickness `thick`, inside the monitor.
pub fn strips(edges: &[Edge], monitors: &[Rect], thick: i32) -> Vec<Rect> {
    let mut out: Vec<Rect> = Vec::new();
    let outer = |side: Side, m: &Rect| match side {
        Side::Left => monitors.iter().all(|o| o.left >= m.left),
        Side::Right => monitors.iter().all(|o| o.right <= m.right),
        Side::Top => monitors.iter().all(|o| o.top >= m.top),
        Side::Bottom => monitors.iter().all(|o| o.bottom <= m.bottom),
    };
    for e in edges {
        let chosen: Vec<&Rect> = match e.server_monitor {
            Some(i) => monitors.get(i).into_iter().collect(),
            None => monitors.iter().filter(|m| outer(e.side, m)).collect(),
        };
        for m in chosen {
            let t = thick.min(m.width()).min(m.height()).max(1);
            let r = match e.side {
                Side::Left => Rect {
                    right: m.left + t,
                    ..*m
                },
                Side::Right => Rect {
                    left: m.right - t,
                    ..*m
                },
                Side::Top => Rect {
                    bottom: m.top + t,
                    ..*m
                },
                Side::Bottom => Rect {
                    top: m.bottom - t,
                    ..*m
                },
            };
            if !out.contains(&r) {
                out.push(r);
            }
        }
    }
    out
}

/// What the hub asks of the source thread.
enum Cmd {
    /// Told back once the decline went out (see [`X11Source::holding`]).
    Crossed(Option<SyncSender<()>>),
    EndDrag,
}

/// The X11 drag source; see the module comment.
pub struct X11Source {
    log: Log,
    /// See [`X11Source::holding`].
    hold: bool,
    stop: Arc<AtomicBool>,
    cmds: Option<Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
}

impl X11Source {
    pub fn new(log: Log) -> X11Source {
        X11Source {
            log,
            hold: false,
            stop: Arc::new(AtomicBool::new(false)),
            cmds: None,
            thread: None,
        }
    }

    /// A source on a client: never presses Escape (see the module comment).
    pub fn holding(log: Log) -> X11Source {
        let mut s = X11Source::new(log);
        s.hold = true;
        s
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.cmds {
            let _ = tx.send(cmd);
        }
    }
}

impl DragSource for X11Source {
    fn start(&mut self, edges: Vec<Edge>, on_files: OnFiles) -> Result<(), String> {
        self.stop();
        let mut x = Xdnd::open(&edges, self.log)?;
        x.hold = self.hold;
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        self.cmds = Some(tx);
        let thread = thread::Builder::new()
            .name("drag-x11".into())
            .spawn(move || x.run(&stop, &rx, &on_files))
            .map_err(|e| format!("cannot start the drag thread: {e}"))?;
        self.thread = Some(thread);
        Ok(())
    }

    fn crossed(&mut self) {
        if !self.hold {
            self.send(Cmd::Crossed(None));
            return;
        }
        // On a client the button-up comes right after: the drag source has
        // to hear of the decline before it.
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(Cmd::Crossed(Some(tx)));
        if rx.recv_timeout(DECLINE_WAIT).is_err() {
            (self.log)(format_args!(
                "file drag: the drop target did not decline the drag in time"
            ));
        }
    }

    fn end_drag(&mut self) {
        self.send(Cmd::EndDrag);
    }

    fn catches_up(&self) -> bool {
        true
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.cmds = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for X11Source {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Atoms {
    aware: u32,
    enter: u32,
    position: u32,
    status: u32,
    leave: u32,
    drop: u32,
    finished: u32,
    selection: u32,
    type_list: u32,
    copy: u32,
    uri_list: u32,
    incr: u32,
    /// Where the `text/uri-list` of a drag is put for reading.
    prop: u32,
}

impl Atoms {
    fn new(c: &RustConnection) -> Result<Atoms, String> {
        let names = [
            "XdndAware",
            "XdndEnter",
            "XdndPosition",
            "XdndStatus",
            "XdndLeave",
            "XdndDrop",
            "XdndFinished",
            "XdndSelection",
            "XdndTypeList",
            "XdndActionCopy",
            "text/uri-list",
            "INCR",
            "FLOE_DRAG_FILES",
        ];
        let cookies: Vec<_> = names
            .iter()
            .map(|n| c.intern_atom(false, n.as_bytes()))
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        let mut a = Vec::with_capacity(names.len());
        for cookie in cookies {
            a.push(cookie.reply().map_err(|e| e.to_string())?.atom);
        }
        Ok(Atoms {
            aware: a[0],
            enter: a[1],
            position: a[2],
            status: a[3],
            leave: a[4],
            drop: a[5],
            finished: a[6],
            selection: a[7],
            type_list: a[8],
            copy: a[9],
            uri_list: a[10],
            incr: a[11],
            prop: a[12],
        })
    }
}

/// The drag over a strip now.
struct Over {
    /// The drag source's window.
    source: u32,
    /// The strip it is over.
    strip: u32,
    uri_list: bool,
    /// The `text/uri-list` was asked for.
    asked: bool,
    /// Its paths went to the hub.
    reported: bool,
    /// On a client: it crossed to the client with its files (see
    /// [`takes`]).
    carried: bool,
}

/// The X side of the source thread.
struct Xdnd {
    log: Log,
    /// No Escape at `end_drag` (see [`X11Source::holding`]).
    hold: bool,
    conn: RustConnection,
    root: u32,
    atoms: Atoms,
    /// The strip windows, with where they lie.
    strips: Vec<(u32, Rect)>,
    mapped: bool,
}

impl Xdnd {
    fn open(edges: &[Edge], log: Log) -> Result<Xdnd, String> {
        let (conn, screen) =
            RustConnection::connect(None).map_err(|e| format!("cannot open the X display: {e}"))?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn)?;
        let ext = |name| {
            conn.extension_information(name)
                .map_err(|e| e.to_string())
                .map(|i| i.is_some())
        };
        if !ext(xfixes::X11_EXTENSION_NAME)? || !ext(xinput::X11_EXTENSION_NAME)? {
            return Err("the X server lacks XFixes or XInput 2".into());
        }
        conn.xfixes_query_version(5, 0)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        conn.xinput_xi_query_version(2, 2)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        let monitors = monitors_of(&conn, root);
        let rects = strips(edges, &monitors, STRIP);
        if rects.is_empty() {
            return Err("no screen border leads to a client".into());
        }
        let mut x = Xdnd {
            log,
            hold: false,
            conn,
            root,
            atoms,
            strips: Vec::new(),
            mapped: false,
        };
        for r in rects {
            let w = x.strip_window(r).map_err(|e| e.to_string())?;
            x.strips.push((w, r));
        }
        x.conn
            .xfixes_select_selection_input(
                x.root,
                x.atoms.selection,
                xfixes::SelectionEventMask::SET_SELECTION_OWNER,
            )
            .map_err(|e| e.to_string())?;
        let mask = xinput::XIEventMask::RAW_BUTTON_PRESS | xinput::XIEventMask::RAW_BUTTON_RELEASE;
        x.conn
            .xinput_xi_select_events(
                x.root,
                &[xinput::EventMask {
                    deviceid: ALL_MASTER_DEVICES,
                    mask: vec![mask],
                }],
            )
            .map_err(|e| e.to_string())?;
        x.conn.flush().map_err(|e| e.to_string())?;
        Ok(x)
    }

    /// An unmapped `InputOnly` window over `r` that takes XDND drops.
    fn strip_window(&self, r: Rect) -> Result<u32, Box<dyn std::error::Error>> {
        let w = self.conn.generate_id()?;
        self.conn.create_window(
            0,
            w,
            self.root,
            r.left as i16,
            r.top as i16,
            r.width() as u16,
            r.height() as u16,
            0,
            xproto::WindowClass::INPUT_ONLY,
            0,
            &xproto::CreateWindowAux::new().override_redirect(1),
        )?;
        self.conn.change_property32(
            xproto::PropMode::REPLACE,
            w,
            self.atoms.aware,
            xproto::AtomEnum::ATOM,
            &[XDND_VERSION],
        )?;
        Ok(w)
    }

    fn map(&mut self, on: bool) {
        if on {
            for (w, _) in &self.strips {
                let aux = xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE);
                let _ = self.conn.configure_window(*w, &aux);
                let _ = self.conn.map_window(*w);
            }
        } else if self.mapped {
            for (w, _) in &self.strips {
                let _ = self.conn.unmap_window(*w);
            }
        }
        self.mapped = on;
        let _ = self.conn.flush();
    }

    /// Presses and lets go of Escape (XTEST), which ends a drag in GTK and
    /// Qt file managers without a drop.
    fn press_escape(&self) {
        const XK_ESCAPE: u32 = 0xff1b;
        let setup = self.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let Ok(Ok(map)) = self
            .conn
            .get_keyboard_mapping(min, max - min + 1)
            .map(|c| c.reply())
        else {
            return;
        };
        let per = usize::from(map.keysyms_per_keycode.max(1));
        let Some(i) = map.keysyms.iter().position(|&k| k == XK_ESCAPE) else {
            return;
        };
        let code = min + (i / per) as u8;
        for kind in [xproto::KEY_PRESS_EVENT, xproto::KEY_RELEASE_EVENT] {
            let _ = self
                .conn
                .xtest_fake_input(kind, code, x11rb::CURRENT_TIME, self.root, 0, 0, 0);
        }
        let _ = self.conn.flush();
        (self.log)(format_args!(
            "file drag: came back with the button held; Escape ends the local drag"
        ));
    }

    fn client_message(&self, to: u32, kind: u32, data: [u32; 5]) {
        let ev = xproto::ClientMessageEvent::new(32, to, kind, data);
        let _ = self
            .conn
            .send_event(false, to, xproto::EventMask::NO_EVENT, ev);
        let _ = self.conn.flush();
    }

    /// Tells the drag source over `strip` whether it may drop there.
    fn status(&self, over: &Over, accept: bool) {
        let (flags, action) = if accept {
            (0b11, self.atoms.copy)
        } else {
            (0b10, x11rb::NONE)
        };
        // An empty rectangle: a position for every move.
        self.client_message(
            over.source,
            self.atoms.status,
            [over.strip, flags, 0, 0, action],
        );
    }

    /// The type list of a drag that announced more than three.
    fn type_list(&self, source: u32) -> Vec<u32> {
        self.conn
            .get_property(
                false,
                source,
                self.atoms.type_list,
                xproto::AtomEnum::ATOM,
                0,
                1024,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    /// Reads the `text/uri-list` the drag source put on `strip`.
    fn read_list(&self, strip: u32) -> Result<Vec<u8>, String> {
        let r = self
            .conn
            .get_property(
                true,
                strip,
                self.atoms.prop,
                xproto::AtomEnum::ANY,
                0,
                LIST_MAX,
            )
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        if r.type_ == self.atoms.incr {
            return Err("the drag source sends its file list in parts (INCR), not read".into());
        }
        if r.bytes_after > 0 {
            return Err("the file list is too long".into());
        }
        Ok(r.value)
    }

    fn run(mut self, stop: &AtomicBool, cmds: &Receiver<Cmd>, on_files: &OnFiles) {
        let mut over: Option<Over> = None;
        // From `crossed` until the local drag ends: every drop is declined.
        let mut declining = false;
        let mut held: u32 = 0;
        let mut released_at: Option<Instant> = None;
        let mut raised = Instant::now();
        let mut end_at: Option<Instant> = None;
        // The last catch-up asked for, and the one to answer once the events
        // queued before it are handled.
        let mut asked = 0;
        let mut catching: Option<u64> = None;
        while !stop.load(Ordering::Relaxed) {
            let want = on_files.catch_up();
            if want > asked {
                asked = want;
                // The answer comes after every event the server sent before.
                let synced = match self.conn.get_input_focus() {
                    Ok(c) => c.reply().map(|_| ()).map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                };
                if let Err(e) = synced {
                    (self.log)(format_args!("file drag: X connection lost: {e}"));
                    break;
                }
                catching = Some(want);
            }
            loop {
                match cmds.try_recv() {
                    Ok(Cmd::Crossed(told)) => {
                        declining = true;
                        if let Some(o) = &mut over {
                            o.reported = false;
                            o.carried = self.hold && o.uri_list;
                            self.status(o, takes(o.uri_list, true, o.carried));
                        }
                        if let Some(tx) = told {
                            // Answered once the X server handled the decline
                            // sent before it.
                            if let Ok(c) = self.conn.get_input_focus() {
                                let _ = c.reply();
                            }
                            let _ = tx.send(());
                        }
                    }
                    Ok(Cmd::EndDrag) => {
                        // Decided once the raw button events that led to
                        // it are in.
                        declining = true;
                        end_at = Some(Instant::now() + END_SETTLE);
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            if end_at.is_some_and(|t| Instant::now() >= t) {
                end_at = None;
                if held == 0 {
                    // The button went up while on the client: the file
                    // manager dropped on a strip, which declined it.
                    declining = over.is_some();
                } else if !self.hold {
                    // Back on the server with the button still held: the
                    // drag would go on over the windows here. Escape ends
                    // it in the file manager.
                    self.press_escape();
                }
            }
            if self.mapped && held == 0 && over.is_none() && !declining {
                if released_at.is_some_and(|t| t.elapsed() >= LINGER) {
                    self.map(false);
                    released_at = None;
                }
            } else if self.mapped && raised.elapsed() >= RAISE_EVERY {
                self.map(true);
                raised = Instant::now();
            }
            let ev = match self.conn.poll_for_event() {
                Ok(Some(ev)) => ev,
                Ok(None) => {
                    if let Some(n) = catching.take() {
                        on_files.caught_up(n);
                    }
                    let fd = self.conn.stream();
                    let mut fds = [PollFd::new(fd, PollFlags::IN)];
                    let t = Timespec::try_from(POLL).unwrap_or(Timespec {
                        tv_sec: 0,
                        tv_nsec: 20_000_000,
                    });
                    let _ = rustix::event::poll(&mut fds, Some(&t));
                    continue;
                }
                Err(e) => {
                    (self.log)(format_args!("file drag: X connection lost: {e}"));
                    break;
                }
            };
            match ev {
                XEvent::XfixesSelectionNotify(e) if e.selection == self.atoms.selection => {
                    // A drag starts (or a new one: the owner is set anew).
                    if e.owner != x11rb::NONE && held > 0 {
                        self.map(true);
                        raised = Instant::now();
                    }
                }
                XEvent::XinputRawButtonPress(e) if e.detail <= 3 => {
                    held += 1;
                    released_at = None;
                }
                XEvent::XinputRawButtonRelease(e) if e.detail <= 3 => {
                    held = held.saturating_sub(1);
                    if held == 0 {
                        released_at = Some(Instant::now());
                        if over.is_none() {
                            declining = false;
                        }
                    }
                }
                XEvent::ClientMessage(e) => {
                    let d = e.data.as_data32();
                    let strip = e.window;
                    if !self.strips.iter().any(|(w, _)| *w == strip) {
                        continue;
                    }
                    if e.type_ == self.atoms.enter {
                        let types = if d[1] & 1 != 0 {
                            self.type_list(d[0])
                        } else {
                            d[2..5].to_vec()
                        };
                        if let Some(o) = over.take().filter(|o| o.reported) {
                            let _ = o;
                            on_files(Vec::new());
                        }
                        over = Some(Over {
                            source: d[0],
                            strip,
                            uri_list: types.contains(&self.atoms.uri_list),
                            asked: false,
                            reported: false,
                            carried: false,
                        });
                    } else if e.type_ == self.atoms.position {
                        let Some(o) = over.as_mut().filter(|o| o.source == d[0]) else {
                            continue;
                        };
                        o.strip = strip;
                        if o.uri_list && !o.asked && !declining {
                            o.asked = true;
                            let _ = self.conn.convert_selection(
                                strip,
                                self.atoms.selection,
                                self.atoms.uri_list,
                                self.atoms.prop,
                                d[3],
                            );
                        }
                        let accept = takes(o.uri_list, declining, o.carried);
                        let o = over.as_ref().expect("set above");
                        self.status(o, accept);
                    } else if e.type_ == self.atoms.leave {
                        if let Some(o) = over.take()
                            && o.reported
                        {
                            on_files(Vec::new());
                        }
                    } else if e.type_ == self.atoms.drop {
                        if let Some(o) = over.take() {
                            let taken = takes(o.uri_list, true, o.carried);
                            (self.log)(format_args!(
                                "file drag: dropped on the border strip{}",
                                if taken {
                                    " after its files went to the client: done as a copy"
                                } else if declining {
                                    "; declined"
                                } else {
                                    " before it was declined; declined"
                                }
                            ));
                            // Never a drop here: the files go to a client.
                            let (flags, action) = if taken {
                                (1, self.atoms.copy)
                            } else {
                                (0, x11rb::NONE)
                            };
                            self.client_message(
                                o.source,
                                self.atoms.finished,
                                [strip, flags, action, 0, 0],
                            );
                            if o.reported {
                                on_files(Vec::new());
                            }
                        }
                        if held == 0 {
                            declining = false;
                        }
                    }
                }
                XEvent::SelectionNotify(e) if e.property == self.atoms.prop => {
                    let Some(o) = over.as_mut().filter(|o| o.strip == e.requestor) else {
                        continue;
                    };
                    match self.read_list(e.requestor) {
                        Ok(list) => {
                            let paths = parse_uri_list(&list);
                            if !paths.is_empty() && !declining {
                                o.reported = true;
                                (self.log)(format_args!(
                                    "file drag at the edge: {} item(s)",
                                    paths.len()
                                ));
                                on_files(paths);
                            }
                        }
                        Err(why) => (self.log)(format_args!("file drag: {why}")),
                    }
                }
                XEvent::SelectionNotify(_) => {
                    // The source refused the conversion: not files after all.
                }
                _ => {}
            }
        }
        // Nothing more comes from here.
        on_files.caught_up(u64::MAX);
        self.map(false);
        for (w, _) in &self.strips {
            let _ = self.conn.destroy_window(*w);
        }
        let _ = self.conn.flush();
    }
}

/// Whether the strips take a drag over them: `XdndStatus` accepting a copy
/// and, dropped there, `XdndFinished` done. A drag `carried` to a client
/// with its files is still taken, though declined here: the button-up that
/// comes right after the crossing drops it on the strip, and it is done as
/// the copy it was on the client. Refused, or dropped and not done, GTK
/// would fly its icon back to where it started, on the screen the cursor
/// just left.
fn takes(uri_list: bool, declining: bool, carried: bool) -> bool {
    uri_list && (!declining || carried)
}

/// The monitors of the display in `DISPLAY`, in the order
/// [`Edge::server_monitor`] numbers them for [`X11Source`]; none when it
/// cannot be opened.
pub fn monitors() -> Vec<Rect> {
    match RustConnection::connect(None) {
        Ok((conn, screen)) => {
            let root = conn.setup().roots[screen].root;
            monitors_of(&conn, root)
        }
        Err(_) => Vec::new(),
    }
}

/// The RandR monitors, or the whole root window when RandR lists none.
fn monitors_of(conn: &RustConnection, root: u32) -> Vec<Rect> {
    let mut out = Vec::new();
    if conn
        .extension_information(randr::X11_EXTENSION_NAME)
        .ok()
        .flatten()
        .is_some()
        && let Ok(Ok(m)) = randr::get_monitors(conn, root, true).map(|c| c.reply())
    {
        out.extend(m.monitors.iter().map(|m| Rect {
            left: i32::from(m.x),
            top: i32::from(m.y),
            right: i32::from(m.x) + i32::from(m.width),
            bottom: i32::from(m.y) + i32::from(m.height),
        }));
    }
    out.retain(|r| r.width() > 0 && r.height() > 0);
    if out.is_empty()
        && let Ok(Ok(g)) = conn.get_geometry(root).map(|c| c.reply())
    {
        out.push(Rect {
            left: 0,
            top: 0,
            right: i32::from(g.width),
            bottom: i32::from(g.height),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn a_drag_carried_to_a_client_is_still_taken_for_a_copy() {
        // A file drag on its way is taken; one with no file list is not.
        assert!(takes(true, false, false));
        assert!(!takes(false, false, false));
        // Declined after the crossing: refused.
        assert!(!takes(true, true, false));
        // Its files went to a client with it: still taken, so the
        // button-up after the crossing drops it here and it is done.
        assert!(takes(true, true, true));
    }

    #[test]
    fn uri_lists_give_local_paths() {
        let list = b"# a comment\r\nfile:///home/u/a%20b.txt\r\nFILE://localhost/tmp/x\r\n\
            http://example.com/y\r\nfile://otherhost/z\r\nfile:///caf%C3%A9\nrelative\r\n\
            file:///bad%2\r\nfile:///nul%00\r\n";
        let got = parse_uri_list(list);
        assert_eq!(
            got,
            [
                PathBuf::from("/home/u/a b.txt"),
                PathBuf::from("/tmp/x"),
                PathBuf::from("/café"),
                PathBuf::from("/bad%2"),
            ]
        );
        assert!(parse_uri_list(b"").is_empty());
        assert!(parse_uri_list(b"file://").is_empty());
        assert!(parse_uri_list(b"file://localhost").is_empty());
        // PCManFM ends its list with a NUL byte; a NUL anywhere else still
        // leaves that line out.
        assert_eq!(
            parse_uri_list(b"file:///home/u/a.txt\r\nfile:///home/u/b%20c.txt\0"),
            [
                PathBuf::from("/home/u/a.txt"),
                PathBuf::from("/home/u/b c.txt")
            ]
        );
        assert_eq!(
            parse_uri_list(b"file:///a\0\r\nfile:///b\r\n"),
            [PathBuf::from("/b")]
        );
    }

    #[test]
    fn non_utf8_paths_survive() {
        let got = parse_uri_list(b"file:///tmp/%FF%FE\r\n");
        assert_eq!(
            got,
            [PathBuf::from(OsString::from_vec(b"/tmp/\xff\xfe".to_vec()))]
        );
    }

    #[test]
    fn strips_lie_on_the_outer_border() {
        // Two monitors side by side, the right one lower and shorter.
        let mons = [r(0, 0, 1920, 1080), r(1920, 200, 3200, 1000)];
        let e = |side, server_monitor| Edge {
            side,
            server_monitor,
        };
        assert_eq!(
            strips(&[e(Side::Right, None)], &mons, 2),
            [r(3198, 200, 3200, 1000)]
        );
        assert_eq!(strips(&[e(Side::Left, None)], &mons, 2), [r(0, 0, 2, 1080)]);
        // Top: only the monitor reaching the top of the desktop.
        assert_eq!(strips(&[e(Side::Top, None)], &mons, 2), [r(0, 0, 1920, 2)]);
        assert_eq!(
            strips(&[e(Side::Bottom, None)], &mons, 2),
            [r(0, 1078, 1920, 1080)]
        );
        // A named monitor, even an inner border; an unknown one gives none.
        assert_eq!(
            strips(&[e(Side::Right, Some(0))], &mons, 2),
            [r(1918, 0, 1920, 1080)]
        );
        assert!(strips(&[e(Side::Right, Some(5))], &mons, 2).is_empty());
        // The same strip twice is one strip.
        assert_eq!(
            strips(&[e(Side::Right, None), e(Side::Right, Some(1))], &mons, 2).len(),
            1
        );
    }

    #[test]
    fn strips_fit_tiny_monitors() {
        let mons = [r(0, 0, 1, 1)];
        let e = Edge {
            side: Side::Left,
            server_monitor: None,
        };
        assert_eq!(strips(&[e], &mons, 2), [r(0, 0, 1, 1)]);
    }
}
