//! Keeps the log file in bounds while the program runs: past [`LIMIT`] it
//! becomes `floe.log.old` (the one before goes) and the output goes on in a
//! new `floe.log`. Windows and macOS, where the output goes to the file
//! (`log_to_file_without_console`, the launch agent).
//!
//! The standard output and error are pointed at the new file: Rust's
//! `eprintln!` looks up the standard handle (Windows) or writes to fd 2
//! (macOS) on every write, so every line after that goes there.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

/// Past this many bytes the log file is turned.
#[cfg(any(windows, target_os = "macos"))]
const LIMIT: u64 = 10 * 1024 * 1024;
/// How often the log file's size is looked at.
#[cfg(any(windows, target_os = "macos"))]
const CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// Where the output goes: the log file this process writes to.
trait Output {
    /// How long the file written to is now.
    fn len(&self) -> io::Result<u64>;
    /// Sends the output to `f` from now on.
    fn point_to(&mut self, f: File) -> io::Result<()>;
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Keep,
    /// Past the limit: to `floe.log.old`, and on in a new `floe.log`.
    Turn,
    /// Turned already by another process writing to it (the one started
    /// again after a settings change, say): on in the new `floe.log`.
    Follow,
}

/// What to do with the log written to, `mine` bytes long, while the file
/// at the log's path is `at_path` bytes long (`None`: not there). A file
/// there shorter than ours is a new one another process turned to.
fn step(mine: u64, at_path: Option<u64>, limit: u64) -> Step {
    if mine <= limit {
        return Step::Keep;
    }
    match at_path {
        Some(n) if n >= mine => Step::Turn,
        _ => Step::Follow,
    }
}

fn old_path(path: &Path) -> PathBuf {
    path.with_file_name("floe.log.old")
}

/// One look at the log at `path`: `true` when it was turned.
fn check(out: &mut impl Output, path: &Path, limit: u64) -> io::Result<bool> {
    let mine = out.len()?;
    let at_path = fs::metadata(path).ok().map(|m| m.len());
    let step = step(mine, at_path, limit);
    if step == Step::Keep {
        return Ok(false);
    }
    if step == Step::Turn {
        fs::rename(path, old_path(path))?;
    }
    let new = File::options().create(true).append(true).open(path)?;
    out.point_to(new)?;
    Ok(step == Step::Turn)
}

/// The standard handles of a Windows process, set to the log file.
#[cfg(windows)]
struct Handles {
    now: File,
    /// The file turned from, kept open a while: a write may have taken its
    /// handle just before.
    before: Option<File>,
}

#[cfg(windows)]
impl Handles {
    fn set_std(f: &File) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Console::{
            STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        };
        let h = f.as_raw_handle();
        // SAFETY: plain calls; `f` is kept open while it is set.
        unsafe {
            SetStdHandle(STD_ERROR_HANDLE, h);
            SetStdHandle(STD_OUTPUT_HANDLE, h);
        }
    }
}

#[cfg(windows)]
impl Output for Handles {
    fn len(&self) -> io::Result<u64> {
        Ok(self.now.metadata()?.len())
    }

    fn point_to(&mut self, f: File) -> io::Result<()> {
        Self::set_std(&f);
        self.before = Some(std::mem::replace(&mut self.now, f));
        Ok(())
    }
}

/// File descriptors of a Unix process (1 and 2) on the log file.
#[cfg(any(target_os = "macos", all(unix, test)))]
struct Fds(Vec<std::os::fd::RawFd>);

#[cfg(any(target_os = "macos", all(unix, test)))]
fn fd_metadata(fd: std::os::fd::RawFd) -> io::Result<fs::Metadata> {
    // SAFETY: `fd` is open: one of the process's standard descriptors, or a
    // test's own file.
    let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    File::from(fd.try_clone_to_owned()?).metadata()
}

#[cfg(any(target_os = "macos", all(unix, test)))]
impl Output for Fds {
    fn len(&self) -> io::Result<u64> {
        let first = self.0.first().ok_or(io::ErrorKind::NotFound)?;
        Ok(fd_metadata(*first)?.len())
    }

    fn point_to(&mut self, f: File) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        unsafe extern "C" {
            fn dup2(old: i32, new: i32) -> i32;
        }
        for &fd in &self.0 {
            // SAFETY: both descriptors are open; dup2 swaps `fd` in one step.
            if unsafe { dup2(f.as_raw_fd(), fd) } == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
type Std = Handles;
#[cfg(target_os = "macos")]
type Std = Fds;

#[cfg(any(windows, target_os = "macos"))]
static OUT: std::sync::Mutex<Option<Std>> = std::sync::Mutex::new(None);

/// Sends the output to `f`, the log file, and keeps it in bounds.
#[cfg(windows)]
pub fn write_to(f: File) {
    Handles::set_std(&f);
    *OUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Handles {
        now: f,
        before: None,
    });
    watch();
}

/// Keeps the log file in bounds when the output goes there (the launch
/// agent sends it there), not to a terminal.
#[cfg(target_os = "macos")]
pub fn follow_std() {
    use std::os::unix::fs::MetadataExt;
    let Ok(log) = fs::metadata(crate::live::log_path()) else {
        return;
    };
    let fds: Vec<_> = [1, 2]
        .into_iter()
        .filter(|&fd| fd_metadata(fd).is_ok_and(|m| m.dev() == log.dev() && m.ino() == log.ino()))
        .collect();
    if fds.is_empty() {
        return;
    }
    *OUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Fds(fds));
    watch();
}

#[cfg(any(windows, target_os = "macos"))]
fn watch() {
    let path = crate::live::log_path();
    let _ = std::thread::Builder::new()
        .name("log".into())
        .spawn(move || {
            let mut told = false;
            loop {
                std::thread::sleep(CHECK_EVERY);
                let mut out = OUT.lock().unwrap_or_else(|e| e.into_inner());
                let Some(out) = out.as_mut() else {
                    return;
                };
                #[cfg(windows)]
                {
                    out.before = None;
                }
                match check(out, &path, LIMIT) {
                    Ok(turned) => {
                        told = false;
                        if turned {
                            eprintln!(
                                "floe: the log passed {} MiB; the lines before are in {}",
                                LIMIT >> 20,
                                old_path(&path).display()
                            );
                        }
                    }
                    Err(e) if !told => {
                        told = true;
                        eprintln!("floe: cannot turn the log: {e}");
                    }
                    Err(_) => {}
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn the_log_turns_past_the_limit_and_follows_one_turned_by_another() {
        assert_eq!(step(10, Some(10), 10), Step::Keep);
        assert_eq!(step(0, None, 10), Step::Keep);
        assert_eq!(step(11, Some(11), 10), Step::Turn);
        // Grown since it was looked at: still ours.
        assert_eq!(step(11, Some(12), 10), Step::Turn);
        // A new, shorter one there: another process turned it.
        assert_eq!(step(11, Some(3), 10), Step::Follow);
        assert_eq!(step(11, None, 10), Step::Follow);
    }

    #[cfg(unix)]
    #[test]
    fn a_turned_log_goes_on_in_a_new_file_through_the_same_descriptor() {
        use std::os::fd::AsRawFd;
        let dir = std::env::temp_dir().join(format!("floe-logfile-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("floe.log");
        let old = dir.join("floe.log.old");
        let read = |p: &Path| fs::read_to_string(p).unwrap();
        fs::write(&old, "from before").unwrap();
        let open = || File::options().create(true).append(true).open(&log);
        // Stands for the standard error: written to through its descriptor.
        let mut std_err = open().unwrap();
        let mut out = Fds(vec![std_err.as_raw_fd()]);

        std_err.write_all(b"12345").unwrap();
        assert!(!check(&mut out, &log, 5).unwrap());
        assert_eq!(read(&log), "12345");
        assert_eq!(read(&old), "from before");

        std_err.write_all(b"6").unwrap();
        assert!(check(&mut out, &log, 5).unwrap());
        assert_eq!(read(&old), "123456");
        std_err.write_all(b"new").unwrap();
        assert_eq!(read(&log), "new");
        assert!(!check(&mut out, &log, 5).unwrap());

        // Another process on the turned file follows to the new one
        // instead of turning it again.
        let mut other = File::options().append(true).open(&old).unwrap();
        let mut other_out = Fds(vec![other.as_raw_fd()]);
        assert!(!check(&mut other_out, &log, 5).unwrap());
        other.write_all(b" and more").unwrap();
        assert_eq!(read(&log), "new and more");
        assert_eq!(read(&old), "123456");

        fs::remove_dir_all(&dir).unwrap();
    }
}
