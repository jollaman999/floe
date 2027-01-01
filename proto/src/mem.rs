//! What the program keeps of the memory it is done with.

/// Has memory of [`LARGE`] and more go back to the system as it is let go
/// of. To be called before there are threads.
///
/// glibc gives such memory pages of its own only at first: once some was let
/// go of, the next as large comes out of the pool of the thread that asks
/// and stays there after. A file drag to a Linux computer reads the files
/// through a file system that takes a buffer of 16 MiB, on a thread of its
/// own, so each could leave 16 MiB in one more pool, of which there may be
/// eight for each processor. `malloc_trim` after each drag does not do: it
/// leaves what is at the end of a pool.
pub fn give_large_back() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt takes numbers only. Set by hand, they stay as they are.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, LARGE);
        // What glibc makes of it itself: twice that may stay in a pool.
        libc::mallopt(libc::M_TRIM_THRESHOLD, 2 * LARGE);
    }
}

/// That buffer, and no less: with 1 MiB or 8 MiB a copied picture of a 4K
/// screen took more time, its memory new from the system each time.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const LARGE: libc::c_int = 16 << 20;
