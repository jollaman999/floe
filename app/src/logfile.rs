//! Keeps the log file in bounds while the program runs: past [`LIMIT`] it
//! becomes `floe.log.old` (the one before goes) and the output goes on in a
//! new `floe.log`. Wherever the output goes to the file: on Windows without
//! a console (`log_to_file_without_console`), on macOS from the launch
//! agent, on Linux once started again after a settings change or by
//! `floe install`. Output to a terminal or the journal is left alone.
//!
//! The standard output and error are pointed at the new file: Rust's
//! `eprintln!` looks up the standard handle (Windows) or writes to fd 2
//! (Unix) on every write, so every line after that goes there.
//!
//! One process turns the log: the server or client. The windows it opens
//! (`floe settings`, `floe info`) write to the same file through the
//! handles they were given, and only follow: once the file at the log's path
//! is another, they go on in that one. Two processes turning it at once
//! could each rename the file, the second the new one over the old.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

/// Past this many bytes the log file is turned.
const LIMIT: u64 = 10 * 1024 * 1024;
/// How often the log file's size is looked at.
const CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// Where the output goes: the log file this process writes to.
trait Output {
    /// How long the file written to is now.
    fn len(&self) -> io::Result<u64>;
    /// Whether the file written to is the one at `path`; `false` when
    /// there is none.
    fn is_at(&self, path: &Path) -> io::Result<bool>;
    /// Sends the output to `f` from now on.
    fn point_to(&mut self, f: File) -> io::Result<()>;
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Keep,
    /// Past the limit: to `floe.log.old`, and on in a new `floe.log`.
    Turn,
    /// Turned already by another process writing to it (the server or
    /// client, for a window it opened; the one started again after a
    /// settings change): on in the new `floe.log`.
    Follow,
}

/// What to do with the log written to: `mine` is whether the file at the
/// log's path is still it, `past_limit` whether it is past the limit, and
/// `may_turn` whether this process turns the log or only follows.
fn step(mine: bool, past_limit: bool, may_turn: bool) -> Step {
    if !mine {
        Step::Follow
    } else if may_turn && past_limit {
        Step::Turn
    } else {
        Step::Keep
    }
}

fn old_path(path: &Path) -> PathBuf {
    path.with_file_name("floe.log.old")
}

/// One look at the log at `path`: `true` when it was turned.
fn check(out: &mut impl Output, path: &Path, limit: u64, may_turn: bool) -> io::Result<bool> {
    let mine = out.is_at(path)?;
    let past_limit = may_turn && out.len()? > limit;
    let step = step(mine, past_limit, may_turn);
    if step == Step::Keep {
        return Ok(false);
    }
    if step == Step::Turn {
        fs::rename(path, old_path(path))?;
    }
    let new = crate::live::open_log(path)?;
    out.point_to(new)?;
    Ok(step == Step::Turn)
}

/// The standard handles of a Windows process set to the log file.
#[cfg(windows)]
struct Handles {
    ids: Vec<windows_sys::Win32::System::Console::STD_HANDLE>,
    /// The files they are set to, kept open while they are.
    now: Vec<File>,
    /// The files turned from, kept open a while: a write may have taken one's
    /// handle just before.
    before: Vec<File>,
}

/// `BY_HANDLE_FILE_INFORMATION`.
#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct FileInfo {
    attributes: u32,
    times: [u32; 6],
    volume: u32,
    size: [u32; 2],
    links: u32,
    index: [u32; 2],
}

/// The volume and the file on it that `h` is open on.
#[cfg(windows)]
fn file_id(h: std::os::windows::io::RawHandle) -> io::Result<(u32, [u32; 2])> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            file: std::os::windows::io::RawHandle,
            info: *mut FileInfo,
        ) -> i32;
    }
    let mut info = FileInfo::default();
    // SAFETY: `h` is open; `info` is the structure the call fills.
    if unsafe { GetFileInformationByHandle(h, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((info.volume, info.index))
}

/// The volume and the file on it at `path`, when there is one.
#[cfg(windows)]
fn file_id_at(path: &Path) -> Option<(u32, [u32; 2])> {
    use std::os::windows::io::AsRawHandle;
    let f = File::open(path).ok()?;
    file_id(f.as_raw_handle()).ok()
}

#[cfg(windows)]
impl Handles {
    fn set_std(ids: &[windows_sys::Win32::System::Console::STD_HANDLE], f: &File) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Console::SetStdHandle;
        let h = f.as_raw_handle();
        for &id in ids {
            // SAFETY: a plain call; `f` is kept open while it is set.
            unsafe { SetStdHandle(id, h) };
        }
    }
}

#[cfg(windows)]
impl Output for Handles {
    fn len(&self) -> io::Result<u64> {
        let first = self.now.first().ok_or(io::ErrorKind::NotFound)?;
        Ok(first.metadata()?.len())
    }

    fn is_at(&self, path: &Path) -> io::Result<bool> {
        use std::os::windows::io::AsRawHandle;
        let first = self.now.first().ok_or(io::ErrorKind::NotFound)?;
        Ok(Some(file_id(first.as_raw_handle())?) == file_id_at(path))
    }

    fn point_to(&mut self, f: File) -> io::Result<()> {
        Self::set_std(&self.ids, &f);
        let was = std::mem::replace(&mut self.now, vec![f]);
        self.before.extend(was);
        Ok(())
    }
}

/// File descriptors of a Unix process (1 and 2) on the log file.
#[cfg(unix)]
struct Fds(Vec<std::os::fd::RawFd>);

#[cfg(unix)]
fn fd_metadata(fd: std::os::fd::RawFd) -> io::Result<fs::Metadata> {
    // SAFETY: `fd` is open: one of the process's standard descriptors, or a
    // test's own file.
    let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    File::from(fd.try_clone_to_owned()?).metadata()
}

/// Whether two files are the same one.
#[cfg(unix)]
fn same(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

/// Those of `fds` open on the file at `path`.
#[cfg(unix)]
fn on_file(
    fds: impl IntoIterator<Item = std::os::fd::RawFd>,
    path: &Path,
) -> Vec<std::os::fd::RawFd> {
    let Ok(at) = fs::metadata(path) else {
        return Vec::new();
    };
    fds.into_iter()
        .filter(|&fd| fd_metadata(fd).is_ok_and(|m| same(&m, &at)))
        .collect()
}

#[cfg(unix)]
impl Output for Fds {
    fn len(&self) -> io::Result<u64> {
        let first = self.0.first().ok_or(io::ErrorKind::NotFound)?;
        Ok(fd_metadata(*first)?.len())
    }

    fn is_at(&self, path: &Path) -> io::Result<bool> {
        let first = self.0.first().ok_or(io::ErrorKind::NotFound)?;
        let mine = fd_metadata(*first)?;
        Ok(fs::metadata(path).is_ok_and(|at| same(&mine, &at)))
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
#[cfg(unix)]
type Std = Fds;

static OUT: std::sync::Mutex<Option<Std>> = std::sync::Mutex::new(None);

/// Sends the output to `f`, the log file, and keeps it in bounds.
#[cfg(windows)]
pub fn write_to(f: File) {
    use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
    let ids = vec![STD_ERROR_HANDLE, STD_OUTPUT_HANDLE];
    Handles::set_std(&ids, &f);
    *OUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Handles {
        ids,
        now: vec![f],
        before: Vec::new(),
    });
    watch(true);
}

/// Keeps up with the log file when the output goes there (handles given by
/// the process that started this one), not to a console. `may_turn`: this
/// process turns the log; else it only follows it to a new file.
#[cfg(windows)]
pub fn follow_std(may_turn: bool) {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
    let Some(log) = file_id_at(&crate::live::log_path()) else {
        return;
    };
    let mut out = Handles {
        ids: Vec::new(),
        now: Vec::new(),
        before: Vec::new(),
    };
    for id in [STD_ERROR_HANDLE, STD_OUTPUT_HANDLE] {
        // SAFETY: a plain call.
        let h = unsafe { GetStdHandle(id) };
        if h.is_null() || h == INVALID_HANDLE_VALUE || file_id(h).ok() != Some(log) {
            continue;
        }
        out.ids.push(id);
        if !out.now.iter().any(|f| f.as_raw_handle() == h) {
            // SAFETY: the handle is the process's own and nothing else
            // closes it; it is kept open while it is set.
            out.now.push(unsafe { File::from_raw_handle(h) });
        }
    }
    if out.ids.is_empty() {
        return;
    }
    *OUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(out);
    watch(may_turn);
}

/// Keeps up with the log file when the output goes there (the launch agent
/// on macOS, `floe` started again or by `floe install` on Linux, or the
/// server or client that opened this window), not to a terminal or the
/// journal. `may_turn`: this process turns the log; else it only follows it
/// to a new file.
#[cfg(unix)]
pub fn follow_std(may_turn: bool) {
    let fds = on_file([1, 2], &crate::live::log_path());
    if fds.is_empty() {
        return;
    }
    // Made by launchd or by an earlier Floe, it may be open to others.
    let _ = crate::live::open_log(&crate::live::log_path());
    *OUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Fds(fds));
    watch(may_turn);
}

fn watch(may_turn: bool) {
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
                out.before.clear();
                match check(out, &path, LIMIT, may_turn) {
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
    #[cfg(unix)]
    use std::io::Write;

    #[test]
    fn the_log_turns_past_the_limit_and_follows_one_turned_by_another() {
        assert_eq!(step(true, false, true), Step::Keep);
        assert_eq!(step(true, true, true), Step::Turn);
        // Only following: past the limit it waits for the one that turns.
        assert_eq!(step(true, true, false), Step::Keep);
        // Another file at the path: turned by another process.
        assert_eq!(step(false, false, true), Step::Follow);
        assert_eq!(step(false, true, true), Step::Follow);
        assert_eq!(step(false, false, false), Step::Follow);
    }

    #[cfg(unix)]
    fn test_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("floe-logfile-test-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn a_turned_log_goes_on_in_a_new_file_through_the_same_descriptor() {
        use std::os::fd::AsRawFd;
        let dir = test_dir("turn");
        let log = dir.join("floe.log");
        let old = dir.join("floe.log.old");
        let read = |p: &Path| fs::read_to_string(p).unwrap();
        fs::write(&old, "from before").unwrap();
        let open = || File::options().create(true).append(true).open(&log);
        // Stands for the standard error: written to through its descriptor.
        let mut std_err = open().unwrap();
        let mut out = Fds(vec![std_err.as_raw_fd()]);

        std_err.write_all(b"12345").unwrap();
        assert!(!check(&mut out, &log, 5, true).unwrap());
        assert_eq!(read(&log), "12345");
        assert_eq!(read(&old), "from before");

        std_err.write_all(b"6").unwrap();
        assert!(check(&mut out, &log, 5, true).unwrap());
        assert_eq!(read(&old), "123456");
        std_err.write_all(b"new").unwrap();
        assert_eq!(read(&log), "new");
        assert!(!check(&mut out, &log, 5, true).unwrap());

        // Another process on the turned file follows to the new one
        // instead of turning it again.
        let mut other = File::options().append(true).open(&old).unwrap();
        let mut other_out = Fds(vec![other.as_raw_fd()]);
        assert!(!check(&mut other_out, &log, 5, true).unwrap());
        other.write_all(b" and more").unwrap();
        assert_eq!(read(&log), "new and more");
        assert_eq!(read(&old), "123456");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_turned_log_goes_on_in_a_file_for_this_user_alone() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;
        let dir = test_dir("mode");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let log = dir.join("floe.log");
        let mut std_err = File::options()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        std_err.write_all(b"123456").unwrap();
        let mut out = Fds(vec![std_err.as_raw_fd()]);
        assert!(check(&mut out, &log, 5, true).unwrap());
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let modes = [mode(&dir), mode(&log)];
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(modes, [0o700, 0o600]);
    }

    #[cfg(unix)]
    #[test]
    fn a_window_only_follows_the_log_the_server_turned() {
        use std::os::fd::AsRawFd;
        let dir = test_dir("follow");
        let log = dir.join("floe.log");
        let old = dir.join("floe.log.old");
        let read = |p: &Path| fs::read_to_string(p).unwrap();
        let open = || File::options().create(true).append(true).open(&log);
        // The server or client, and a window it opened, on the same file.
        let mut server = open().unwrap();
        let mut server_out = Fds(vec![server.as_raw_fd()]);
        let mut window = open().unwrap();
        let mut window_out = Fds(vec![window.as_raw_fd()]);

        server.write_all(b"123").unwrap();
        window.write_all(b"456").unwrap();
        // Past the limit, the window leaves the turning to the server.
        assert!(!check(&mut window_out, &log, 5, false).unwrap());
        assert!(!old.exists());
        assert_eq!(read(&log), "123456");

        assert!(check(&mut server_out, &log, 5, true).unwrap());
        assert_eq!(read(&old), "123456");
        // Until it looks, the window still writes to the turned file.
        window.write_all(b"7").unwrap();
        assert_eq!(read(&old), "1234567");
        assert!(!check(&mut window_out, &log, 5, false).unwrap());
        window.write_all(b"window").unwrap();
        server.write_all(b" server").unwrap();
        assert_eq!(read(&log), "window server");
        assert_eq!(read(&old), "1234567");

        // Past the limit in the new file too, it still does not turn it.
        assert!(!check(&mut window_out, &log, 5, false).unwrap());
        assert_eq!(read(&log), "window server");
        assert_eq!(read(&old), "1234567");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn only_descriptors_on_the_log_are_followed() {
        use std::os::fd::AsRawFd;
        let dir = test_dir("pick");
        let log = dir.join("floe.log");
        let on_log = File::create(&log).unwrap();
        // Stands for a terminal or the journal: anything but the log.
        let elsewhere = File::create(dir.join("elsewhere")).unwrap();
        let fds = [elsewhere.as_raw_fd(), on_log.as_raw_fd()];
        assert_eq!(on_file(fds, &log), vec![on_log.as_raw_fd()]);
        assert_eq!(on_file(fds, &dir.join("none")), Vec::new());

        fs::remove_dir_all(&dir).unwrap();
    }
}
