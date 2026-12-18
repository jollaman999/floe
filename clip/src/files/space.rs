//! How large a copy may be: there is no fixed limit, but the receiver takes
//! a copy only when the volume it lands on keeps a margin free after it
//! (checked at the offer and again while it is written), and not over the
//! `max_copy_size` the user set, if any. The sender's word is not trusted:
//! these are checked against the sizes its offer declares, and the receiver
//! holds it to them (see `transfer::Incoming::push`).

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::notice::Reason;

/// Free space kept on the receiving volume besides a copy: 1 GiB, or 5 % of
/// the copy when that is more.
pub const MARGIN_MIN: u64 = 1 << 30;
/// While a copy is written, the free space is looked at again after this
/// many bytes (less in tests, to see it without writing that much).
pub const CHECK_EVERY: u64 = if cfg!(test) { 1 << 20 } else { 64 << 20 };

/// The free space kept besides a copy of `total` bytes.
pub fn margin(total: u64) -> u64 {
    MARGIN_MIN.max(total / 20)
}

/// Bytes free to this user on the volume of `path`.
pub type FreeSpace = Arc<dyn Fn(&Path) -> io::Result<u64> + Send + Sync>;

/// `max_copy_size`, 0 for none.
static MAX_COPY: AtomicU64 = AtomicU64::new(0);

/// Refuses copies larger than `limit` from now on, in this process; `None`
/// leaves only the free space rule.
pub fn set_max_copy(limit: Option<u64>) {
    MAX_COPY.store(limit.unwrap_or(0), Ordering::Release);
}

/// The limit [`set_max_copy`] set.
pub fn max_copy() -> Option<u64> {
    match MAX_COPY.load(Ordering::Acquire) {
        0 => None,
        n => Some(n),
    }
}

/// Whether `remaining` more bytes of a copy of `total` fit in `free` with the
/// margin, and `total` is within `limit`.
pub fn check(total: u64, remaining: u64, free: u64, limit: Option<u64>) -> Result<(), Reason> {
    if let Some(limit) = limit
        && total > limit
    {
        return Err(Reason::OverLimit { size: total, limit });
    }
    let needs = remaining.saturating_add(margin(total));
    if needs > free {
        return Err(Reason::NoSpace { needs, free });
    }
    Ok(())
}

/// The system's free space for this user on the volume of `path`.
pub fn free_space() -> FreeSpace {
    Arc::new(|p: &Path| free_at(p))
}

#[cfg(unix)]
fn free_at(path: &Path) -> io::Result<u64> {
    let s = rustix::fs::statvfs(path)?;
    Ok(s.f_bavail.saturating_mul(s.f_frsize))
}

#[cfg(windows)]
fn free_at(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut avail = 0u64;
    // SAFETY: `wide` ends in NUL; the other outputs may be null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut avail,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(avail)
}

#[cfg(not(any(unix, windows)))]
fn free_at(_path: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "free space is not known on this system",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_must_leave_the_margin_free() {
        let gib = 1u64 << 30;
        assert_eq!(margin(0), gib);
        assert_eq!(margin(100 * gib), 5 * gib);
        assert!(check(4 * gib, 4 * gib, 5 * gib, None).is_ok());
        assert_eq!(
            check(4 * gib, 4 * gib, 5 * gib - 1, None),
            Err(Reason::NoSpace {
                needs: 5 * gib,
                free: 5 * gib - 1
            })
        );
        // Well past 4 GiB, and past what adds up in a u64.
        assert!(check(100 * gib, 100 * gib, 105 * gib, None).is_ok());
        assert!(check(u64::MAX, u64::MAX, u64::MAX - 1, None).is_err());
        // While it is written, only what is left of it counts.
        assert!(check(100 * gib, gib, 6 * gib, None).is_ok());
        assert_eq!(
            check(65 * gib, 65 * gib, u64::MAX, Some(64 * gib)),
            Err(Reason::OverLimit {
                size: 65 * gib,
                limit: 64 * gib
            })
        );
        assert!(check(64 * gib, 64 * gib, u64::MAX, Some(64 * gib)).is_ok());
    }

    #[test]
    fn the_free_space_of_a_real_folder_is_read() {
        let free = free_space()(&std::env::temp_dir()).unwrap();
        assert!(free > 0);
    }
}
