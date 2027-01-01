//! Runs the server for testing.
//!
//! Usage: serve --secret S --side right [--listen 0.0.0.0:24900]
//!
//! It makes a key of its own as it starts and prints its fingerprint; a
//! client given `S-FINGERPRINT` takes only this server.

use std::net::SocketAddr;
use std::process::ExitCode;

use server::{Placement, ServerConfig, Side};

fn usage() -> ExitCode {
    eprintln!("usage: serve --secret S --side left|right|top|bottom [--listen ADDR:PORT]");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut secret = None;
    let mut side = None;
    let mut listen = SocketAddr::from(([0, 0, 0, 0], proto::DEFAULT_PORT));
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let Some(value) = args.next() else {
            return usage();
        };
        match arg.as_str() {
            "--secret" => secret = Some(value),
            "--side" => match value.parse::<Side>() {
                Ok(s) => side = Some(s),
                Err(e) => {
                    eprintln!("{e}");
                    return usage();
                }
            },
            "--listen" => match value.parse() {
                Ok(a) => listen = a,
                Err(e) => {
                    eprintln!("bad --listen {value:?}: {e}");
                    return usage();
                }
            },
            _ => return usage(),
        }
    }
    let (Some(secret), Some(client_side)) = (secret, side) else {
        return usage();
    };
    let identity = match proto::Identity::generate() {
        Ok(id) => std::sync::Arc::new(id),
        Err(e) => {
            eprintln!("server: {e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("server key {}", identity.fingerprint());
    match server::run(ServerConfig {
        listen,
        secret,
        identity,
        clients: vec![Placement::unnamed(client_side)],
        helpers: None,
    }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("server: {e}");
            ExitCode::FAILURE
        }
    }
}
