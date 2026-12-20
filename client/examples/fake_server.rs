//! A scripted stand-in for the server, for trying the client by hand or from
//! a test driver. Accepts one client at a time, prints its `Hello`, learns the
//! motion address from its keepalive, then runs commands read from stdin, one
//! per line, and answers each with `ok` or `error ...` on stdout:
//!
//! ```text
//! enter X Y            Enter at (X, Y)
//! move X Y             one motion datagram
//! glide X0 Y0 X1 Y1 N  N motion datagrams on a line, 1 ms apart
//! key CODE down|up     evdev key code
//! tap CODE...          press and release each key in turn
//! button N down|up     proto::BUTTON_* number
//! wheel DX DY          120 per notch, positive DY = up
//! leave                Leave
//! offer MIME FILE...   ClipOffer with the contents of each FILE as MIME
//! files PATH...        copy the files and folders at each PATH over the file channel
//! sleep MS
//! bye                  Bye (if the client is still there), then wait for the next client
//! ```
//!
//! Messages from the client are printed as `got MSG`; a `ClipOffer` (also one
//! that came in parts) as `got ClipOffer seq N: MIME LEN fnv64 HASH ...`, with
//! the text of a `text/plain` format quoted after its hash. The hash is 64-bit
//! FNV-1a. Pings go to the client every second, as the server sends them; its
//! answers are not printed.
//!
//! The client's file channel is accepted next to the session; files it copies
//! are received into `--incoming DIR` (default: a folder in the temp folder)
//! and printed as `got file NAME SIZE sha256 HEX` per file, NAME relative to
//! the copy, then `got files N` with the number of top-level items.
//!
//! It makes a key of its own as it starts and prints `key FINGERPRINT`; give
//! the client `SECRET-FINGERPRINT` as its pairing string.
//!
//! usage: fake_server [--listen ADDR] [--incoming DIR] --secret SECRET

use std::io::{self, BufRead, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::Duration;

use clip::files::{self, Files};
use proto::{
    Channel, ClipJoiner, Conn, ConnWriter, DEFAULT_PORT, Identity, MotionFilter, MotionSender, Msg,
    PROTOCOL_VERSION,
};

fn usage() -> ExitCode {
    eprintln!("usage: fake_server [--listen ADDR] [--incoming DIR] --secret SECRET");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut listen = format!("127.0.0.1:{DEFAULT_PORT}");
    let mut secret = None;
    let mut incoming = std::env::temp_dir().join(format!("fake-server-{}", std::process::id()));
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match (a.as_str(), args.next()) {
            ("--listen", Some(v)) => listen = v,
            ("--incoming", Some(v)) => incoming = PathBuf::from(v),
            ("--secret", Some(v)) => secret = Some(v),
            _ => return usage(),
        }
    }
    let Some(secret) = secret else {
        return usage();
    };
    let addr: SocketAddr = match listen.parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("fake_server: {listen}: {e}");
            return ExitCode::from(2);
        }
    };
    match serve(addr, &secret, incoming) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fake_server: {e}");
            ExitCode::FAILURE
        }
    }
}

fn say(line: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// SHA-256 of a file, in hex.
fn sha256_hex(path: &Path) -> io::Result<String> {
    let data = std::fs::read(path)?;
    let d = ring::digest::digest(&ring::digest::SHA256, &data);
    Ok(d.as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

/// Prints every file under `path`, named from `base`.
fn print_files(base: &Path, path: &Path) {
    if path.is_dir() {
        let mut children: Vec<PathBuf> = match std::fs::read_dir(path) {
            Ok(d) => d.flatten().map(|e| e.path()).collect(),
            Err(e) => return say(&format!("got error reading {}: {e}", path.display())),
        };
        children.sort();
        for c in children {
            print_files(base, &c);
        }
        return;
    }
    let name = path
        .strip_prefix(base)
        .unwrap_or(path)
        .display()
        .to_string();
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    match sha256_hex(path) {
        Ok(h) => say(&format!("got file {name} {size} sha256 {h}")),
        Err(e) => say(&format!("got error reading {name}: {e}")),
    }
}

/// Accepts on `listener`: control connections come out of the receiver, file
/// channels go to `files`.
fn accept_loop(
    listener: TcpListener,
    secret: String,
    identity: Arc<Identity>,
    files: Arc<Files>,
) -> mpsc::Receiver<(TcpStream, SocketAddr)> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        while let Ok((stream, from)) = listener.accept() {
            match Channel::peek(&stream, Duration::from_secs(10)) {
                Ok(Some(Channel::Files)) => {
                    let r = stream
                        .try_clone()
                        .map_err(proto::ProtoError::from)
                        .and_then(|socket| file_channel(stream, socket, &secret, &identity));
                    match r {
                        Ok((conn, socket)) => match files.attach(conn, socket) {
                            Ok(()) => say(&format!("file channel from {from}")),
                            Err(e) => say(&format!("file channel from {from}: {e}")),
                        },
                        Err(e) => say(&format!("file channel from {from} failed: {e}")),
                    }
                }
                Ok(Some(Channel::Control)) => {
                    if tx.send((stream, from)).is_err() {
                        return;
                    }
                }
                Ok(None) | Err(_) => say(&format!("connection from {from} dropped")),
            }
        }
    });
    rx
}

/// Runs the handshake of a file channel and reads the session it names (one
/// session here, so it is not checked), as the server does. The read timeout
/// `Channel::peek` set is cleared after, or an idle channel would close.
fn file_channel(
    stream: TcpStream,
    socket: TcpStream,
    secret: &str,
    identity: &Identity,
) -> Result<(Conn, TcpStream), proto::ProtoError> {
    let mut conn = Conn::server_for(stream, secret, identity, Channel::Files)?;
    match conn.recv()? {
        Msg::Welcome { .. } => {}
        other => say(&format!("file channel named no session: got {other:?}")),
    }
    conn.set_read_timeout(None)?;
    socket.set_read_timeout(None)?;
    Ok((conn, socket))
}

fn serve(
    addr: SocketAddr,
    secret: &str,
    incoming: PathBuf,
) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(addr)?;
    let udp = UdpSocket::bind(addr)?;
    // Offers and copies of files numbered in the order they are made, as
    // the client takes them (see `Msg::ClipOffer`).
    let seq = Arc::new(AtomicU32::new(0));
    let files = Arc::new(Files::with_changes(
        incoming,
        Box::new(|formats| {
            let paths = files::files_of(&formats).unwrap_or_default();
            for p in &paths {
                print_files(p.parent().unwrap_or(p), p);
            }
            say(&format!("got files {}", paths.len()));
        }),
        seq.clone(),
    ));
    let identity = Arc::new(Identity::generate()?);
    say(&format!("key {}", identity.fingerprint()));
    let accepted = accept_loop(listener, secret.to_owned(), identity.clone(), files.clone());
    say(&format!("listening {addr}"));
    let mut lines = io::stdin().lock().lines();
    loop {
        let (stream, from) = accepted.recv()?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut conn = match Conn::server(stream.try_clone()?, secret, &identity) {
            Ok(c) => c,
            Err(e) => {
                say(&format!("handshake from {from} failed: {e}"));
                continue;
            }
        };
        let hello = conn.recv()?;
        say(&format!("hello {hello:?}"));
        conn.send(&Msg::Welcome {
            version: PROTOCOL_VERSION,
            session_id: 1,
            app: proto::APP_VERSION.into(),
        })?;
        stream.set_read_timeout(None)?;
        let peer = learn_peer(&conn, &udp)?;
        say(&format!("motion peer {peer}"));
        let motion = conn.motion_sender(udp.try_clone()?, peer);
        let (mut reader, writer) = conn.split();
        let writer = Arc::new(Mutex::new(writer));
        let gone = Arc::new(AtomicBool::new(false));
        {
            let (writer, gone) = (writer.clone(), gone.clone());
            thread::spawn(move || {
                let mut joiner = ClipJoiner::new();
                while let Ok(m) = reader.recv() {
                    let m = match m {
                        Msg::ClipPart {
                            seq,
                            offset,
                            total,
                            data,
                        } => {
                            let len = data.len() as u32;
                            let _ = lock(&writer).send(&Msg::ClipAck { len });
                            match joiner.part(seq, offset, total, &data) {
                                Ok(Some(m)) => m,
                                Ok(None) => continue,
                                Err(e) => {
                                    say(&format!("got a bad clipboard part: {e}"));
                                    break;
                                }
                            }
                        }
                        m => m,
                    };
                    match m {
                        Msg::ClipOffer { seq, formats } => {
                            say(&format!("got ClipOffer seq {seq}: {}", describe(&formats)))
                        }
                        Msg::Pong { .. } => {}
                        m => say(&format!("got {m:?}")),
                    }
                }
                gone.store(true, Ordering::Relaxed);
                say("client gone");
            });
        }
        {
            // The client leaves a server that sends nothing for a while.
            let writer = writer.clone();
            thread::spawn(move || {
                let mut t_us = 0;
                while !gone.load(Ordering::Relaxed)
                    && lock(&writer).send(&Msg::Ping { t_us }).is_ok()
                {
                    thread::sleep(Duration::from_secs(1));
                    t_us += 1_000_000;
                }
            });
        }
        let mut s = Script {
            writer,
            motion,
            seq: seq.clone(),
            files: files.clone(),
        };
        loop {
            let Some(line) = lines.next() else {
                return Ok(());
            };
            let line = line?;
            match s.run(line.trim()) {
                Ok(true) => say("ok"),
                Ok(false) => {
                    say("ok");
                    break;
                }
                Err(e) => say(&format!("error {e}")),
            }
        }
    }
}

/// 64-bit FNV-1a, for comparing clipboard data in the log.
fn fnv64(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn describe(formats: &[(String, Vec<u8>)]) -> String {
    let parts: Vec<String> = formats
        .iter()
        .map(|(mime, data)| {
            let mut p = format!("{mime} {} fnv64 {:016x}", data.len(), fnv64(data));
            if mime.starts_with("text/plain") {
                p.push_str(&format!(" {:?}", String::from_utf8_lossy(data)));
            }
            p
        })
        .collect();
    parts.join(", ")
}

/// Waits for the client's first motion keepalive and returns where it came from.
fn learn_peer(conn: &Conn, udp: &UdpSocket) -> io::Result<SocketAddr> {
    let mut filter = MotionFilter::new(conn.udp_rx_key());
    let mut buf = [0u8; 64];
    udp.set_read_timeout(Some(Duration::from_secs(10)))?;
    loop {
        let (n, from) = udp.recv_from(&mut buf)?;
        if filter.open(&buf[..n]).is_ok() {
            udp.set_read_timeout(None)?;
            return Ok(from);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Script {
    writer: Arc<Mutex<ConnWriter>>,
    motion: MotionSender,
    seq: Arc<AtomicU32>,
    files: Arc<Files>,
}

impl Script {
    /// Runs one command; false after `bye`.
    fn run(&mut self, line: &str) -> Result<bool, Box<dyn std::error::Error>> {
        let w: Vec<&str> = line.split_whitespace().collect();
        let int = |i: usize| -> Result<i32, Box<dyn std::error::Error>> {
            Ok(w.get(i).ok_or("missing argument")?.parse()?)
        };
        let down = |i: usize| -> Result<bool, Box<dyn std::error::Error>> {
            match w.get(i).copied() {
                Some("down") => Ok(true),
                Some("up") => Ok(false),
                _ => Err("expected down or up".into()),
            }
        };
        match w.first().copied() {
            None => {}
            Some("enter") => lock(&self.writer).send(&Msg::Enter {
                x: int(1)?,
                y: int(2)?,
            })?,
            Some("move") => {
                self.motion.send(int(1)?, int(2)?)?;
            }
            Some("glide") => {
                let (x0, y0, x1, y1, n) = (int(1)?, int(2)?, int(3)?, int(4)?, int(5)?.max(1));
                for i in 1..=n {
                    let x = x0 + (x1 - x0) * i / n;
                    let y = y0 + (y1 - y0) * i / n;
                    self.motion.send(x, y)?;
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Some("key") => lock(&self.writer).send(&Msg::Key {
                code: int(1)? as u32,
                down: down(2)?,
            })?,
            Some("tap") => {
                for c in &w[1..] {
                    let code: u32 = c.parse()?;
                    lock(&self.writer).send(&Msg::Key { code, down: true })?;
                    thread::sleep(Duration::from_millis(20));
                    lock(&self.writer).send(&Msg::Key { code, down: false })?;
                    thread::sleep(Duration::from_millis(20));
                }
            }
            Some("button") => lock(&self.writer).send(&Msg::Button {
                button: int(1)? as u8,
                down: down(2)?,
            })?,
            Some("wheel") => lock(&self.writer).send(&Msg::Wheel {
                dx: int(1)?,
                dy: int(2)?,
            })?,
            Some("leave") => lock(&self.writer).send(&Msg::Leave)?,
            Some("offer") => {
                let pairs = &w[1..];
                if pairs.is_empty() || pairs.len() % 2 != 0 {
                    return Err("expected MIME FILE pairs".into());
                }
                let mut formats = Vec::new();
                for p in pairs.chunks(2) {
                    formats.push((p[0].to_owned(), std::fs::read(p[1])?));
                }
                lock(&self.writer).send(&Msg::ClipOffer {
                    seq: self.seq.fetch_add(1, Ordering::Relaxed),
                    formats,
                })?;
            }
            Some("files") => {
                if w.len() < 2 {
                    return Err("expected PATH...".into());
                }
                if !self.files.attached() {
                    return Err("no file channel".into());
                }
                self.files.send(w[1..].iter().map(PathBuf::from).collect());
            }
            Some("sleep") => thread::sleep(Duration::from_millis(int(1)? as u64)),
            Some("bye") => {
                let _ = lock(&self.writer).send(&Msg::Bye);
                let _ = lock(&self.writer).shutdown();
                return Ok(false);
            }
            Some(other) => return Err(format!("unknown command {other}").into()),
        }
        Ok(true)
    }
}
