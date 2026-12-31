//! The libxkbcommon and libxkbcommon-x11 this program carries for a system
//! without them, which the windows need and a minimal desktop may lack
//! (libxkbcommon-x11 mostly): one download is all there is to run. They are
//! built from their sources by scripts/xkb/xkb.py, and are in the program
//! when it is built with FLOE_XKB_LIBS (build.rs), as `make` and the release
//! do; without it [`CARRIED`] is empty.
//!
//! They are loaded from memory, never from a file someone else could put
//! something in place of. libxkbcommon-x11 makes the keymaps libxkbcommon
//! reads, by a layout that is the two's own and changes between versions:
//! they are only ever used together, never one of them with the system's
//! other.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};

/// The libraries carried, by the names the system's load under, each after
/// what it needs.
#[cfg(floe_xkb)]
const CARRIED: &[(&CStr, &[u8])] = &[
    (
        c"libxkbcommon.so.0",
        include_bytes!(concat!(env!("FLOE_XKB_DIR"), "/libxkbcommon.so.0")),
    ),
    (
        c"libxkbcommon-x11.so.0",
        include_bytes!(concat!(env!("FLOE_XKB_DIR"), "/libxkbcommon-x11.so.0")),
    ),
];
#[cfg(not(floe_xkb))]
const CARRIED: &[(&CStr, &[u8])] = &[];

/// What the libraries carried are licensed under, which goes with every copy
/// of them: `floe licenses` prints it.
#[cfg(floe_xkb)]
pub const LICENSES: &str = include_str!("../../THIRD-PARTY-LICENSES");

/// The usage of `floe licenses`, after the rest.
#[cfg(floe_xkb)]
pub const USAGE: &str = "
  floe licenses
      print the licenses of the libraries this program carries (libxkbcommon)";

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn dlerror() -> *mut c_char;
    fn memfd_create(name: *const c_char, flags: c_uint) -> c_int;
    fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
}
const RTLD_NOW: c_int = 2;
const RTLD_NOLOAD: c_int = 4;
const MFD_CLOEXEC: c_uint = 1;
const MFD_ALLOW_SEALING: c_uint = 2;
const MFD_EXEC: c_uint = 0x10;
const F_ADD_SEALS: c_int = 1033;
/// No more seals, shrinking, growing or writing.
const F_SEAL_ALL: c_int = 1 | 2 | 4 | 8;
const EINVAL: i32 = 22;

/// Whether this program carries `lib`.
pub fn carries(lib: &CStr) -> bool {
    CARRIED.iter().any(|(name, _)| *name == lib)
}

/// Loads those of the libraries carried that are among `needed`, for the
/// rest of the process: loading them by name after it finds them. All of
/// them or, with why, none.
pub fn load(needed: &[&CStr]) -> Result<(), String> {
    let libs: Vec<_> = CARRIED
        .iter()
        .copied()
        .filter(|(name, _)| needed.contains(name))
        .collect();
    load_all(&libs)
}

fn load_all(libs: &[(&CStr, &[u8])]) -> Result<(), String> {
    // One of the system's in the process already (LD_PRELOAD) would be used
    // with the other one of these.
    for (name, _) in libs {
        // SAFETY: a NUL-terminated name; nothing is loaded by it.
        let handle = unsafe { dlopen(name.as_ptr(), RTLD_NOW | RTLD_NOLOAD) };
        if !handle.is_null() {
            // SAFETY: the handle dlopen just gave.
            unsafe { dlclose(handle) };
            return Err(format!("{} is loaded already", name.to_string_lossy()));
        }
    }
    let mut loaded = Vec::new();
    for (name, bytes) in libs {
        match load_one(name, bytes) {
            Ok(lib) => loaded.push(lib),
            Err(e) => {
                for (handle, _) in loaded.into_iter().rev() {
                    // SAFETY: a handle of dlopen, closed once; nothing of
                    // the library was used.
                    unsafe { dlclose(handle) };
                }
                return Err(format!("{}: {e}", name.to_string_lossy()));
            }
        }
    }
    // Loaded for good. So are the files left open: the loader knows a
    // library by its path, which has the number of the file in it, and would
    // take the next one opened under that number for the same library.
    for (_, file) in loaded {
        let _ = file.into_raw_fd();
    }
    Ok(())
}

/// Loads the library `bytes` from a file in memory named `name`.
fn load_one(name: &CStr, bytes: &[u8]) -> Result<(*mut c_void, File), String> {
    let mut file = memory_file(name).map_err(|e| format!("no file in memory: {e}"))?;
    file.write_all(bytes)
        .map_err(|e| format!("cannot write it to memory: {e}"))?;
    // SAFETY: a plain call on a file this function owns.
    if unsafe { fcntl(file.as_raw_fd(), F_ADD_SEALS, F_SEAL_ALL) } != 0 {
        return Err(format!(
            "cannot seal it: {}",
            std::io::Error::last_os_error()
        ));
    }
    let path = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd())).expect("no NUL in it");
    // SAFETY: a NUL-terminated path of a library this program was built
    // with, or in tests one of the system's.
    let handle = unsafe { dlopen(path.as_ptr(), RTLD_NOW) };
    if handle.is_null() {
        // SAFETY: dlerror gives NULL or a text good until the next dl call.
        let said = unsafe {
            let said = dlerror();
            (!said.is_null()).then(|| CStr::from_ptr(said).to_string_lossy().into_owned())
        };
        return Err(said.unwrap_or_else(|| "does not load".into()));
    }
    Ok((handle, file))
}

/// An empty file in memory whose content may be run. A system that allows
/// none (vm.memfd_noexec=2) refuses it.
fn memory_file(name: &CStr) -> std::io::Result<File> {
    let flags = MFD_CLOEXEC | MFD_ALLOW_SEALING;
    // Linux before 6.3 does not know MFD_EXEC, and makes every one so.
    for flags in [flags | MFD_EXEC, flags] {
        // SAFETY: a NUL-terminated name.
        let fd = unsafe { memfd_create(name.as_ptr(), flags) };
        if fd >= 0 {
            // SAFETY: a file just made, that nothing else owns.
            return Ok(unsafe { File::from_raw_fd(fd) });
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(EINVAL) {
            return Err(e);
        }
    }
    Err(std::io::Error::from_raw_os_error(EINVAL))
}

#[cfg(all(test, target_env = "gnu"))]
mod tests {
    use super::*;

    /// A library of glibc itself, so on every system, that nothing loads.
    const SPARE: &CStr = c"libBrokenLocale.so.1";

    fn maps() -> String {
        std::fs::read_to_string("/proc/self/maps").unwrap()
    }

    /// The bytes of the system's `lib`, found next to its libc.
    fn system_library(lib: &CStr) -> Vec<u8> {
        let maps = maps();
        let libc = maps
            .lines()
            .filter_map(|l| l.split_whitespace().nth(5))
            .find(|p| p.ends_with("/libc.so.6"))
            .expect("libc.so.6 is loaded");
        std::fs::read(std::path::Path::new(libc).with_file_name(lib.to_str().unwrap())).unwrap()
    }

    #[test]
    fn libraries_load_from_memory_all_or_none_and_never_next_to_the_systems() {
        let spare = system_library(SPARE);
        // The second one is broken: the first does not stay.
        let e = load_all(&[(SPARE, &spare), (c"libbroken.so", b"no library")]).unwrap_err();
        assert!(e.starts_with("libbroken.so: "), "{e}");
        assert!(!maps().contains("libBrokenLocale"));

        load_all(&[(SPARE, &spare)]).unwrap();
        assert!(maps().contains("/memfd:libBrokenLocale.so.1"));
        // By its name it is this one that loads, not the system's file.
        // SAFETY: a NUL-terminated name.
        assert!(!unsafe { dlopen(SPARE.as_ptr(), RTLD_NOW) }.is_null());
        let maps = maps();
        assert!(
            maps.lines()
                .filter(|l| l.contains("libBrokenLocale"))
                .all(|l| l.contains("/memfd:")),
            "{maps}"
        );

        // One in the process already is not loaded a second time.
        assert_eq!(
            load_all(&[(SPARE, &spare)]),
            Err("libBrokenLocale.so.1 is loaded already".into())
        );
    }

    #[test]
    fn what_is_carried_is_what_the_windows_look_for() {
        assert_eq!(carries(c"libxkbcommon-x11.so.0"), cfg!(floe_xkb));
        assert_eq!(carries(c"libxkbcommon.so.0"), cfg!(floe_xkb));
        assert!(!carries(c"libX11.so.6"));
    }
}
