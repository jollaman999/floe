//! X11 injector (Xfce and other X11 sessions): XTEST on a thread
//! of its own, and motion on the motion thread (see `DirectMotion`).
//!
//! X11 sessions have no RemoteDesktop portal, so input goes in through the
//! XTEST extension instead. The screen regions are the RandR monitors (the
//! whole root window when RandR lists none) in root window pixels, which is
//! what an absolute XTEST move takes. X key codes are evdev codes plus 8;
//! wheel notches are presses of buttons 4 to 7. The layout is read again
//! every `SCREEN_POLL`, so a monitor change reaches the server.
//!
//! The clipboard is shared through the `CLIPBOARD` selection (text, HTML, PNG
//! and files; see `clip::x11`).

use std::io::{self, IoSlice};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use proto::status::Status;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::reexports::x11rb_protocol::parse_display::{ConnectAddress, parse_display};
use x11rb::reexports::x11rb_protocol::xauth::get_auth;
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;

use crate::ClientError;
use crate::inject::{
    BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, Cmd, CmdReceiver, Ignored, InputCost,
    MoveNow, Op, Pos, Rect, Screen, Shared, State, cmd_channel, coalesce,
};
use crate::session::{Event, InjectorHandle};

const SCREEN_POLL: Duration = Duration::from_secs(1);
const STATS_EVERY: Duration = Duration::from_secs(1);
/// X key codes are evdev key codes plus this.
const KEYCODE_OFFSET: u32 = 8;
const NOTCH: i32 = proto::WHEEL_DELTA;
/// How many X errors are logged before the rest are only counted.
const ERRORS_LOGGED: u64 = 10;
/// How much later one more `FakeInput` motion before the newest of a burst
/// makes the newest (see [`crate::inject::STROKE_BUDGET`]). The request is
/// only written, so it is not measured as it goes. Measured once on Xvfb: the
/// X server took 10 us for each, a paint program drawing every motion had
/// each 27 us later at the median and 47 us at the most.
const MOVE_COST: InputCost = InputCost::new(Duration::from_micros(50));

fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Whether this process runs in an X11 session rather than a Wayland one:
/// `XDG_SESSION_TYPE` says x11, or there is an X display and no Wayland one.
pub(crate) fn x11_session() -> bool {
    let var = |name| std::env::var(name).ok();
    is_x11(
        var("XDG_SESSION_TYPE").as_deref(),
        var("WAYLAND_DISPLAY").as_deref(),
        var("DISPLAY").as_deref(),
    )
}

fn is_x11(session_type: Option<&str>, wayland: Option<&str>, display: Option<&str>) -> bool {
    let set = |v: Option<&str>| v.is_some_and(|v| !v.is_empty());
    session_type == Some("x11") || (!set(wayland) && set(display))
}

/// Connects to the X display and starts the injector thread. The first screen
/// layout is sent as [`Event::Screen`] before this returns. The thread ends
/// when every command sender is dropped, after applying what was queued.
pub(crate) fn start(
    events: Sender<Event>,
    status: Arc<Status>,
) -> Result<(InjectorHandle, JoinHandle<()>), ClientError> {
    let (conn, screen_num) =
        connect().map_err(|e| ClientError::Injector(format!("cannot open the X display: {e}")))?;
    let root = conn.setup().roots[screen_num].root;
    match conn
        .xtest_get_version(2, 2)
        .map_err(|e| e.to_string())
        .and_then(|c| c.reply().map_err(|e| e.to_string()))
    {
        Ok(v) => log(format!(
            "X11 session: XTEST {}.{}",
            v.major_version, v.minor_version
        )),
        Err(e) => {
            return Err(ClientError::Injector(format!(
                "the X server has no XTEST extension: {e}"
            )));
        }
    }
    let randr = conn
        .randr_query_version(1, 5)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|v| v.major_version > 1 || v.minor_version >= 5);
    let screen = read_screen(&conn, root, randr)
        .ok_or_else(|| ClientError::Injector("no monitor found".into()))?;
    let clip = match clip::x11::X11Clipboard::new()
        .map_err(|e| e.to_string())
        .and_then(|cb| crate::cliplink::ClipLink::start(Box::new(cb)).map_err(|e| e.to_string()))
    {
        Ok(link) => Some(std::sync::Arc::new(link)),
        Err(e) => {
            log(format!("clipboard not shared: {e}"));
            None
        }
    };
    let _ = events.send(Event::Screen(screen.clone()));
    let (tx, rx) = cmd_channel();
    let conn = Arc::new(conn);
    let shared = Arc::new(Shared::new(
        Injector {
            conn: conn.clone(),
            root,
            state: State::new(screen),
            wheel: Wheel::default(),
            status,
            moves: 0,
            coalesced: 0,
            stats_at: Instant::now(),
            ignored_logged: Ignored::default(),
            unmapped: Vec::new(),
            places: Vec::new(),
        },
        &rx,
    ));
    let direct = shared.clone();
    let thread = thread::Builder::new()
        .name("inject".into())
        .spawn(move || {
            proto::prio::raise_current_thread("inject");
            let mut thread = InjectThread {
                shared,
                conn,
                root,
                randr,
                events,
                errors: 0,
            };
            let why = thread.run(&rx);
            let _ = thread.events.send(Event::InjectorFailed(why));
        })?;
    Ok((
        InjectorHandle {
            cmds: tx,
            clip,
            direct: Some(direct),
        },
        thread,
    ))
}

/// The connection to the X server.
type XConn = RustConnection<XStream>;

/// The X server socket, without the `poll` before each write.
///
/// x11rb polls the socket for "readable or writable" before every write,
/// and a motion is two of them (the request, then the flush) on top of the
/// write itself. The writes do not block and a full socket says so
/// (`WouldBlock`); x11rb then reads what came in and polls again before
/// the next try. So the poll is only made, and waits, once a write found
/// the socket full; until then the socket is taken to be writable.
struct XStream {
    inner: DefaultStream,
    /// A write found the socket full, and no poll has waited since.
    full: AtomicBool,
}

impl XStream {
    fn noted(&self, r: io::Result<usize>) -> io::Result<usize> {
        if matches!(&r, Err(e) if e.kind() == io::ErrorKind::WouldBlock) {
            self.full.store(true, Ordering::Relaxed);
        }
        r
    }
}

impl Stream for XStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        if matches!(mode, PollMode::ReadAndWritable) && !self.full.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.inner.poll(mode)?;
        if mode.writable() {
            self.full.store(false, Ordering::Relaxed);
        }
        Ok(())
    }

    fn read(&self, buf: &mut [u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.inner.read(buf, fds)
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.noted(self.inner.write(buf, fds))
    }

    fn write_vectored(
        &self,
        bufs: &[IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        self.noted(self.inner.write_vectored(bufs, fds))
    }
}

/// `RustConnection::connect(None)` on an [`XStream`]: the display from
/// `DISPLAY`, its first address that answers, the Xauthority cookie for it.
fn connect() -> Result<(XConn, usize), String> {
    let display = parse_display(None).map_err(|e| e.to_string())?;
    let screen = usize::from(display.screen);
    let mut error = String::from("no address to connect to");
    for addr in display.connect_instruction() {
        match DefaultStream::connect(&addr) {
            Ok((stream, (family, address))) => {
                // A full socket holds the motion thread up until there is
                // room, and the newest motion of those that came goes in
                // then. Over TCP a short buffer would only slow it down.
                if matches!(addr, ConnectAddress::Socket(_)) {
                    crate::ei::keep_queue_short(&stream);
                }
                // As x11rb does: without a cookie, try without authorization.
                let (name, data) = get_auth(family, &address, display.display)
                    .unwrap_or(None)
                    .unwrap_or_default();
                let stream = XStream {
                    inner: stream,
                    full: AtomicBool::new(false),
                };
                return RustConnection::connect_to_stream_with_auth_info(
                    stream, screen, name, data,
                )
                .map(|c| (c, screen))
                .map_err(|e| e.to_string());
            }
            Err(e) => error = e.to_string(),
        }
    }
    Err(error)
}

/// The RandR monitors, or the root window when there are none.
fn read_screen(conn: &XConn, root: xproto::Window, randr: bool) -> Option<Screen> {
    let mut regions = Vec::new();
    if randr && let Ok(reply) = randr::get_monitors(conn, root, true).map(|c| c.reply()) {
        match reply {
            Ok(m) => regions.extend(m.monitors.iter().map(|m| Rect {
                x: i32::from(m.x),
                y: i32::from(m.y),
                w: u32::from(m.width),
                h: u32::from(m.height),
            })),
            Err(e) => log(format!("RandR monitors: {e}")),
        }
    }
    if regions.is_empty() {
        let g = conn.get_geometry(root).ok()?.reply().ok()?;
        regions.push(Rect {
            x: 0,
            y: 0,
            w: u32::from(g.width),
            h: u32::from(g.height),
        });
    }
    Screen::new(regions)
}

/// One XTEST `FakeInput` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fake {
    kind: u8,
    detail: u8,
    x: i16,
    y: i16,
}

impl Fake {
    fn new(kind: u8, detail: u8) -> Fake {
        Fake {
            kind,
            detail,
            x: 0,
            y: 0,
        }
    }

    /// An absolute move (a relative one has detail 1).
    fn move_to(x: f32, y: f32) -> Fake {
        Fake {
            kind: xproto::MOTION_NOTIFY_EVENT,
            detail: 0,
            x: x.round().clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16,
            y: y.round().clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16,
        }
    }
}

/// The X pointer button for an evdev button code.
fn x_button(code: u32) -> Option<u8> {
    Some(match code {
        BTN_LEFT => 1,
        BTN_MIDDLE => 2,
        BTN_RIGHT => 3,
        BTN_SIDE => 8,
        BTN_EXTRA => 9,
        _ => return None,
    })
}

/// Wheel amounts not yet a whole notch, per axis.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Wheel {
    x: i32,
    y: i32,
}

impl Wheel {
    /// Adds a scroll (120 per notch, positive = down / right, as [`Op::Scroll`])
    /// and returns the X buttons to click, one per whole notch: 4 up, 5 down,
    /// 6 left, 7 right. What is left over waits for the next scroll the same
    /// way; a turn the other way starts anew, as in the kernel, or what is
    /// left would swallow its first notch.
    fn clicks(&mut self, dx: i32, dy: i32) -> Vec<u8> {
        let mut out = Vec::new();
        for (rest, d, less, more) in [(&mut self.y, dy, 4u8, 5u8), (&mut self.x, dx, 6, 7)] {
            if rest.signum() == -d.signum() {
                *rest = 0;
            }
            *rest = rest.saturating_add(d);
            while *rest >= NOTCH {
                *rest -= NOTCH;
                out.push(more);
            }
            while *rest <= -NOTCH {
                *rest += NOTCH;
                out.push(less);
            }
        }
        out
    }
}

/// The XTEST requests for `op`; empty when X has no way to inject it.
fn fakes_of(op: &Op, wheel: &mut Wheel) -> Vec<Fake> {
    match *op {
        Op::MoveTo { x, y } => vec![Fake::move_to(x, y)],
        Op::Button { code, down } => x_button(code)
            .map(|b| {
                let kind = if down {
                    xproto::BUTTON_PRESS_EVENT
                } else {
                    xproto::BUTTON_RELEASE_EVENT
                };
                vec![Fake::new(kind, b)]
            })
            .unwrap_or_default(),
        Op::Scroll { dx, dy } => wheel
            .clicks(dx, dy)
            .into_iter()
            .flat_map(|b| {
                [
                    Fake::new(xproto::BUTTON_PRESS_EVENT, b),
                    Fake::new(xproto::BUTTON_RELEASE_EVENT, b),
                ]
            })
            .collect(),
        Op::Key { code, down } => u8::try_from(code + KEYCODE_OFFSET)
            .map(|k| {
                let kind = if down {
                    xproto::KEY_PRESS_EVENT
                } else {
                    xproto::KEY_RELEASE_EVENT
                };
                vec![Fake::new(kind, k)]
            })
            .unwrap_or_default(),
    }
}

/// What the injector thread and the motion thread share, behind one lock.
struct Injector {
    conn: Arc<XConn>,
    root: xproto::Window,
    state: State,
    wheel: Wheel,
    status: Arc<Status>,
    moves: u64,
    coalesced: u64,
    stats_at: Instant,
    ignored_logged: Ignored,
    /// Key codes and buttons already logged as having no X mapping.
    unmapped: Vec<String>,
    /// Kept from path to path, so a path allocates nothing.
    places: Vec<Pos>,
}

/// The `inject` thread: applies the commands, follows the monitors and
/// reads the errors the X server sends back.
struct InjectThread {
    shared: Arc<Shared<Injector>>,
    /// The same connection the injector has, for the round trips made
    /// without holding the lock.
    conn: Arc<XConn>,
    root: xproto::Window,
    randr: bool,
    events: Sender<Event>,
    /// X errors seen so far.
    errors: u64,
}

impl InjectThread {
    /// Runs until the connection side goes away or the X connection breaks;
    /// returns why.
    fn run(&mut self, rx: &CmdReceiver) -> String {
        let mut batch = Vec::new();
        let mut screen_at = Instant::now();
        loop {
            match rx.recv_timeout(SCREEN_POLL) {
                Ok(c) => {
                    batch.push(c);
                    batch.extend(rx.try_iter());
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    let _ = self.conn.flush();
                    return "stopped".into();
                }
            }
            if !batch.is_empty() {
                let received = batch.len();
                let mut inj = self.shared.lock();
                let r = inj.apply(&mut batch);
                rx.applied(received);
                drop(inj);
                batch.clear();
                if let Err(why) = r {
                    return why;
                }
            }
            if screen_at.elapsed() >= SCREEN_POLL {
                if let Err(why) = self.check_screen() {
                    return why;
                }
                screen_at = Instant::now();
            }
            if let Err(why) = self.read_errors() {
                return why;
            }
            self.shared.lock().log_stats();
        }
    }

    /// Reads the monitors again. The round trips go without the lock, so
    /// the motion thread does not wait for them.
    fn check_screen(&mut self) -> Result<(), String> {
        // A broken connection shows up here even while nothing is injected.
        self.conn
            .get_input_focus()
            .map_err(|e| format!("X connection: {e}"))?
            .reply()
            .map_err(|e| format!("X connection: {e}"))?;
        let Some(screen) = read_screen(&self.conn, self.root, self.randr) else {
            return Ok(());
        };
        let mut inj = self.shared.lock();
        if *inj.state.screen() != screen {
            log(format!("monitors changed: {screen}"));
            inj.state.set_screen(screen.clone());
            drop(inj);
            let _ = self.events.send(Event::Screen(screen));
        }
        Ok(())
    }

    /// Logs the errors the X server sent back for earlier requests.
    fn read_errors(&mut self) -> Result<(), String> {
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(x11rb::protocol::Event::Error(e))) => {
                    self.errors += 1;
                    if self.errors <= ERRORS_LOGGED {
                        log(format!("X error: {e:?}"));
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => return Ok(()),
                Err(e) => return Err(format!("X connection: {e}")),
            }
        }
    }
}

impl Injector {
    fn fake(&self, f: Fake) -> Result<(), String> {
        self.conn
            .xtest_fake_input(
                f.kind,
                f.detail,
                x11rb::CURRENT_TIME,
                self.root,
                f.x,
                f.y,
                0,
            )
            .map(|_| ())
            .map_err(|e| format!("X connection: {e}"))
    }

    fn flush(&self) -> Result<(), String> {
        self.conn.flush().map_err(|e| format!("X connection: {e}"))
    }

    fn count_move(&mut self) {
        self.moves += 1;
        self.status.count_motion();
    }

    fn apply(&mut self, batch: &mut Vec<Cmd>) -> Result<(), String> {
        self.coalesced += coalesce(batch, &self.state, MOVE_COST.keep()) as u64;
        let mut ops = Vec::new();
        let was = self.state.entered();
        for c in batch.iter() {
            self.state.handle(*c, &mut ops);
        }
        if was && !self.state.entered() {
            self.wheel = Wheel::default();
            if self.state.ignored != self.ignored_logged {
                log(format!("ignored so far: {:?}", self.state.ignored));
                self.ignored_logged = self.state.ignored;
            }
        }
        let mut sent = false;
        for op in &ops {
            if matches!(op, Op::MoveTo { .. }) {
                self.count_move();
            }
            let fakes = fakes_of(op, &mut self.wheel);
            if fakes.is_empty() && !matches!(op, Op::Scroll { .. }) {
                let what = match *op {
                    Op::Key { code, .. } => format!("key {code}"),
                    Op::Button { code, .. } => format!("button {code:#x}"),
                    _ => format!("{op:?}"),
                };
                if !self.unmapped.contains(&what) {
                    log(format!("no X11 mapping for {what}, dropping it"));
                    self.unmapped.push(what);
                }
            }
            for f in fakes {
                self.fake(f)?;
                sent = true;
            }
        }
        if sent {
            self.flush()?;
        }
        Ok(())
    }

    fn log_stats(&mut self) {
        let elapsed = self.stats_at.elapsed();
        if elapsed < STATS_EVERY {
            return;
        }
        if self.moves > 0 && proto::status::verbose() {
            log(format!(
                "current rate {} Hz (coalesced {})",
                (self.moves as f64 / elapsed.as_secs_f64()).round(),
                self.coalesced
            ));
        }
        self.moves = 0;
        self.coalesced = 0;
        self.stats_at = Instant::now();
    }
}

impl MoveNow for Injector {
    fn cmds_now(&mut self, cmds: &mut Vec<Cmd>) -> bool {
        self.apply(cmds).is_ok()
    }

    /// One `FakeInput` and a flush (one write to the X server, no round
    /// trip), as `apply` does for a lone motion. The errors the X server
    /// sends back are left for the injector thread to read.
    fn move_now(&mut self, p: Pos) -> bool {
        let Some(Pos { x, y, .. }) = self.state.motion(p) else {
            return true;
        };
        self.count_move();
        let sent = self
            .fake(Fake::move_to(x as f32, y as f32))
            .and_then(|()| self.flush());
        self.log_stats();
        sent.is_ok()
    }

    /// A `FakeInput` for each place [`State::path`] keeps and one flush:
    /// the X server moves through them in order.
    fn path_now(&mut self, points: &[Pos]) -> bool {
        let mut places = std::mem::take(&mut self.places);
        self.state.path(points, MOVE_COST.keep(), &mut places);
        let mut sent = Ok(());
        for &Pos { x, y, .. } in &places {
            self.count_move();
            sent = sent.and_then(|()| self.fake(Fake::move_to(x as f32, y as f32)));
        }
        if !places.is_empty() {
            sent = sent.and_then(|()| self.flush());
        }
        self.places = places;
        self.log_stats();
        sent.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stream_polls_only_once_a_write_found_it_full() {
        use std::io::Read;
        use std::os::unix::net::UnixStream;
        let (ours, mut peer) = UnixStream::pair().unwrap();
        let (inner, _) = DefaultStream::from_unix_stream(ours).unwrap();
        let s = XStream {
            inner,
            full: AtomicBool::new(false),
        };
        // Nothing to read and nothing polled: returns at once.
        s.poll(PollMode::ReadAndWritable).unwrap();
        let chunk = [0u8; 4096];
        let mut fds = Vec::new();
        let mut written = 0;
        loop {
            match s.write(&chunk, &mut fds) {
                Ok(n) => written += n,
                Err(e) => {
                    assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
                    break;
                }
            }
        }
        assert!(s.full.load(Ordering::Relaxed));
        let reader = thread::spawn(move || {
            peer.set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let mut buf = [0u8; 65536];
            let mut total = 0;
            while let Ok(n) = peer.read(&mut buf) {
                if n == 0 {
                    break;
                }
                total += n;
            }
            total
        });
        // Waits for the peer to make room, then writes go on.
        s.poll(PollMode::ReadAndWritable).unwrap();
        assert!(!s.full.load(Ordering::Relaxed));
        written += s.write(&chunk, &mut fds).unwrap();
        drop(s);
        assert_eq!(reader.join().unwrap(), written);
    }

    #[test]
    fn picks_x11_from_the_session_type_or_the_displays() {
        assert!(is_x11(Some("x11"), None, Some(":0")));
        assert!(is_x11(Some("x11"), Some("wayland-0"), Some(":0")));
        assert!(is_x11(None, None, Some(":0")));
        assert!(is_x11(Some("tty"), Some(""), Some(":1")));
        assert!(!is_x11(Some("wayland"), Some("wayland-0"), Some(":0")));
        assert!(!is_x11(None, Some("wayland-0"), Some(":0")));
        assert!(!is_x11(None, None, None));
        assert!(!is_x11(None, None, Some("")));
    }

    #[test]
    fn wheel_notches_click_buttons_4_to_7_and_keep_the_rest() {
        let mut w = Wheel::default();
        // Positive dy is down (button 5), positive dx is right (button 7).
        assert_eq!(w.clicks(0, 120), vec![5]);
        assert_eq!(w.clicks(0, -240), vec![4, 4]);
        assert_eq!(w.clicks(120, 0), vec![7]);
        assert_eq!(w.clicks(-120, 0), vec![6]);
        assert_eq!(w.clicks(0, 60), Vec::<u8>::new());
        assert_eq!(w.clicks(0, 60), vec![5]);
        assert_eq!(w.clicks(0, -50), Vec::<u8>::new());
        assert_eq!(w, Wheel { x: 0, y: -50 });
    }

    #[test]
    fn a_notch_the_other_way_clicks_whatever_is_left() {
        let mut w = Wheel::default();
        for (dx, dy, want) in [
            (0, 180, vec![5]),
            (0, -120, vec![4]),
            (-180, 0, vec![6]),
            (120, 0, vec![7]),
            // What is left goes on the same way, and each axis on its own.
            (60, 60, vec![]),
            (0, 60, vec![5]),
            (60, -15, vec![7]),
        ] {
            assert_eq!(w.clicks(dx, dy), want, "{dx} {dy}");
        }
        assert_eq!(w, Wheel { x: 0, y: -15 });
        for i in 1..8 {
            assert_eq!(w.clicks(0, -15), if i == 7 { vec![4] } else { vec![] });
        }
    }

    #[test]
    fn ops_become_xtest_requests() {
        let mut w = Wheel::default();
        assert_eq!(
            fakes_of(&Op::MoveTo { x: 10.4, y: 20.6 }, &mut w),
            vec![Fake {
                kind: xproto::MOTION_NOTIFY_EVENT,
                detail: 0,
                x: 10,
                y: 21
            }]
        );
        for (code, b) in [
            (BTN_LEFT, 1),
            (BTN_MIDDLE, 2),
            (BTN_RIGHT, 3),
            (BTN_SIDE, 8),
            (BTN_EXTRA, 9),
        ] {
            assert_eq!(
                fakes_of(&Op::Button { code, down: true }, &mut w),
                vec![Fake::new(xproto::BUTTON_PRESS_EVENT, b)]
            );
        }
        assert!(
            fakes_of(
                &Op::Button {
                    code: 0x115,
                    down: true
                },
                &mut w
            )
            .is_empty()
        );
        // KEY_A (30) is X key code 38.
        assert_eq!(
            fakes_of(
                &Op::Key {
                    code: 30,
                    down: false
                },
                &mut w
            ),
            vec![Fake::new(xproto::KEY_RELEASE_EVENT, 38)]
        );
        assert!(
            fakes_of(
                &Op::Key {
                    code: 248,
                    down: true
                },
                &mut w
            )
            .is_empty()
        );
        assert_eq!(
            fakes_of(&Op::Scroll { dx: 0, dy: -120 }, &mut w),
            vec![
                Fake::new(xproto::BUTTON_PRESS_EVENT, 4),
                Fake::new(xproto::BUTTON_RELEASE_EVENT, 4)
            ]
        );
    }
}
