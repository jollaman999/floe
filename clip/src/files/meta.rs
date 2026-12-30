//! What a file is besides its name and bytes: when it was changed last and
//! whether it may be run ([`FileMeta`]). Read of a file that is sent, and
//! given to one received.
//!
//! What a peer says of them is not trusted: a time no file has is left out
//! as its message is read ([`FileMeta::time`]), a file is made to run only
//! by those who may read it, as far as the umask lets them, and nothing
//! else of its mode comes over (no setuid, no write permission). Both are set
//! through the open file, not its name. A file system that does not take
//! them leaves the file as it is made: the copy goes on.

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use proto::FileMeta;

/// What `m`, of a file or folder here, says of it.
pub fn of(m: &fs::Metadata) -> FileMeta {
    #[cfg(unix)]
    let exec = {
        use std::os::unix::fs::PermissionsExt;
        m.is_file().then(|| m.permissions().mode() & 0o111 != 0)
    };
    #[cfg(not(unix))]
    let exec = None;
    FileMeta {
        modified: m.modified().ok().and_then(since_1970),
        exec,
    }
}

/// `t` as [`FileMeta::modified`] has it.
fn since_1970(t: SystemTime) -> Option<(i64, u32)> {
    let (secs, nanos) = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (i64::try_from(d.as_secs()).ok()?, d.subsec_nanos()),
        Err(e) => {
            let before = e.duration();
            let secs = -i64::try_from(before.as_secs()).ok()?;
            match before.subsec_nanos() {
                0 => (secs, 0),
                n => (secs.checked_sub(1)?, 1_000_000_000 - n),
            }
        }
    };
    FileMeta::time(secs, nanos)
}

/// When the file `meta` is of was changed last.
pub fn modified(meta: &FileMeta) -> Option<SystemTime> {
    let (secs, nanos) = meta.modified?;
    let whole = Duration::from_secs(secs.unsigned_abs());
    let at = if secs < 0 {
        UNIX_EPOCH.checked_sub(whole)
    } else {
        UNIX_EPOCH.checked_add(whole)
    };
    at?.checked_add(Duration::from_nanos(nanos.into()))
}

/// [`modified`] as a Windows `FILETIME`: tenths of a microsecond since 1601.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn filetime(meta: &FileMeta) -> Option<i64> {
    const FROM_1601: i64 = 11_644_473_600;
    let (secs, nanos) = meta.modified?;
    let ticks = secs.checked_add(FROM_1601)?.checked_mul(10_000_000)?;
    ticks.checked_add(i64::from(nanos / 100))
}

/// Gives `file`, written whole, the time of `meta`.
pub fn give_time(file: &File, meta: &FileMeta) -> io::Result<()> {
    modified(meta).map_or(Ok(()), |t| file.set_modified(t))
}

/// Makes `file` run as `meta` says, by who may read it ([`runnable`]).
/// Only for a file that is in whole and checked.
pub fn give_exec(file: &File, meta: &FileMeta) -> io::Result<()> {
    #[cfg(unix)]
    if meta.exec == Some(true) {
        use std::os::unix::fs::PermissionsExt;
        let mode = file.metadata()?.permissions().mode();
        file.set_permissions(fs::Permissions::from_mode(runnable(mode)))?;
    }
    #[cfg(not(unix))]
    let _ = (file, meta);
    Ok(())
}

/// The permissions `mode` with those to run for who may read, as far as the
/// umask lets them.
#[cfg(unix)]
pub fn runnable(mode: u32) -> u32 {
    let mode = mode & 0o777;
    mode | (mode & 0o444) >> 2 & !umask()
}

/// The umask, as a file made with every permission shows it: the call that
/// reads it changes it too, for every thread. The user's alone when no such
/// file can be made.
#[cfg(unix)]
fn umask() -> u32 {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    static MASK: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let probe = || -> io::Result<u32> {
        let path = std::env::temp_dir().join(format!("floe-{:016x}", super::copy_id()));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o777)
            .open(&path)?;
        let mode = file.metadata().map(|m| m.permissions().mode());
        fs::remove_file(&path)?;
        Ok(!mode? & 0o777)
    };
    *MASK.get_or_init(|| probe().unwrap_or(0o077))
}

/// Opens the received file or folder at `path` to give it what [`FileMeta`]
/// says. A link there is not followed.
pub(crate) fn open(path: &Path) -> io::Result<File> {
    let mut o = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        o.read(true).custom_flags(flags.bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        // A folder opens only with this.
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        o.access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    o.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_go_there_and_back() {
        // Windows counts in steps of 100 ns.
        for (secs, nanos) in [
            (0, 0),
            (0, 100),
            (-1, 0),
            (-1, 999_999_900),
            (-1_000_000_000, 100),
            (4_102_444_800, 123_456_700),
        ] {
            let meta = FileMeta {
                modified: Some((secs, nanos)),
                exec: None,
            };
            let at = modified(&meta).unwrap();
            assert_eq!(since_1970(at), meta.modified);
        }
        assert_eq!(modified(&FileMeta::default()), None);
        // The year 2514, which Windows has too.
        let far = UNIX_EPOCH + Duration::from_secs(1 << 34);
        assert_eq!(since_1970(far), None);
    }

    #[test]
    fn a_filetime_counts_from_1601() {
        let at = |secs, nanos| {
            filetime(&FileMeta {
                modified: FileMeta::time(secs, nanos),
                exec: None,
            })
        };
        assert_eq!(at(0, 0), Some(116_444_736_000_000_000));
        assert_eq!(at(-1, 999_999_999), Some(116_444_735_999_999_999));
        assert_eq!(at(4_102_444_800, 700), Some(157_469_184_000_000_007));
        // The first and last times there are.
        assert!(at(-9_223_372_035, 0).unwrap() > 0);
        assert!(at(9_223_372_035, 0).unwrap() > 0);
    }

    #[cfg(unix)]
    #[test]
    fn who_may_read_may_run_and_nothing_else_comes_with_it() {
        let mask = umask();
        assert_eq!(runnable(0o600), 0o600 | 0o100 & !mask);
        assert_eq!(runnable(0o644), 0o644 | 0o111 & !mask);
        assert_eq!(runnable(0o640), 0o640 | 0o110 & !mask);
        assert_eq!(runnable(0o107_644), 0o644 | 0o111 & !mask);
    }
}
