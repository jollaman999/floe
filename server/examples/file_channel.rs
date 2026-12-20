//! Opens the file channel of a session for testing the server without a
//! person, next to `fake_client`: a server sends the files of a file drag
//! only to a client with one, and lets the cursor carry the drag over only
//! then. Logs what arrives and drops it.
//!
//! Usage: file_channel --server HOST:PORT --secret S --session ID

use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::ExitCode;
use std::time::Instant;

use proto::{Channel, Conn, Msg, PROTOCOL_VERSION};

fn usage() -> ExitCode {
    eprintln!("usage: file_channel --server HOST:PORT --secret S --session ID");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut server: Option<SocketAddr> = None;
    let mut secret = None;
    let mut session = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let Some(value) = args.next() else {
            return usage();
        };
        match arg.as_str() {
            "--server" => server = value.to_socket_addrs().ok().and_then(|mut a| a.next()),
            "--secret" => secret = Some(value),
            "--session" => match value.parse::<u64>() {
                Ok(s) => session = Some(s),
                Err(_) => return usage(),
            },
            _ => return usage(),
        }
    }
    let (Some(server), Some(secret), Some(session)) = (server, secret, session) else {
        return usage();
    };
    match run(server, &secret, session) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("file_channel: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Runs until the server closes the channel.
fn run(server: SocketAddr, secret: &str, session: u64) -> Result<(), Box<dyn std::error::Error>> {
    let start = Instant::now();
    let stream = TcpStream::connect(server)?;
    let mut conn = Conn::client_for(stream, secret, None, Channel::Files)?;
    conn.send(&Msg::Welcome {
        version: PROTOCOL_VERSION,
        session_id: session,
        app: proto::APP_VERSION.into(),
    })?;
    eprintln!("file channel open for session {session}");
    loop {
        match conn.recv() {
            Ok(m) => {
                let t = start.elapsed();
                let text = format!("{m:?}");
                let short: String = text.chars().take(160).collect();
                eprintln!("[{:>4}.{:03}] {short}", t.as_secs(), t.subsec_millis());
            }
            Err(e) => {
                eprintln!("file channel closed: {e}");
                return Ok(());
            }
        }
    }
}
