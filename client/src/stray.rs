//! What an input helper that hangs is at: Windows takes it once the helper
//! gets on, maybe seconds later. A move then takes the cursor back to where it
//! was, also between the place and the press of a button that the user's Floe
//! puts in with one call; a button goes in wherever the cursor is by then.
//! The user's Floe puts the button in where it was made, and has what comes
//! of the helper then go no further, by a hook of the mouse that is there
//! only until the helper is through with it ([`crate::late`]).

use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT,
    SetTimer, SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN,
    WM_XBUTTONUP,
};

use crate::board::View;

/// How often it is looked whether the helper is through with it.
const LOOKS: u32 = 50;
const HOOK_WAIT: Duration = Duration::from_millis(50);

struct Stray {
    board: Arc<View>,
    /// What the helper was asked with.
    word: u64,
    /// Its moves go no further.
    moves: bool,
    /// Nor do its buttons.
    presses: bool,
}

impl Stray {
    /// Whether what comes of the helper is of before it was asked.
    fn stays(&self) -> bool {
        self.board.is_at_one_before(self.word) && !crate::board::is_gone(&self.board)
    }
}

/// While there is a hook for it.
static STRAY: Mutex<Option<Stray>> = Mutex::new(None);

fn stray() -> MutexGuard<'static, Option<Stray>> {
    STRAY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// From now on no move goes in any more that the helper of `board` was at as
/// it was asked with `word`; whether that is so.
pub(crate) fn catch_moves(board: &Arc<View>, word: u64) -> bool {
    let new = Stray {
        board: board.clone(),
        word,
        moves: true,
        presses: false,
    };
    if !new.stays() {
        return true;
    }
    if stray().replace(new).is_some() {
        // The hook for the one before is there.
        return true;
    }
    let (tx, rx) = mpsc::channel();
    let watch = move || {
        // SAFETY: plain calls; the hook is this thread's and taken out once.
        unsafe {
            let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(on_mouse), GetModuleHandleW(null()), 0);
            if hook.is_null() {
                *stray() = None;
                return;
            }
            let _ = tx.send(());
            SetTimer(null_mut(), 0, LOOKS, None);
            let mut msg: MSG = std::mem::zeroed();
            while !is_over() && GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                DispatchMessageW(&msg);
            }
            UnhookWindowsHookEx(hook);
        }
    };
    let caught = thread::Builder::new()
        .name("stray".into())
        .spawn(watch)
        .is_ok()
        && rx.recv_timeout(HOOK_WAIT).is_ok();
    if !caught {
        // It is left to the helper: nothing may keep it from going in there.
        *stray() = None;
    }
    caught
}

/// After [`catch_moves`]: nor does the button the helper is at; whether that
/// is so.
pub(crate) fn catch_presses() -> bool {
    stray().as_mut().map(|s| s.presses = true).is_some()
}

/// The moves go in after all: they have the place of a button that does.
pub(crate) fn let_moves() {
    if let Some(s) = stray().as_mut() {
        s.moves = false;
    }
}

/// Whether the helper is through with it, which ends it.
fn is_over() -> bool {
    let mut stray = stray();
    if stray.as_ref().is_some_and(Stray::stays) {
        return false;
    }
    *stray = None;
    true
}

unsafe extern "system" fn on_mouse(code: i32, what: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: what Windows gives a hook of the mouse with `HC_ACTION`.
        let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        if info.flags & LLMHF_INJECTED != 0
            && info.dwExtraInfo == proto::HELPER_INPUT
            && let Some(s) = stray().as_ref()
            && s.board.is_at_one_before(s.word)
        {
            let caught = match what as u32 {
                WM_MOUSEMOVE => s.moves,
                WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
                | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => s.presses,
                _ => false,
            };
            if caught {
                return 1;
            }
        }
    }
    // SAFETY: passed on as it came.
    unsafe { CallNextHookEx(null_mut(), code, what, lparam) }
}
