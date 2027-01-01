//! A press or release of a button an input helper that hangs is at: Windows
//! takes it once the helper gets on, seconds later and wherever the cursor is
//! by then. The user's Floe puts it in where it was made, and has the one
//! that comes then go no further, by a hook of the mouse that is there only
//! until the helper is through with it ([`crate::late`]).

use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT,
    SetTimer, SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

use crate::board::View;

/// `dwExtraInfo` of what this process puts in while [`armed`].
pub(crate) const OURS: usize = 0x466C_6F65;
/// How often it is looked whether the helper is through with it.
const LOOKS: u32 = 50;
const HOOK_WAIT: Duration = Duration::from_millis(50);

struct Stray {
    board: Arc<View>,
    /// What the helper tells while it is at it.
    count: u64,
    down: bool,
}

static STRAY: Mutex<Option<Stray>> = Mutex::new(None);
static ARMED: AtomicBool = AtomicBool::new(false);

fn stray() -> MutexGuard<'static, Option<Stray>> {
    STRAY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether what this process puts in is to be told from it ([`OURS`]).
pub(crate) fn armed() -> bool {
    ARMED.load(Ordering::Acquire)
}

/// From now on the button the helper of `board` is at, as it told `count`,
/// goes down (`down`) or up no more; whether that is so.
pub(crate) fn catch(board: &Arc<View>, count: u64, down: bool) -> bool {
    if ARMED.swap(true, Ordering::AcqRel) {
        // Still at one before.
        return false;
    }
    *stray() = Some(Stray {
        board: board.clone(),
        count,
        down,
    });
    let (tx, rx) = mpsc::channel();
    let watch = move || {
        // SAFETY: plain calls; the hook is this thread's and taken out once.
        unsafe {
            let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(on_mouse), GetModuleHandleW(null()), 0);
            let _ = tx.send(!hook.is_null());
            if !hook.is_null() {
                SetTimer(null_mut(), 0, LOOKS, None);
                let mut msg: MSG = std::mem::zeroed();
                while stays() && GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    DispatchMessageW(&msg);
                }
                UnhookWindowsHookEx(hook);
            }
        }
        *stray() = None;
        ARMED.store(false, Ordering::Release);
    };
    if thread::Builder::new()
        .name("stray".into())
        .spawn(watch)
        .is_err()
    {
        *stray() = None;
        ARMED.store(false, Ordering::Release);
        return false;
    }
    let caught = rx.recv_timeout(HOOK_WAIT).unwrap_or(false);
    if !caught {
        // It is left to the helper: nothing may keep it from going in there.
        *stray() = None;
    }
    caught
}

/// Whether it may still come.
fn stays() -> bool {
    stray()
        .as_ref()
        .is_some_and(|s| s.board.count() == s.count && !crate::board::is_gone(&s.board))
}

unsafe extern "system" fn on_mouse(code: i32, what: WPARAM, lparam: LPARAM) -> LRESULT {
    let down = match what as u32 {
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => Some(true),
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => Some(false),
        _ => None,
    };
    if code == HC_ACTION as i32
        && let Some(down) = down
    {
        // SAFETY: what Windows gives a hook of the mouse with `HC_ACTION`.
        let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        let mut stray = stray();
        // Nothing else of the helper comes while it tells that count.
        if info.flags & LLMHF_INJECTED != 0
            && info.dwExtraInfo != OURS
            && stray
                .as_ref()
                .is_some_and(|s| s.down == down && s.board.count() == s.count)
        {
            *stray = None;
            return 1;
        }
    }
    // SAFETY: passed on as it came.
    unsafe { CallNextHookEx(null_mut(), code, what, lparam) }
}
