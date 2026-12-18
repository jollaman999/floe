//! Runs the server for testing.
//!
//! Usage: serve --secret S --side right [--listen 0.0.0.0:24900]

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
    match server::run(ServerConfig {
        listen,
        secret,
        clients: vec![Placement::unnamed(client_side)],
    }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("server: {e}");
            ExitCode::FAILURE
        }
    }
}
