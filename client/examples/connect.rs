//! Runs the client against a server.
//!
//! usage: connect --server HOST:PORT --secret SECRET [--name NAME]
//!
//! It takes the key of the first server that holds SECRET, and only that one
//! for the rest of the run.

use std::net::ToSocketAddrs;
use std::process::ExitCode;

use client::{ClientConfig, run};

fn usage() -> ExitCode {
    eprintln!("usage: connect --server HOST:PORT --secret SECRET [--name NAME]");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut server = None;
    let mut secret = None;
    let mut name = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let slot = match a.as_str() {
            "--server" => &mut server,
            "--secret" => &mut secret,
            "--name" => &mut name,
            _ => return usage(),
        };
        let Some(v) = args.next() else {
            return usage();
        };
        *slot = Some(v);
    }
    let (Some(server), Some(secret)) = (server, secret) else {
        return usage();
    };
    let addr = match server.to_socket_addrs().map(|mut a| a.next()) {
        Ok(Some(a)) => a,
        Ok(None) => {
            eprintln!("connect: {server}: no address");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("connect: {server}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let name = name.unwrap_or_else(|| {
        std::fs::read_to_string("/etc/hostname")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "client".into())
    });
    let known = std::env::temp_dir().join(format!("floe-connect-{}", std::process::id()));
    let r = run(ClientConfig {
        server: addr.into(),
        secret,
        trust: proto::Trust::FirstUse(known.clone()),
        name,
    });
    let _ = std::fs::remove_file(&known);
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("connect: {e}");
            ExitCode::FAILURE
        }
    }
}
