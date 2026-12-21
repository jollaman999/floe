//! Minimal client for testing the server: sends `Hello`, logs what arrives on the
//! control and motion channels, and disconnects after a while.
//!
//! Usage: fake_client --server HOST:PORT --secret S [--size 1920x1080] [--seconds 10] [--drag FILE]...
//!
//! `--drag FILE` acts out a file drag of FILE (of every FILE given, in
//! order) that leaves through the left side, the one next to a server with
//! this client on its right: the client opens its file channel, reports the
//! drag at its left side (`DragOver`) each time the left button goes down
//! on it, and sends the files as the copy the server asks for with
//! `DragSend`.

use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use proto::{BUTTON_LEFT, Channel, ClipJoiner, Conn, ConnWriter, Msg, PROTOCOL_VERSION};

fn usage() -> ExitCode {
    eprintln!(
        "usage: fake_client --server HOST:PORT --secret S [--size WxH] [--seconds N] [--drag FILE]..."
    );
    ExitCode::from(2)
}

fn log(start: Instant, line: &str) {
    let t = start.elapsed();
    eprintln!("[{:>4}.{:03}] {line}", t.as_secs(), t.subsec_millis());
}

fn main() -> ExitCode {
    let mut server: Option<SocketAddr> = None;
    let mut secret = None;
    let (mut w, mut h) = (1920u32, 1080u32);
    let mut seconds = 10u64;
    let mut drag = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let Some(value) = args.next() else {
            return usage();
        };
        match arg.as_str() {
            "--server" => server = value.to_socket_addrs().ok().and_then(|mut a| a.next()),
            "--secret" => secret = Some(value),
            "--size" => {
                let Some((a, b)) = value.split_once('x') else {
                    return usage();
                };
                match (a.parse(), b.parse()) {
                    (Ok(a), Ok(b)) => (w, h) = (a, b),
                    _ => return usage(),
                }
            }
            "--seconds" => match value.parse() {
                Ok(s) => seconds = s,
                Err(_) => return usage(),
            },
            "--drag" => drag.push(PathBuf::from(value)),
            _ => return usage(),
        }
    }
    let (Some(server), Some(secret)) = (server, secret) else {
        return usage();
    };
    match run(server, &secret, w, h, seconds, drag) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fake_client: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(
    server: SocketAddr,
    secret: &str,
    w: u32,
    h: u32,
    seconds: u64,
    drag: Vec<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    let start = Instant::now();
    let stream = TcpStream::connect(server)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let control = stream.try_clone()?;
    let mut conn = Conn::client(stream, secret, None)?;
    conn.send(&Msg::Hello {
        version: PROTOCOL_VERSION,
        screen_w: w,
        screen_h: h,
        name: "fake-client".into(),
        scale_pct: 100,
        monitors: vec![proto::Monitor { x: 0, y: 0, w, h }],
        app: proto::APP_VERSION.into(),
        helper: false,
    })?;
    let welcome = conn.recv()?;
    log(start, &format!("got {welcome:?}"));
    let files = match (drag.is_empty(), &welcome) {
        (false, Msg::Welcome { session_id, .. }) => {
            Some(open_files(server, secret, *session_id, start)?)
        }
        (false, _) => return Err("no Welcome, no file channel for --drag".into()),
        (true, _) => None,
    };
    control.set_read_timeout(None)?;

    let udp = UdpSocket::bind(SocketAddr::new(
        if server.is_ipv4() {
            [0, 0, 0, 0].into()
        } else {
            std::net::Ipv6Addr::UNSPECIFIED.into()
        },
        0,
    ))?;
    udp.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut punch = conn.motion_sender(udp.try_clone()?, server);
    let mut receiver = conn.motion_receiver(udp);
    let done = Arc::new(AtomicBool::new(false));

    let motion_thread = {
        let done = done.clone();
        thread::spawn(move || {
            let mut total = 0u64;
            let mut in_second = 0u64;
            let mut last = None;
            let mut tick = Instant::now();
            while !done.load(Ordering::Acquire) {
                if let Ok((m, _)) = receiver.recv() {
                    if total == 0 {
                        log(start, &format!("first motion ({}, {})", m.x, m.y));
                    }
                    total += 1;
                    in_second += 1;
                    last = Some((m.x, m.y));
                }
                if tick.elapsed() >= Duration::from_secs(1) {
                    if in_second > 0 {
                        log(start, &format!("motion {in_second}/s, last {last:?}"));
                    }
                    in_second = 0;
                    tick = Instant::now();
                }
            }
            (total, last)
        })
    };

    let (mut reader, writer) = conn.split();
    let writer = Arc::new(Mutex::new(writer));
    let control_thread = {
        let writer = writer.clone();
        thread::spawn(move || {
            let mut joiner = ClipJoiner::new();
            loop {
                match reader.recv() {
                    Ok(Msg::Ping { t_us }) => {
                        let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
                        if w.send(&Msg::Pong { t_us }).is_err() {
                            break;
                        }
                    }
                    Ok(Msg::ClipPart {
                        seq,
                        offset,
                        total,
                        data,
                    }) => {
                        let len = data.len() as u32;
                        let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
                        if w.send(&Msg::ClipAck { len }).is_err() {
                            break;
                        }
                        match joiner.part(seq, offset, total, &data) {
                            Ok(Some(Msg::ClipOffer { seq, formats })) => {
                                let sizes: Vec<usize> =
                                    formats.iter().map(|(_, d)| d.len()).collect();
                                log(
                                    start,
                                    &format!("control ClipOffer {seq} in parts, {sizes:?} B"),
                                );
                            }
                            Ok(_) => {}
                            Err(e) => {
                                log(start, &format!("bad clipboard part: {e}"));
                                break;
                            }
                        }
                    }
                    Ok(Msg::Button {
                        button: BUTTON_LEFT,
                        down: true,
                    }) if !drag.is_empty() => {
                        log(start, "control left button down: reporting the drag");
                        let names = drag
                            .iter()
                            .filter_map(|p| p.file_name())
                            .map(|n| n.to_string_lossy().into_owned())
                            .collect();
                        let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
                        if w.send(&Msg::DragOver { side: 0, names }).is_err() {
                            break;
                        }
                    }
                    Ok(Msg::DragSend { transfer_id }) => {
                        log(start, &format!("control DragSend {transfer_id:016x}"));
                        if let Some(files) = &files {
                            send_drag(transfer_id, drag.clone(), files.clone(), start);
                        }
                    }
                    Ok(m) => log(start, &format!("control {m:?}")),
                    Err(e) => {
                        log(start, &format!("control channel closed: {e}"));
                        break;
                    }
                }
            }
        })
    };

    let deadline = start + Duration::from_secs(seconds);
    while Instant::now() < deadline && !control_thread.is_finished() {
        punch.send(0, 0)?;
        thread::sleep(Duration::from_millis(500));
    }
    let _ = writer.lock().unwrap_or_else(|e| e.into_inner()).shutdown();
    let _ = control_thread.join();
    done.store(true, Ordering::Release);
    let (total, last) = motion_thread.join().map_err(|_| "motion thread panicked")?;
    log(
        start,
        &format!("disconnecting: {total} motions received, last {last:?}"),
    );
    Ok(())
}

/// Opens the file channel of session `session`; what comes on it is logged
/// and dropped.
fn open_files(
    server: SocketAddr,
    secret: &str,
    session: u64,
    start: Instant,
) -> Result<Arc<Mutex<ConnWriter>>, Box<dyn std::error::Error>> {
    let mut conn = Conn::client_for(TcpStream::connect(server)?, secret, None, Channel::Files)?;
    conn.send(&Msg::Welcome {
        version: PROTOCOL_VERSION,
        session_id: session,
        app: proto::APP_VERSION.into(),
    })?;
    log(start, &format!("file channel open for session {session}"));
    let (mut reader, writer) = conn.split();
    thread::spawn(move || {
        loop {
            match reader.recv() {
                Ok(m) => {
                    let text: String = format!("{m:?}").chars().take(160).collect();
                    log(start, &format!("files {text}"));
                }
                Err(e) => {
                    log(start, &format!("file channel closed: {e}"));
                    break;
                }
            }
        }
    });
    Ok(Arc::new(Mutex::new(writer)))
}

/// Sends `paths` as copy `id` on the file channel, on a thread of its own.
fn send_drag(id: u64, paths: Vec<PathBuf>, files: Arc<Mutex<ConnWriter>>, start: Instant) {
    thread::spawn(move || {
        let entries = match clip::files::list::expand(&paths) {
            Ok(e) => e,
            Err(e) => {
                log(start, &format!("copy {id:016x}: listing: {e}"));
                return;
            }
        };
        let mut out = |m: &Msg| {
            files
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .send(m)
                .map_err(|e| e.to_string())
        };
        match clip::files::send(id, true, &entries, &mut out, &|| false, &mut |_| {}) {
            Ok(end) => log(start, &format!("copy {id:016x} sent: {end:?}")),
            Err(e) => log(start, &format!("copy {id:016x} not sent: {e:?}")),
        }
    });
}
