//! What an input helper that hangs is at: Windows takes it once the helper
//! gets on, maybe seconds later. A move then takes the cursor back to where it
//! was, also between the place and the press of a button that the user's Floe
//! puts in with one call; a button goes in wherever the cursor is by then.
//! The user's Floe puts the button in where it was made, and has what comes
//! of the helper then go no further, by a hook of the mouse that is there
//! only until the helper is through with it ([`crate::late`]).

use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, mpsc};
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT,
    SetTimer, SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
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
    /// Nor do its buttons and wheel turns.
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
/// A button or a wheel turn went no further since [`catch_moves`].
static CAUGHT: AtomicBool = AtomicBool::new(false);

/// Held while anything is put in here, and alone as the hook is taken out:
/// the hooks of other programs do not see what goes in just then, though the
/// windows get it.
static PUTS_IN: RwLock<()> = RwLock::new(());

/// To be held around each `SendInput`.
pub(crate) fn puts_in() -> RwLockReadGuard<'static, ()> {
    PUTS_IN.read().unwrap_or_else(PoisonError::into_inner)
}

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
    CAUGHT.store(false, Ordering::Release);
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
            loop {
                // Never waited for: what goes in waits for this thread, which
                // looks again at the next timer.
                if let Ok(_none) = PUTS_IN.try_write()
                    && is_over()
                {
                    UnhookWindowsHookEx(hook);
                    break;
                }
                if GetMessageW(&mut msg, null_mut(), 0, 0) <= 0 {
                    UnhookWindowsHookEx(hook);
                    break;
                }
                DispatchMessageW(&msg);
            }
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

/// After [`catch_moves`]: nor do the buttons and wheel turns the helper is
/// at; whether that is so.
pub(crate) fn catch_presses() -> bool {
    stray().as_mut().map(|s| s.presses = true).is_some()
}

/// Whether one of these came since and went no further.
pub(crate) fn caught() -> bool {
    CAUGHT.load(Ordering::Acquire)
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
            let press = match what as u32 {
                WM_MOUSEMOVE => false,
                WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
                | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                    true
                }
                // SAFETY: passed on as it came.
                _ => return unsafe { CallNextHookEx(null_mut(), code, what, lparam) },
            };
            if press && s.presses {
                CAUGHT.store(true, Ordering::Release);
            }
            if if press { s.presses } else { s.moves } {
                return 1;
            }
        }
    }
    // SAFETY: passed on as it came.
    unsafe { CallNextHookEx(null_mut(), code, what, lparam) }
}
