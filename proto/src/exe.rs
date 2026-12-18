//! This program's path, as it was when the process started.

use std::io;
use std::path::PathBuf;
use std::sync::OnceLock;

static EXE: OnceLock<Result<PathBuf, (io::ErrorKind, String)>> = OnceLock::new();

/// This program's path, looked up once, on the first call (`main` makes it
/// at the start). Looked up later, after an update renamed a new program
/// over this one, Linux gives "PATH (deleted)", a file that is not there to
/// start again.
pub fn current_exe() -> io::Result<PathBuf> {
    EXE.get_or_init(|| {
        std::env::current_exe()
            .map(without_deleted)
            .map_err(|e| (e.kind(), e.to_string()))
    })
    .clone()
    .map_err(|(kind, msg)| io::Error::new(kind, msg))
}

/// `path` without the " (deleted)" Linux adds to the path of a running
/// program whose file was replaced or removed.
#[cfg(unix)]
fn without_deleted(path: PathBuf) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    match path.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
        Some(p) => PathBuf::from(std::ffi::OsString::from_vec(p.to_vec())),
        None => path,
    }
}

#[cfg(not(unix))]
fn without_deleted(path: PathBuf) -> PathBuf {
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_stays_the_same() {
        let first = current_exe().unwrap();
        assert_eq!(first, std::env::current_exe().unwrap());
        assert_eq!(current_exe().unwrap(), first);
    }

    #[cfg(unix)]
    #[test]
    fn deleted_is_taken_off() {
        assert_eq!(
            without_deleted(PathBuf::from("/usr/bin/floe (deleted)")),
            PathBuf::from("/usr/bin/floe")
        );
        assert_eq!(
            without_deleted(PathBuf::from("/usr/bin/floe")),
            PathBuf::from("/usr/bin/floe")
        );
    }
}
