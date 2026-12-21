//! Watches the Windows clipboard for copied files (`CF_HDROP`) and prints
//! them, or puts files on it.
//!
//! `win_files [--secs N]`: prints the paths of each copy of files for N
//! seconds (default 30).
//! `win_files --set PATH...`: puts PATHs on the clipboard as copied files
//! (`CF_HDROP` with `Preferred DropEffect` copy) and exits.

#[cfg(windows)]
fn main() {
    use clip::files::{self, MIME_FILES};
    use clip::{Clipboard, windows::WinClipboard};
    use std::path::PathBuf;
    use std::time::Duration;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cb = WinClipboard::new().expect("clipboard");
    match args.first().map(String::as_str) {
        Some("--set") if args.len() > 1 => {
            let paths: Vec<PathBuf> = args[1..].iter().map(PathBuf::from).collect();
            match cb.set(vec![(MIME_FILES.to_owned(), files::uri_list(&paths))]) {
                Ok(()) => eprintln!("win_files: set {} path(s)", paths.len()),
                Err(e) => {
                    eprintln!("win_files: set failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        None | Some("--secs") => {
            let secs: u64 = args.get(1).map_or(30, |n| n.parse().expect("--secs N"));
            eprintln!("win_files: watching for {secs} s");
            cb.watch(Box::new(|formats| {
                match files::files_of(&formats) {
                    Some(paths) => {
                        for p in paths {
                            eprintln!("win_files: copied {}", p.display());
                        }
                    }
                    None => {
                        let mimes: Vec<&str> = formats.iter().map(|(m, _)| m.as_str()).collect();
                        eprintln!("win_files: change without files: {mimes:?}");
                    }
                }
                true
            }));
            std::thread::sleep(Duration::from_secs(secs));
        }
        _ => {
            eprintln!("usage: win_files [--secs N] | win_files --set PATH...");
            std::process::exit(2);
        }
    }
    drop(cb);
    eprintln!("win_files: done");
}

#[cfg(not(windows))]
fn main() {
    eprintln!("win_files runs on Windows only");
}
