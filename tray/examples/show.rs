//! Shows the tray with a made-up status (connected, the cursor moving about
//! 1000 times a second), for looking at it on a desktop or checking it on a
//! test bus (`tests/sni/run.sh`). Ends on Quit or after SECONDS. On macOS
//! the main thread runs the AppKit event loop the menu bar item needs.
//!
//! Usage: show server|client [SECONDS]

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use proto::status::Status;
use tray::Role;

fn main() -> std::process::ExitCode {
    let mut args = std::env::args().skip(1);
    let role = match args.next().as_deref() {
        Some("server") => Role::Server,
        Some("client") => Role::Client,
        _ => {
            eprintln!("usage: show server|client [SECONDS]");
            return std::process::ExitCode::from(2);
        }
    };
    let seconds: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(30);
    let status = Arc::new(Status::new());
    status.set_connected(match role {
        Role::Server => "desk (10.0.0.2)",
        Role::Client => "10.0.0.1:24900",
    });
    {
        let status = status.clone();
        thread::spawn(move || {
            while !status.quit_requested() {
                status.count_motion();
                thread::sleep(Duration::from_millis(1));
            }
        });
    }
    let tray = match tray::spawn(role, status.clone(), Arc::default()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("no tray: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    println!("tray shown");
    let until = Instant::now() + Duration::from_secs(seconds);
    while !status.quit_requested() && Instant::now() < until {
        #[cfg(target_os = "macos")]
        tray::menu_bar::pump(Duration::from_millis(50));
        #[cfg(not(target_os = "macos"))]
        thread::sleep(Duration::from_millis(50));
    }
    let quit = status.quit_requested();
    drop(tray);
    println!("{}", if quit { "quit requested" } else { "timed out" });
    std::process::ExitCode::SUCCESS
}
