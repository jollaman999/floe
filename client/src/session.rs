//! The connection to the server: handshake, `Hello` / `Welcome`, the control
//! messages and the motion datagrams, the clipboard, and reconnecting.
//! Platform independent; the injector behind [`InjectorHandle`] does the
//! platform part.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use proto::status::Status;
use proto::{Conn, ConnReader, ConnWriter, MotionReceiver, MotionSender, Msg, PROTOCOL_VERSION};

use crate::cliplink::ClipLink;
use crate::inject::{Cmd, Screen};
use crate::{ClientConfig, ClientError};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait for the handshake and the `Welcome` reply.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const RECONNECT_DELAY: Duration = Duration::from_secs(2);
/// How often the punch (a motion datagram at 0, 0) goes to the server, so it
/// learns, and NATs and firewalls keep open, the address motion is sent back to.
/// The first one goes right after `Welcome`.
const KEEPALIVE_EVERY: Duration = Duration::from_secs(2);
const MOTION_POLL: Duration = Duration::from_millis(500);
const STATS_EVERY: Duration = Duration::from_secs(1);
/// How often the main loop looks for a quit request.
const QUIT_POLL: Duration = Duration::from_millis(100);

/// What the main loop waits for.
#[derive(Debug)]
pub(crate) enum Event {
    /// The injector has a (new) screen layout.
    Screen(Screen),
    /// The injector stopped and cannot inject any more.
    InjectorFailed(String),
    /// Connection number `id` ended.
    ConnEnded { id: u64, reason: String },
    /// Ends `serve`; used by tests.
    #[cfg_attr(not(test), allow(dead_code))]
    Stop,
}

/// The running injector, seen from the connection side.
pub(crate) struct InjectorHandle {
    pub cmds: Sender<Cmd>,
    /// The desktop clipboard, when the session has access to it; each
    /// connection in turn shares it with the server.
    pub clip: Option<Arc<ClipLink>>,
}

fn log(msg: impl AsRef<str>) {
    eprintln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Waits for the injector's first screen layout.
pub(crate) fn wait_screen(events: &Receiver<Event>) -> Result<Screen, ClientError> {
    loop {
        match events.recv() {
            Ok(Event::Screen(s)) => return Ok(s),
            Ok(Event::InjectorFailed(r)) => return Err(ClientError::Injector(r)),
            Ok(Event::Stop) | Err(_) => return Err(ClientError::Injector("stopped".into())),
            Ok(Event::ConnEnded { .. }) => {}
        }
    }
}

/// Connects, serves and reconnects until the injector fails, `Event::Stop` or
/// a quit request in `status`.
pub(crate) fn serve(
    cfg: &ClientConfig,
    mut screen: Screen,
    inj: &InjectorHandle,
    status: &Status,
    events_tx: &Sender<Event>,
    events: &Receiver<Event>,
) -> Result<(), ClientError> {
    log(format!("screen {screen}"));
    let server = cfg.server.to_string();
    let mut id = 0;
    loop {
        if status.quit_requested() {
            log("quit");
            return Ok(());
        }
        id += 1;
        match Connection::open(cfg, &screen, inj, events_tx, id) {
            Ok(conn) => {
                status.set_connected(&server);
                let r = wait_conn(&conn, id, &mut screen, status, events);
                let reason = conn.close();
                let _ = inj.cmds.send(Cmd::Disconnected);
                match r {
                    Wait::Ended(why) => log(format!("disconnected: {}", why.unwrap_or(reason))),
                    Wait::Exit(r) => return r,
                }
                status.set_connecting(&server);
            }
            Err(e) => {
                log(format!("connecting to {}: {e}", cfg.server));
                status.set_error(&format!("Cannot connect to {server}: {e}"));
            }
        }
        let until = Instant::now() + RECONNECT_DELAY;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match events.recv_timeout(left.min(QUIT_POLL)) {
                Err(RecvTimeoutError::Timeout) if status.quit_requested() => {
                    log("quit");
                    return Ok(());
                }
                Err(RecvTimeoutError::Timeout) if left.is_zero() => break,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
                Ok(Event::Screen(s)) => {
                    log(format!("screen changed to {s}"));
                    screen = s;
                }
                Ok(Event::InjectorFailed(r)) => return Err(ClientError::Injector(r)),
                Ok(Event::Stop) => return Ok(()),
                Ok(Event::ConnEnded { .. }) => {}
            }
        }
    }
}

enum Wait {
    /// The connection ended; `Some` overrides the reason the threads saw.
    Ended(Option<String>),
    Exit(Result<(), ClientError>),
}

fn wait_conn(
    conn: &Connection,
    id: u64,
    screen: &mut Screen,
    status: &Status,
    events: &Receiver<Event>,
) -> Wait {
    loop {
        let event = match events.recv_timeout(QUIT_POLL) {
            Ok(e) => Ok(e),
            Err(RecvTimeoutError::Timeout) if status.quit_requested() => {
                log("quit, releasing what is held down");
                conn.shutdown();
                return Wait::Exit(Ok(()));
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => Err(()),
        };
        match event {
            Ok(Event::ConnEnded { id: ended, reason }) if ended == id => {
                return Wait::Ended(Some(reason));
            }
            Ok(Event::ConnEnded { .. }) => {}
            Ok(Event::Screen(s)) => {
                if s == *screen {
                    continue;
                }
                // Hello is the only place the size goes; reconnect to send it.
                log(format!("screen changed to {s}, reconnecting"));
                *screen = s;
                conn.shutdown();
                return Wait::Ended(Some("screen changed".into()));
            }
            Ok(Event::InjectorFailed(r)) => {
                conn.shutdown();
                return Wait::Exit(Err(ClientError::Injector(r)));
            }
            Ok(Event::Stop) | Err(_) => {
                conn.shutdown();
                return Wait::Exit(Ok(()));
            }
        }
    }
}

/// One connected session with its two threads.
struct Connection {
    /// The control socket, to shut down without waiting for the writer, which
    /// a large clipboard offer may hold.
    stream: TcpStream,
    clip: Option<Arc<ClipLink>>,
    stop: Arc<AtomicBool>,
    control: Option<JoinHandle<String>>,
    motion: Option<JoinHandle<()>>,
}

impl Connection {
    fn open(
        cfg: &ClientConfig,
        screen: &Screen,
        inj: &InjectorHandle,
        events_tx: &Sender<Event>,
        id: u64,
    ) -> Result<Connection, ClientError> {
        let stream = TcpStream::connect_timeout(&cfg.server, CONNECT_TIMEOUT)?;
        let control_stream = stream.try_clone()?;
        let timeouts = stream.try_clone()?;
        timeouts.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        timeouts.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let mut conn = Conn::client(stream, &cfg.secret)?;
        let b = screen.bounds();
        conn.send(&Msg::Hello {
            version: PROTOCOL_VERSION,
            screen_w: b.w,
            screen_h: b.h,
            name: cfg.name.clone(),
            scale_pct: screen.scale_pct(),
        })?;
        let session_id = match conn.recv()? {
            Msg::Welcome {
                version,
                session_id,
            } if version == PROTOCOL_VERSION => session_id,
            Msg::Welcome { version, .. } => {
                return Err(ClientError::Protocol(format!(
                    "server speaks version {version}, this client {PROTOCOL_VERSION}"
                )));
            }
            other => {
                return Err(ClientError::Protocol(format!(
                    "expected Welcome, got {}",
                    kind(&other)
                )));
            }
        };
        timeouts.set_read_timeout(None)?;
        timeouts.set_write_timeout(None)?;
        log(format!(
            "connected to {} (session {session_id:016x}), sent screen {}x{}",
            cfg.server, b.w, b.h
        ));

        let local: IpAddr = match cfg.server.ip() {
            IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        let udp = UdpSocket::bind(SocketAddr::new(local, 0))?;
        let receiver = conn.motion_receiver(udp.try_clone()?);
        let sender = conn.motion_sender(udp, cfg.server);
        let (reader, writer) = conn.split();
        let writer = Arc::new(Mutex::new(writer));
        let stop = Arc::new(AtomicBool::new(false));

        let motion = {
            let (stop, cmds) = (stop.clone(), inj.cmds.clone());
            thread::Builder::new()
                .name("motion".into())
                .spawn(move || motion_loop(receiver, sender, cmds, &stop))?
        };
        if let Some(link) = &inj.clip {
            let writer = writer.clone();
            link.connect(move |m| {
                writer
                    .lock()
                    .map(|mut w| w.send(&m).is_ok())
                    .unwrap_or(false)
            });
            if link.files_enabled() {
                crate::filelink::open(cfg, link);
            }
        }
        let control = {
            let (writer, cmds, events) = (writer.clone(), inj.cmds.clone(), events_tx.clone());
            let (stop, clip) = (stop.clone(), inj.clip.clone());
            thread::Builder::new()
                .name("control".into())
                .spawn(move || {
                    let reason = control_loop(reader, &writer, &cmds, clip.as_deref());
                    stop.store(true, Ordering::Relaxed);
                    let _ = events.send(Event::ConnEnded {
                        id,
                        reason: reason.clone(),
                    });
                    reason
                })?
        };
        Ok(Connection {
            stream: control_stream,
            clip: inj.clip.clone(),
            stop,
            control: Some(control),
            motion: Some(motion),
        })
    }

    fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    /// Stops both threads and the clipboard sharing; returns why the control
    /// channel ended.
    fn close(mut self) -> String {
        self.stop.store(true, Ordering::Relaxed);
        self.shutdown();
        if let Some(link) = self.clip.take() {
            link.disconnect();
            link.detach_files();
        }
        let reason = self
            .control
            .take()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| "control thread panicked".into())
            })
            .unwrap_or_default();
        if let Some(h) = self.motion.take() {
            let _ = h.join();
        }
        reason
    }
}

fn kind(m: &Msg) -> &'static str {
    match m {
        Msg::Hello { .. } => "Hello",
        Msg::Welcome { .. } => "Welcome",
        Msg::Enter { .. } => "Enter",
        Msg::Leave => "Leave",
        Msg::Key { .. } => "Key",
        Msg::Button { .. } => "Button",
        Msg::Wheel { .. } => "Wheel",
        Msg::ClipOffer { .. } => "ClipOffer",
        Msg::ClipRequest { .. } => "ClipRequest",
        Msg::FileOffer { .. } => "FileOffer",
        Msg::FileChunk { .. } => "FileChunk",
        Msg::FileDone { .. } => "FileDone",
        Msg::Ping { .. } => "Ping",
        Msg::Pong { .. } => "Pong",
        Msg::Bye => "Bye",
    }
}

/// The command a control message turns into, if any.
pub(crate) fn command_of(m: &Msg) -> Option<Cmd> {
    Some(match *m {
        Msg::Enter { x, y } => Cmd::Enter { x, y },
        Msg::Leave => Cmd::Leave,
        Msg::Key { code, down } => Cmd::Key { code, down },
        Msg::Button { button, down } => Cmd::Button { button, down },
        Msg::Wheel { dx, dy } => Cmd::Wheel { dx, dy },
        _ => return None,
    })
}

/// Reads control messages until the channel ends; returns why.
fn control_loop(
    mut reader: ConnReader,
    writer: &Mutex<ConnWriter>,
    cmds: &Sender<Cmd>,
    clip: Option<&ClipLink>,
) -> String {
    let mut ignored_kinds: Vec<&'static str> = Vec::new();
    loop {
        let msg = match reader.recv() {
            Ok(m) => m,
            Err(proto::ProtoError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return "server closed the connection".into();
            }
            Err(e) => return e.to_string(),
        };
        let msg = match (msg, clip) {
            (Msg::ClipOffer { seq, formats }, Some(link)) => {
                link.offer(seq, formats);
                continue;
            }
            (m, _) => m,
        };
        match &msg {
            Msg::Enter { x, y } => log(format!("enter at ({x}, {y})")),
            Msg::Leave => log("leave"),
            Msg::Ping { t_us } => {
                let r = writer
                    .lock()
                    .map_err(|_| "writer poisoned".to_string())
                    .and_then(|mut w| {
                        w.send(&Msg::Pong { t_us: *t_us })
                            .map_err(|e| e.to_string())
                    });
                if let Err(e) = r {
                    return format!("sending Pong: {e}");
                }
            }
            Msg::Bye => return "server said Bye".into(),
            _ => {}
        }
        match command_of(&msg) {
            Some(c) => {
                if cmds.send(c).is_err() {
                    return "injector stopped".into();
                }
            }
            None => {
                let k = kind(&msg);
                if !matches!(msg, Msg::Ping { .. } | Msg::Pong { .. })
                    && !ignored_kinds.contains(&k)
                {
                    log(format!("ignoring {k} messages"));
                    ignored_kinds.push(k);
                }
            }
        }
    }
}

/// Per-second motion counts for the log.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MotionStats {
    /// Accepted datagrams.
    pub accepted: u64,
    /// Accepted but replaced by a newer one already waiting in the socket.
    pub superseded: u64,
    pub stale: u64,
    pub bad: u64,
}

impl MotionStats {
    /// The log line for one interval, `None` when nothing happened.
    pub fn line(&self, secs: f64) -> Option<String> {
        if *self == MotionStats::default() {
            return None;
        }
        let rate = (self.accepted as f64 / secs.max(1e-3)).round() as u64;
        Some(format!(
            "motion {rate}/s (superseded {}, dropped stale {}, bad {})",
            self.superseded, self.stale, self.bad
        ))
    }
}

fn motion_loop(
    mut rx: MotionReceiver,
    mut keepalive: MotionSender,
    cmds: Sender<Cmd>,
    stop: &AtomicBool,
) {
    if let Err(e) = rx.socket().set_read_timeout(Some(MOTION_POLL)) {
        log(format!("motion socket: {e}"));
        return;
    }
    let mut next_keepalive = Instant::now();
    let mut stats = MotionStats::default();
    let mut interval_start = Instant::now();
    let (mut stale_seen, mut bad_seen) = (0, 0);
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= next_keepalive {
            if let Err(e) = keepalive.send(0, 0) {
                log(format!("motion keepalive: {e}"));
            }
            next_keepalive = now + KEEPALIVE_EVERY;
        }
        match rx.recv() {
            Ok((m, _)) => {
                let (latest, superseded) = drain_newest(&mut rx, (m.x, m.y));
                stats.accepted += 1 + superseded;
                stats.superseded += superseded;
                if cmds
                    .send(Cmd::Motion {
                        x: latest.0,
                        y: latest.1,
                    })
                    .is_err()
                {
                    return;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => {
                log(format!("motion socket: {e}"));
                thread::sleep(Duration::from_millis(100));
            }
        }
        let elapsed = interval_start.elapsed();
        if elapsed >= STATS_EVERY {
            stats.stale = rx.dropped_stale() - stale_seen;
            stats.bad = rx.dropped_bad() - bad_seen;
            (stale_seen, bad_seen) = (rx.dropped_stale(), rx.dropped_bad());
            if let Some(line) = stats.line(elapsed.as_secs_f64())
                && proto::status::verbose()
            {
                log(line);
            }
            stats = MotionStats::default();
            interval_start = Instant::now();
        }
    }
}

/// Reads whatever accepted datagrams are already waiting and returns the newest
/// position with how many were passed over.
fn drain_newest(rx: &mut MotionReceiver, first: (i32, i32)) -> ((i32, i32), u64) {
    let mut latest = first;
    let mut superseded = 0;
    if rx.socket().set_nonblocking(true).is_err() {
        return (latest, 0);
    }
    while let Ok((m, _)) = rx.recv() {
        latest = (m.x, m.y);
        superseded += 1;
    }
    let _ = rx.socket().set_nonblocking(false);
    (latest, superseded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inject::Rect;
    use proto::{BUTTON_LEFT, MotionDrop, MotionFilter};
    use std::net::TcpListener;
    use std::sync::mpsc;

    #[test]
    fn stats_line_only_with_activity() {
        assert_eq!(MotionStats::default().line(1.0), None);
        let s = MotionStats {
            accepted: 500,
            superseded: 3,
            stale: 2,
            bad: 1,
        };
        assert_eq!(
            s.line(0.5).unwrap(),
            "motion 1000/s (superseded 3, dropped stale 2, bad 1)"
        );
    }

    #[test]
    fn control_messages_map_to_commands() {
        assert_eq!(
            command_of(&Msg::Enter { x: 1, y: 2 }),
            Some(Cmd::Enter { x: 1, y: 2 })
        );
        assert_eq!(command_of(&Msg::Leave), Some(Cmd::Leave));
        assert_eq!(
            command_of(&Msg::Wheel { dx: 0, dy: -120 }),
            Some(Cmd::Wheel { dx: 0, dy: -120 })
        );
        assert_eq!(command_of(&Msg::Ping { t_us: 1 }), None);
        assert_eq!(command_of(&Msg::Bye), None);
    }

    fn screen() -> Screen {
        Screen::new(vec![Rect {
            x: 0,
            y: 0,
            w: 1280,
            h: 800,
        }])
        .unwrap()
    }

    /// A fake server: checks Hello, learns the motion address from the
    /// keepalive, then plays Enter, motion, a key and Leave, answers Ping and
    /// hangs up. Returns the Hello it got and the Pong.
    fn fake_server(listener: TcpListener, udp: UdpSocket) -> (Msg, Msg) {
        let (s, _) = listener.accept().unwrap();
        let mut conn = Conn::server(s, "pw").unwrap();
        let hello = conn.recv().unwrap();
        conn.send(&Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id: 7,
        })
        .unwrap();
        let mut filter = MotionFilter::new(conn.udp_rx_key());
        let mut buf = [0u8; 64];
        let peer = loop {
            let (n, from) = udp.recv_from(&mut buf).unwrap();
            match filter.open(&buf[..n]) {
                Ok(m) => {
                    assert_eq!((m.x, m.y), (0, 0));
                    break from;
                }
                Err(MotionDrop::Stale) => {}
                Err(e) => panic!("keepalive rejected: {e:?}"),
            }
        };
        let mut motion = conn.motion_sender(udp, peer);
        conn.send(&Msg::Enter { x: 0, y: 400 }).unwrap();
        thread::sleep(Duration::from_millis(100));
        for i in 1..=50 {
            motion.send(i * 10, 400).unwrap();
        }
        thread::sleep(Duration::from_millis(200));
        conn.send(&Msg::Button {
            button: BUTTON_LEFT,
            down: true,
        })
        .unwrap();
        conn.send(&Msg::Key {
            code: 30,
            down: true,
        })
        .unwrap();
        conn.send(&Msg::Ping { t_us: 99 }).unwrap();
        let pong = conn.recv().unwrap();
        conn.send(&Msg::Leave).unwrap();
        thread::sleep(Duration::from_millis(100));
        (hello, pong)
    }

    /// Accepts the client's next connection and answers its Hello.
    fn accept(listener: &TcpListener) -> Conn {
        let (s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut conn = Conn::server(s, "pw").unwrap();
        assert!(matches!(conn.recv().unwrap(), Msg::Hello { .. }));
        conn.send(&Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id: 1,
        })
        .unwrap();
        conn
    }

    #[test]
    fn the_clipboard_follows_each_connection_and_is_released_at_the_end() {
        use crate::cliplink::tests::{Boxed, FakeClipboard, text};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _udp = UdpSocket::bind(addr).unwrap();
        let fake = FakeClipboard::default();
        let link = Arc::new(ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap());
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr,
            secret: "pw".into(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx,
                    clip: Some(link),
                };
                serve(&cfg, screen(), &inj, &Status::new(), &ev_tx, &ev_rx)
            })
        };

        let mut first = accept(&listener);
        first
            .send(&Msg::ClipOffer {
                seq: 4,
                formats: text("from the server"),
            })
            .unwrap();
        assert_eq!(fake.wait_sets(1), vec![text("from the server")]);
        fake.change(text("copied here"));
        assert_eq!(
            first.recv().unwrap(),
            Msg::ClipOffer {
                seq: 0,
                formats: text("copied here")
            }
        );
        drop(first);

        let mut second = accept(&listener);
        second.send(&Msg::Ping { t_us: 1 }).unwrap();
        assert_eq!(second.recv().unwrap(), Msg::Pong { t_us: 1 });
        fake.change(text("copied again"));
        assert_eq!(
            second.recv().unwrap(),
            Msg::ClipOffer {
                seq: 1,
                formats: text("copied again")
            }
        );

        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());
        assert!(*fake.dropped.lock().unwrap());
        assert_eq!(fake.wait_sets(1).len(), 1);
    }

    #[test]
    fn status_follows_the_connection_and_a_quit_releases_and_returns() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _udp = UdpSocket::bind(addr).unwrap();
        let status = Arc::new(Status::new());
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr,
            secret: "pw".into(),
            name: "test-desk".into(),
        };
        let client = {
            let status = status.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx,
                    clip: None,
                };
                let r = serve(&cfg, screen(), &inj, &status, &ev_tx, &ev_rx);
                (r, Instant::now())
            })
        };
        let mut conn = accept(&listener);
        conn.send(&Msg::Enter { x: 1, y: 2 }).unwrap();
        conn.send(&Msg::Key {
            code: 30,
            down: true,
        })
        .unwrap();
        conn.send(&Msg::Ping { t_us: 5 }).unwrap();
        assert_eq!(conn.recv().unwrap(), Msg::Pong { t_us: 5 });
        let snap = status.snapshot();
        assert_eq!(snap.state, proto::status::LinkState::Connected);
        assert_eq!(snap.peer, addr.to_string());

        let asked = Instant::now();
        status.request_quit();
        let (r, ended) = client.join().unwrap();
        assert!(r.is_ok(), "{r:?}");
        // The motion thread notices the stop within one MOTION_POLL.
        let took = ended - asked;
        assert!(took < MOTION_POLL + QUIT_POLL * 5, "{took:?}");
        let got: Vec<Cmd> = cmd_rx.try_iter().collect();
        assert_eq!(
            got,
            vec![
                Cmd::Enter { x: 1, y: 2 },
                Cmd::Key {
                    code: 30,
                    down: true
                },
                Cmd::Disconnected,
            ]
        );
    }

    #[test]
    fn a_failed_connect_shows_as_an_error_until_it_connects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let status = Arc::new(Status::new());
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr,
            secret: "pw".into(),
            name: "test-desk".into(),
        };
        let client = {
            let status = status.clone();
            thread::spawn(move || {
                let inj = InjectorHandle {
                    cmds: cmd_tx,
                    clip: None,
                };
                serve(&cfg, screen(), &inj, &status, &ev_tx, &ev_rx)
            })
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while status.snapshot().state != proto::status::LinkState::Error {
            assert!(Instant::now() < deadline, "no error shown");
            thread::sleep(Duration::from_millis(20));
        }
        let snap = status.snapshot();
        assert!(
            snap.error
                .starts_with(&format!("Cannot connect to {addr}: ")),
            "{}",
            snap.error
        );
        assert_eq!(snap.peer, "");
        status.request_quit();
        assert!(client.join().unwrap().is_ok());
    }

    #[test]
    fn serves_a_session_and_reports_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let udp = UdpSocket::bind(addr).unwrap();
        let server = thread::spawn(move || fake_server(listener, udp));

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cfg = ClientConfig {
            server: addr,
            secret: "pw".into(),
            name: "test-desk".into(),
        };
        let client = {
            let ev_tx = ev_tx.clone();
            thread::spawn(move || {
                serve(
                    &cfg,
                    screen(),
                    &InjectorHandle {
                        cmds: cmd_tx,
                        clip: None,
                    },
                    &Status::new(),
                    &ev_tx,
                    &ev_rx,
                )
            })
        };
        let (hello, pong) = server.join().unwrap();
        assert_eq!(
            hello,
            Msg::Hello {
                version: PROTOCOL_VERSION,
                screen_w: 1280,
                screen_h: 800,
                name: "test-desk".into(),
                scale_pct: 100
            }
        );
        assert_eq!(pong, Msg::Pong { t_us: 99 });

        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !got.contains(&Cmd::Disconnected) && Instant::now() < deadline {
            if let Ok(c) = cmd_rx.recv_timeout(Duration::from_millis(100)) {
                got.push(c);
            }
        }
        ev_tx.send(Event::Stop).unwrap();
        assert!(client.join().unwrap().is_ok());

        let motions: Vec<(i32, i32)> = got
            .iter()
            .filter_map(|c| match c {
                Cmd::Motion { x, y } => Some((*x, *y)),
                _ => None,
            })
            .collect();
        assert_eq!(motions.last(), Some(&(500, 400)), "{got:?}");
        assert!(motions.windows(2).all(|w| w[0].0 < w[1].0), "{motions:?}");
        let others: Vec<Cmd> = got
            .into_iter()
            .filter(|c| !matches!(c, Cmd::Motion { .. }))
            .collect();
        assert_eq!(
            others,
            vec![
                Cmd::Enter { x: 0, y: 400 },
                Cmd::Button {
                    button: BUTTON_LEFT,
                    down: true
                },
                Cmd::Key {
                    code: 30,
                    down: true
                },
                Cmd::Leave,
                Cmd::Disconnected,
            ]
        );
    }
}
