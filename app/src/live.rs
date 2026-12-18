//! What a running server or client is doing, for the settings window: the
//! tray's status lines, written to a small file every second.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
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

/// How often the status file is written.
const EVERY: Duration = Duration::from_secs(1);
/// How often the writing thread looks whether it is to stop.
const STOP_POLL: Duration = Duration::from_millis(50);
/// Longest wait in [`Publisher::stop`] for the writing thread.
const STOP_WAIT: Duration = Duration::from_secs(1);

/// The thread that writes the status file; [`Publisher::stop`] ends it.
pub struct Publisher {
    stop: Arc<AtomicBool>,
    /// Disconnected once the thread is done writing.
    done: Option<mpsc::Receiver<()>>,
}

impl Publisher {
    /// Ends the writing thread, waiting a moment at most: after this no
    /// write comes, so [`clear`] can remove the file for good.
    pub fn stop(self) {
        self.stop.store(true, Ordering::Release);
        if let Some(done) = self.done {
            let _ = done.recv_timeout(STOP_WAIT);
        }
    }
}

/// Writes the status of `role` every second until [`Publisher::stop`]: a
/// quit that only runs the server or client again with new settings must
/// not take the status away. [`clear`] removes it as the process ends.
pub fn publish(role: tray::Role, status: Arc<Status>) -> Publisher {
    publish_to(path(), role, status)
}

fn publish_to(path: PathBuf, role: tray::Role, status: Arc<Status>) -> Publisher {
    let stop = Arc::new(AtomicBool::new(false));
    let (done_tx, done) = mpsc::channel::<()>();
    let started = {
        let stop = stop.clone();
        thread::Builder::new().name("live".into()).spawn(move || {
            // Dropped as the thread ends, which `Publisher::stop` waits for.
            let _done = done_tx;
            while !stop.load(Ordering::Acquire) {
                let view = tray::View::new(role, &status.snapshot());
                let role = match role {
                    tray::Role::Server => "server",
                    tray::Role::Client => "client",
                };
                let peer = view.peer_line.unwrap_or_default();
                let _ = fs::write(&path, format!("{role}\n{}\n{peer}\n", view.status_line));
                let mut waited = Duration::ZERO;
                while waited < EVERY && !stop.load(Ordering::Acquire) {
                    thread::sleep(STOP_POLL);
                    waited += STOP_POLL;
                }
            }
        })
    };
    Publisher {
        stop,
        done: started.is_ok().then_some(done),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_write_comes_after_stop() {
        let dir = std::env::temp_dir().join(format!("floe-live-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("floe-status");
        let p = publish_to(path.clone(), tray::Role::Server, Arc::new(Status::new()));
        let mut tries = 0;
        while !path.exists() && tries < 100 {
            thread::sleep(Duration::from_millis(10));
            tries += 1;
        }
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("server\n"), "{text:?}");
        let at = std::time::Instant::now();
        p.stop();
        assert!(at.elapsed() < STOP_WAIT, "{:?}", at.elapsed());
        fs::remove_file(&path).unwrap();
        // Longer than the thread waits between writes.
        thread::sleep(EVERY + Duration::from_millis(300));
        let back = path.exists();
        fs::remove_dir(&dir).unwrap();
        assert!(!back, "the status file was written again after stop");
    }
}
