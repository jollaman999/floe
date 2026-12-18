//! What a running server or client is doing, for the settings window: the
//! tray's status lines, written to a small file every second.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime};

use proto::status::Status;

/// A status line older than this is from a server or client that is gone.
const STALE: Duration = Duration::from_secs(3);

/// The status file: in the user's runtime folder on Linux, else the temporary
/// folder (per user on Windows and macOS).
fn path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    dir.join("floe-status")
}

/// Where a server or client started again after a settings change writes
/// its output.
pub fn log_path() -> PathBuf {
    #[cfg(windows)]
    let dir = std::env::var_os("LOCALAPPDATA")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("floe");
    #[cfg(not(windows))]
    let dir = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map_or_else(std::env::temp_dir, PathBuf::from)
                .join(".local/state")
        })
        .join("floe");
    dir.join("floe.log")
}

/// Writes the status of `role` every second for as long as the process runs:
/// a quit that only runs the server or client again with new settings must
/// not take the status away. [`clear`] removes it as the process ends.
pub fn publish(role: tray::Role, status: Arc<Status>) {
    let _ = thread::Builder::new().name("live".into()).spawn(move || {
        let path = path();
        loop {
            let view = tray::View::new(role, &status.snapshot());
            let role = match role {
                tray::Role::Server => "server",
                tray::Role::Client => "client",
            };
            let peer = view.peer_line.unwrap_or_default();
            let _ = fs::write(&path, format!("{role}\n{}\n{peer}\n", view.status_line));
            thread::sleep(Duration::from_secs(1));
        }
    });
}

/// Removes the status file, as the process ends.
pub fn clear() {
    let _ = fs::remove_file(path());
}

/// The role (`server` or `client`), state and rate, and the other end of
/// the running one, if one runs.
pub fn read_parts() -> Option<(String, String, Option<String>)> {
    let text = read_raw()?;
    let mut lines = text.lines();
    let role = lines.next()?.to_string();
    let status = lines.next()?.to_string();
    let peer = lines.next().filter(|p| !p.is_empty()).map(str::to_string);
    Some((role, status, peer))
}

fn read_raw() -> Option<String> {
    let path = path();
    let fresh = fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < STALE);
    if !fresh {
        return None;
    }
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
