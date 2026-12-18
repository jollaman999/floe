//! The `floe` command: run the server (the computer with the mouse), the
//! client (the computer the cursor crosses over to), or make a pairing
//! secret for the two.

use std::net::{SocketAddr, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use proto::status::Status;

const USAGE: &str = "usage:
  floe pair
      print a new pairing secret; give the same one to the server and the client
  floe server --secret SECRET --side left|right|top|bottom [--listen ADDR:PORT]
      share this computer's mouse and keyboard; --side says where the client's
      screen is (default listen 0.0.0.0:24900)
  floe client --server HOST[:PORT] --secret SECRET [--name NAME]
      take the mouse and keyboard of the server at HOST (default port 24900)
  floe --version
  --verbose (or FLOE_LOG=debug) also logs the motion rate every second";

/// Letters a pairing secret is written in: no 0/o, 1/l/i, so it reads back.
const ALPHABET: &[u8; 32] = b"abcdefghjkmnpqrstuvwxyz23456789-";

/// How long Quit in the tray waits for the server or client to let go of
/// the input before the process ends anyway.
const QUIT_WAIT: Duration = Duration::from_secs(3);

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--verbose") {
        args.retain(|a| a != "--verbose");
        proto::status::set_verbose(true);
    }
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!("floe {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("pair") => match new_secret() {
            Ok(s) => {
                println!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => fail(&e),
        },
        Some("server") => run_server(&args[1..]),
        Some("client") => run_client(&args[1..]),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn fail(msg: &str) -> ExitCode {
    eprintln!("floe: {msg}");
    ExitCode::FAILURE
}

/// A random secret of about 148 bits: 30 letters from `ALPHABET` (the last one,
/// `-`, is never drawn), in groups of five for reading aloud.
fn new_secret() -> Result<String, String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 30];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "no random numbers from the system".to_string())?;
    let letters: Vec<char> = bytes
        .iter()
        .map(|b| ALPHABET[(*b % 31) as usize] as char)
        .collect();
    Ok(letters
        .chunks(5)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-"))
}

/// `--key value` pairs; an unknown key or a key without a value is an error.
fn options<'a>(args: &'a [String], known: &[&str]) -> Result<Vec<(&'a str, &'a str)>, String> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(key) = it.next() {
        if !known.contains(&key.as_str()) {
            return Err(format!("unknown option {key}\n{USAGE}"));
        }
        let value = it.next().ok_or_else(|| format!("{key} needs a value"))?;
        out.push((key.as_str(), value.as_str()));
    }
    Ok(out)
}

fn get<'a>(opts: &[(&str, &'a str)], key: &str) -> Option<&'a str> {
    opts.iter().rev().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

fn secret(opts: &[(&str, &str)]) -> Result<String, String> {
    let s = get(opts, "--secret").ok_or("--secret is required (make one with `floe pair`)")?;
    if s.chars().filter(char::is_ascii_alphanumeric).count() < 20 {
        return Err("the secret is too short: use one made by `floe pair`".into());
    }
    Ok(s.to_string())
}

fn run_server(args: &[String]) -> ExitCode {
    let cfg = (|| -> Result<server::ServerConfig, String> {
        let opts = options(args, &["--secret", "--side", "--listen"])?;
        let listen: SocketAddr = get(&opts, "--listen")
            .unwrap_or("0.0.0.0:24900")
            .parse()
            .map_err(|e| format!("--listen: {e}"))?;
        let client_side = get(&opts, "--side")
            .ok_or("--side is required")?
            .parse()
            .map_err(|e| format!("--side: {e}"))?;
        Ok(server::ServerConfig {
            listen,
            secret: secret(&opts)?,
            client_side,
        })
    })();
    match cfg {
        Ok(cfg) => with_tray(tray::Role::Server, move |s| server::run_with(cfg, s)),
        Err(e) => fail(&e),
    }
}

fn run_client(args: &[String]) -> ExitCode {
    let cfg = (|| -> Result<client::ClientConfig, String> {
        let opts = options(args, &["--server", "--secret", "--name"])?;
        let host = get(&opts, "--server").ok_or("--server is required")?;
        let with_port = if host
            .rsplit_once(':')
            .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
        {
            host.to_string()
        } else {
            format!("{host}:{}", proto::DEFAULT_PORT)
        };
        let server = with_port
            .to_socket_addrs()
            .map_err(|e| format!("--server {host}: {e}"))?
            .next()
            .ok_or_else(|| format!("--server {host}: no address"))?;
        let name = get(&opts, "--name")
            .map(str::to_string)
            .or_else(|| std::env::var("HOSTNAME").ok())
            .unwrap_or_else(|| "floe-client".into());
        Ok(client::ClientConfig {
            server,
            secret: secret(&opts)?,
            name,
        })
    })();
    match cfg {
        Ok(cfg) => with_tray(tray::Role::Client, move |s| client::run_with(cfg, s)),
        Err(e) => fail(&e),
    }
}

/// Runs `run` on a thread of its own, with a tray icon showing the status it
/// keeps. Quit in the tray asks it to return; after `QUIT_WAIT` (stuck on a
/// connect, or on the desktop's permission dialog) the process ends anyway.
fn with_tray<E: std::fmt::Display>(
    role: tray::Role,
    run: impl FnOnce(Arc<Status>) -> Result<(), E> + Send + 'static,
) -> ExitCode {
    let status = Arc::new(Status::new());
    let (done_tx, done) = mpsc::channel();
    let worker = {
        let status = status.clone();
        thread::Builder::new().name("floe".into()).spawn(move || {
            let _ = done_tx.send(run(status).map_err(|e| e.to_string()));
        })
    };
    if let Err(e) = worker {
        return fail(&e.to_string());
    }
    let tray = tray::spawn(role, status.clone())
        .map_err(|e| eprintln!("floe: no tray icon: {e}"))
        .ok();
    let mut quit_at: Option<Instant> = None;
    let result = loop {
        match done.recv_timeout(Duration::from_millis(100)) {
            Ok(r) => break r,
            Err(RecvTimeoutError::Disconnected) => break Err("stopped unexpectedly".into()),
            Err(RecvTimeoutError::Timeout) if status.quit_requested() => {
                if quit_at.get_or_insert_with(Instant::now).elapsed() > QUIT_WAIT {
                    eprintln!("floe: did not stop within {QUIT_WAIT:?}, quitting anyway");
                    break Ok(());
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    };
    drop(tray);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_long_random_and_readable() {
        let a = new_secret().unwrap();
        let b = new_secret().unwrap();
        assert_ne!(a, b);
        let letters: String = a.chars().filter(|c| *c != '-').collect();
        assert_eq!(letters.len(), 30);
        assert!(letters.bytes().all(|c| ALPHABET[..31].contains(&c)), "{a}");
        assert_eq!(a.split('-').count(), 6);
    }

    #[test]
    fn options_are_checked() {
        let args: Vec<String> = ["--side", "right", "--secret", "x"]
            .map(String::from)
            .to_vec();
        let opts = options(&args, &["--side", "--secret"]).unwrap();
        assert_eq!(get(&opts, "--side"), Some("right"));
        assert!(options(&args, &["--side"]).is_err());
        let dangling: Vec<String> = vec!["--side".into()];
        assert!(options(&dangling, &["--side"]).is_err());
        assert!(secret(&[("--secret", "short")]).is_err());
    }
}
