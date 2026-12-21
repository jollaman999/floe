//! Watches the Windows clipboard and prints each change to stderr.
//!
//! `win_clip [--set TEXT] [--secs N]`: with `--set`, first puts TEXT on the
//! clipboard; exits after N seconds (default 30).

#[cfg(windows)]
fn main() {
    use clip::{Clipboard, MIME_TEXT, windows::WinClipboard};
    use std::time::Duration;

    let mut set = None;
    let mut secs = 30u64;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match (a.as_str(), args.next()) {
            ("--set", Some(t)) => set = Some(t),
            ("--secs", Some(n)) => secs = n.parse().expect("--secs takes a number"),
            _ => {
                eprintln!("usage: win_clip [--set TEXT] [--secs N]");
                std::process::exit(2);
            }
        }
    }
    eprintln!("win_clip: pid {}", std::process::id());
    let mut cb = WinClipboard::new().expect("clipboard");
    cb.watch(Box::new(|formats| {
        for (mime, data) in formats {
            if mime == MIME_TEXT {
                let text = String::from_utf8_lossy(&data);
                eprintln!("win_clip: change {mime} {} bytes {text:?}", data.len());
            } else {
                eprintln!("win_clip: change {mime} {} bytes", data.len());
            }
        }
        true
    }));
    if let Some(t) = set {
        match cb.set(vec![(MIME_TEXT.to_owned(), t.into_bytes())]) {
            Ok(()) => eprintln!("win_clip: set ok"),
            Err(e) => eprintln!("win_clip: set failed: {e}"),
        }
    }
    std::thread::sleep(Duration::from_secs(secs));
    drop(cb);
    eprintln!("win_clip: done");
}

#[cfg(not(windows))]
fn main() {
    eprintln!("win_clip runs on Windows only");
}
