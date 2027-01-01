//! Where the input helper of a session keeps, for the user's Floe there, how
//! many keys and buttons went in ([`crate::late::Board`]): 32 bytes of shared
//! memory. It can be read, and the helper stopped, while the helper hangs or
//! once it is gone. Only the helper keeps its name, so that goes with it.
//!
//! The helper runs as SYSTEM and makes it; one that somebody else made under
//! its name is not used.

use std::io;
use std::mem::zeroed;
use std::ops::Deref;
use std::ptr::{NonNull, null_mut};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree, NO_ERROR,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    IsWellKnownSid, OWNER_SECURITY_INFORMATION, SECURITY_ATTRIBUTES, WinLocalSystemSid,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
};

use proto::LatePress;

use crate::late::{self, Board};

/// Each session has its own names there.
const NAME: &str = "Local\\FloeInputHelperCount";
/// SYSTEM owns it, as what it makes is the administrators' otherwise; SYSTEM
/// all, who is logged on here read and write.
const SDDL: &str = "O:SYD:P(A;;GA;;;SY)(A;;GRGW;;;IU)";
const ACCESS: u32 = FILE_MAP_READ | FILE_MAP_WRITE;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// A view of one.
#[derive(Debug)]
pub(crate) struct View(NonNull<Board>);

// SAFETY: the memory is of atomics alone, and stays until the view is dropped.
unsafe impl Send for View {}
// SAFETY: as above.
unsafe impl Sync for View {}

impl Deref for View {
    type Target = Board;

    fn deref(&self) -> &Board {
        // SAFETY: as long as a page, zeroed as it was made, aligned, and
        // mapped until `self` is dropped.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let view = MEMORY_MAPPED_VIEW_ADDRESS {
            Value: self.0.as_ptr().cast(),
        };
        // SAFETY: mapped in `mapped`, unmapped once.
        unsafe { UnmapViewOfFile(view) };
    }
}

/// A view of `map`, which stays open: Windows drops the name with the last
/// handle, view or not.
fn mapped(map: HANDLE) -> io::Result<View> {
    // SAFETY: a valid handle.
    let view = unsafe { MapViewOfFile(map, ACCESS, 0, 0, size_of::<Board>()) };
    NonNull::new(view.Value.cast())
        .map(View)
        .ok_or_else(io::Error::last_os_error)
}

/// The input helper's: made, or the one of a helper that is still there.
pub(crate) fn make() -> io::Result<&'static Board> {
    make_named(NAME)
}

fn make_named(name: &str) -> io::Result<&'static Board> {
    let (name, sddl) = (wide(name), wide(SDDL));
    // SAFETY: the strings live through the calls; the descriptor is freed
    // once, after the memory is made.
    let (map, there) = unsafe {
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            ..zeroed()
        };
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut attributes.lpSecurityDescriptor,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let map = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            &attributes,
            PAGE_READWRITE,
            0,
            size_of::<Board>() as u32,
            name.as_ptr(),
        );
        let e = GetLastError();
        LocalFree(attributes.lpSecurityDescriptor);
        if map.is_null() {
            return Err(io::Error::from_raw_os_error(e as i32));
        }
        (map, e == ERROR_ALREADY_EXISTS)
    };
    if there && !systems(map) {
        // SAFETY: made above, closed once.
        unsafe { CloseHandle(map) };
        return Err(io::Error::other("another program has its name"));
    }
    // Neither is let go of before the process ends.
    let view = mapped(map).inspect_err(|_| {
        // SAFETY: made above, closed once.
        unsafe { CloseHandle(map) };
    })?;
    let view: &'static View = Box::leak(Box::new(view));
    Ok(view)
}

/// Whether SYSTEM owns `map`.
fn systems(map: HANDLE) -> bool {
    let (mut owner, mut sd) = (null_mut(), null_mut());
    // SAFETY: the handle is open; the owner points into the descriptor,
    // which is freed once, after the owner is read.
    unsafe {
        let e = GetSecurityInfo(
            map,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sd,
        );
        let its =
            e == NO_ERROR && !owner.is_null() && IsWellKnownSid(owner, WinLocalSystemSid) != 0;
        LocalFree(sd);
        its
    }
}

/// The one there is under `name`.
fn open_named(name: &str) -> io::Result<View> {
    let name = wide(name);
    // SAFETY: the name lives through the call; the handle is closed once, and
    // the view stays without it.
    unsafe {
        let map = OpenFileMappingW(ACCESS, 0, name.as_ptr());
        if map.is_null() {
            return Err(io::Error::last_os_error());
        }
        let view = mapped(map);
        CloseHandle(map);
        view
    }
}

/// Whether the helper that `board` is of is gone: its name went with it, or is
/// that of the next one's.
fn gone(name: &str, board: &Board) -> bool {
    match open_named(name) {
        Ok(there) => !there.same_word(board),
        Err(e) => e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32),
    }
}

/// Whether the helper `board` was opened of is gone.
pub(crate) fn is_gone(board: &Board) -> bool {
    gone(NAME, board)
}

static OPEN: Mutex<Option<Arc<View>>> = Mutex::new(None);

/// The user's Floe: has the one of the helper there is at hand from now on,
/// also once that is gone.
pub(crate) fn open() {
    let view = open_named(NAME).ok().map(Arc::new);
    *OPEN.lock().unwrap_or_else(PoisonError::into_inner) = view;
}

fn opened() -> Option<Arc<View>> {
    OPEN.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// The last input before the cursor moved here, as [`settle`] saw it.
static LAST: Mutex<Option<u32>> = Mutex::new(None);

/// How long after a wheel turn is to go no further it is looked whether the
/// helper got on just before that: it would tell by then that it is in.
const GOT_ON: Duration = Duration::from_millis(5);

/// The user's Floe: see `MoveNow::helper_settles`.
pub(crate) fn settle() {
    if let Some(board) = opened() {
        late::settle(&board, || gone(NAME, &board));
        *LAST.lock().unwrap_or_else(PoisonError::into_inner) = crate::win::last_input();
    }
}

/// The user's Floe: see `MoveNow::helper_put_in`.
pub(crate) fn put_in(
    word: u64,
    first: u64,
    presses: &[LatePress],
    pressed: impl Fn(&LatePress) -> bool,
) -> Option<u64> {
    let board = opened()?;
    let put = late::ask(&board, word, || gone(NAME, &board))?;
    let caught = !put.gone && crate::stray::catch_moves(&board, word);
    let catches = |wheel| {
        if !caught || !crate::stray::catch_presses() {
            return false;
        }
        if wheel {
            thread::sleep(GOT_ON);
        }
        !wheel || board.going().0 || crate::stray::caught()
    };
    let last = *LAST.lock().unwrap_or_else(PoisonError::into_inner);
    let untouched = last.is_some_and(|last| board.is_untouched(last));
    let went = late::went_in(put, first, presses, pressed, catches, untouched);
    if caught && late::leaves_button(put, first, presses, went) {
        crate::stray::let_moves();
    }
    went
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::late::Gate;

    #[test]
    fn what_a_helper_counts_is_read_by_the_users_floe_until_it_is_gone_and_after() {
        let name = format!("Local\\FloeTest{}", std::process::id());
        assert!(open_named(&name).is_err());
        // Not made by SYSTEM here, which alone may have it owned so.
        let (wide_name, sddl) = (wide(&name), wide(&SDDL.replace("O:SY", "")));
        // SAFETY: the strings live through the calls.
        let map = unsafe {
            let mut attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                ..zeroed()
            };
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut attributes.lpSecurityDescriptor,
                null_mut(),
            );
            let size = size_of::<Board>() as u32;
            let at = wide_name.as_ptr();
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                &attributes,
                PAGE_READWRITE,
                0,
                size,
                at,
            )
        };
        assert!(!map.is_null());
        assert!(make_named(&name).is_err(), "this one is not SYSTEM's");
        let leaked: &'static View = Box::leak(Box::new(mapped(map).unwrap()));
        let mut gate = Gate::new(Some(leaked));
        gate.stamp(7 << 32 | 5, 41);
        assert!(gate.goes(1, true));
        gate.went(1, true);
        let there = open_named(&name).unwrap();
        assert!(gate.goes(1, true));
        assert!(!gone(&name, &there));
        let put = late::ask(&there, 7 << 32 | 5, || gone(&name, &there)).unwrap();
        assert_eq!((put.went, put.doubt, put.gone), (42, 1, false));
        // SAFETY: made above, closed once: the view stays.
        unsafe { CloseHandle(map) };
        assert!(gone(&name, &there));
        let put = late::ask(&there, 7 << 32 | 5, || gone(&name, &there)).unwrap();
        assert_eq!((put.went, put.doubt, put.gone), (42, 1, true));
    }
}
