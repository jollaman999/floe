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
//! sleep MS
//! bye                  Bye (if the client is still there), then wait for the next client
//! ```
//!
//! Messages from the client are printed as `got MSG`; a `ClipOffer` as
//! `got ClipOffer seq N: MIME LEN fnv64 HASH ...`, with the text of a
//! `text/plain` format quoted after its hash. The hash is 64-bit FNV-1a.
//!
//! usage: fake_server [--listen ADDR] --secret SECRET

use std::io::{self, BufRead, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use proto::{Conn, ConnWriter, DEFAULT_PORT, MotionFilter, MotionSender, Msg, PROTOCOL_VERSION};

fn usage() -> ExitCode {
    eprintln!("usage: fake_server [--listen ADDR] --secret SECRET");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut listen = format!("127.0.0.1:{DEFAULT_PORT}");
    let mut secret = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match (a.as_str(), args.next()) {
            ("--listen", Some(v)) => listen = v,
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
    match serve(addr, &secret) {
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

fn serve(addr: SocketAddr, secret: &str) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(addr)?;
    let udp = UdpSocket::bind(addr)?;
    say(&format!("listening {addr}"));
    let mut lines = io::stdin().lock().lines();
    loop {
        let (stream, from) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut conn = match Conn::server(stream.try_clone()?, secret) {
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
        })?;
        stream.set_read_timeout(None)?;
        let peer = learn_peer(&conn, &udp)?;
        say(&format!("motion peer {peer}"));
        let motion = conn.motion_sender(udp.try_clone()?, peer);
        let (mut reader, writer) = conn.split();
        thread::spawn(move || {
            while let Ok(m) = reader.recv() {
                match m {
                    Msg::ClipOffer { seq, formats } => {
                        say(&format!("got ClipOffer seq {seq}: {}", describe(&formats)))
                    }
                    m => say(&format!("got {m:?}")),
                }
            }
            say("client gone");
        });
        let mut s = Script {
            writer,
            motion,
            seq: 0,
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

struct Script {
    writer: ConnWriter,
    motion: MotionSender,
    seq: u32,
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
            Some("enter") => self.writer.send(&Msg::Enter {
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
            Some("key") => self.writer.send(&Msg::Key {
                code: int(1)? as u32,
                down: down(2)?,
            })?,
            Some("tap") => {
                for c in &w[1..] {
                    let code: u32 = c.parse()?;
                    self.writer.send(&Msg::Key { code, down: true })?;
                    thread::sleep(Duration::from_millis(20));
                    self.writer.send(&Msg::Key { code, down: false })?;
                    thread::sleep(Duration::from_millis(20));
                }
            }
            Some("button") => self.writer.send(&Msg::Button {
                button: int(1)? as u8,
                down: down(2)?,
            })?,
            Some("wheel") => self.writer.send(&Msg::Wheel {
                dx: int(1)?,
                dy: int(2)?,
            })?,
            Some("leave") => self.writer.send(&Msg::Leave)?,
            Some("offer") => {
                let pairs = &w[1..];
                if pairs.is_empty() || pairs.len() % 2 != 0 {
                    return Err("expected MIME FILE pairs".into());
                }
                let mut formats = Vec::new();
                for p in pairs.chunks(2) {
                    formats.push((p[0].to_owned(), std::fs::read(p[1])?));
                }
                self.seq = self.seq.wrapping_add(1);
                self.writer.send(&Msg::ClipOffer {
                    seq: self.seq,
                    formats,
                })?;
            }
            Some("sleep") => thread::sleep(Duration::from_millis(int(1)? as u64)),
            Some("bye") => {
                let _ = self.writer.send(&Msg::Bye);
                let _ = self.writer.shutdown();
                return Ok(false);
            }
            Some(other) => return Err(format!("unknown command {other}").into()),
        }
        Ok(true)
    }
}
