//! Runs the client against a server.
//!
//! usage: connect --server HOST:PORT --secret SECRET [--name NAME]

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
    match run(ClientConfig {
        server: addr,
        secret,
        name,
    }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("connect: {e}");
            ExitCode::FAILURE
        }
    }
}
