//! Windows desktops for the turns of the user's client and the input
//! helper (see `turn`): which desktop gets the input, whether the window in
//! front there or the one under the cursor drops the user's client's input,
//! whether this process is in the session at the console or one used from
//! another computer, whether the helper's service runs, and following the
//! input desktop on the injecting threads (the helper).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_ALL, HANDLE, HWND, LPARAM, LocalFree, POINT, RECT,
};
use windows_sys::Win32::Graphics::Gdi::PtInRect;
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TOKEN_USER, TokenIntegrityLevel, TokenUser,
};
use windows_sys::Win32::System::Registry::{
    HKEY_USERS, RRF_NOEXPAND, RRF_RT_REG_BINARY, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW,
};
use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSClientProtocolType,
    WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSINFOEX_LEVEL1_W, WTSINFOEXW,
    WTSQuerySessionInformationW, WTSQueryUserToken, WTSSessionInfoEx,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT,
    SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_STATUS_PROCESS, SERVICE_STOP_PENDING, SERVICE_STOPPED,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetThreadDesktop, GetUserObjectInformationW, HDESK,
    OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GA_ROOT, GW_HWNDNEXT, GWL_EXSTYLE, GetAncestor, GetClassNameW, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindow, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsWindowVisible, MSG, PM_NOREMOVE, PM_REMOVE, PeekMessageW,
    PostThreadMessageW, SM_REMOTESESSION, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WM_APP,
    WS_EX_LAYERED, WS_EX_TRANSPARENT, WindowFromPoint,
};

use crate::inject::OwnFront;
use crate::session::{Event, Turn};
use crate::turn::{self, Heard, Opens, Who};
use crate::winmap;

/// The service that starts the input helper.
pub const SERVICE: &str = "Floe";

/// How long the user's client takes the service's state as it last saw it:
/// with the main loop looking every 100 ms at the longest, a service that
/// ended is known within 2 s.
const SERVICE_CHECK_EVERY: Duration = Duration::from_millis(1800);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The input desktop, opened with `access`; `None` when this process may
/// not open it (a secure desktop, for a user's process).
fn open_input(access: u32) -> Option<HDESK> {
    // SAFETY: a plain call; the handle is the caller's to close.
    let desk = unsafe { OpenInputDesktop(0, 0, access) };
    (!desk.is_null()).then_some(desk)
}

/// The name of the desktop `desk`.
fn name_of(desk: HDESK) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    // SAFETY: the buffer is as long as said; `desk` is open.
    let ok = unsafe {
        GetUserObjectInformationW(
            desk as HANDLE,
            UOI_NAME,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// The name of the desktop that gets the input, if this process may open it.
pub fn input_desktop() -> Option<String> {
    let desk = open_input(DESKTOP_READOBJECTS)?;
    let name = name_of(desk);
    // SAFETY: opened above, not set on any thread.
    unsafe { CloseDesktop(desk) };
    name
}

/// [`input_desktop`], which the main loop asks for with every turn it looks
/// at: one that is not the user's is a switch for what is known of the lock,
/// told of or not.
fn desktop_now() -> Option<String> {
    let name = input_desktop();
    if !name
        .as_deref()
        .is_some_and(|d| d.eq_ignore_ascii_case(turn::USER_DESKTOP))
    {
        LOCK.switched();
    }
    name
}

/// The name of the desktop the calling thread is on: the one its
/// `SendInput` reaches.
pub(crate) fn thread_desktop() -> Option<String> {
    // SAFETY: plain calls; the handle is the thread's and not closed.
    let desk = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    if desk.is_null() {
        return None;
    }
    name_of(desk)
}

/// How long the integrity level of a process is taken as read: the input
/// thread asks for the window in front and the one under the cursor with
/// every batch of moves, and a process keeps its level.
const LEVEL_KEPT: std::time::Duration = std::time::Duration::from_secs(2);

/// The integrity level of the process `pid`; `None` when this process may
/// not read it. Read again once `LEVEL_KEPT` passed.
fn level_of(pid: u32) -> Option<u32> {
    use std::sync::Mutex;
    use std::time::Instant;
    static SEEN: Mutex<Vec<(u32, Option<u32>, Instant)>> = Mutex::new(Vec::new());
    let now = Instant::now();
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    seen.retain(|(_, _, at)| now.duration_since(*at) < LEVEL_KEPT);
    if let Some((_, level, _)) = seen.iter().find(|(p, _, _)| *p == pid) {
        return *level;
    }
    let level = read_level_of(pid);
    if seen.len() >= 16 {
        seen.remove(0);
    }
    seen.push((pid, level, now));
    level
}

/// [`level_of`], read from the process token.
fn read_level_of(pid: u32) -> Option<u32> {
    // SAFETY: the handles are closed before returning; the label is read
    // from the buffer it was written into, whose alignment fits it, and its
    // SID points into that buffer.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut token = std::ptr::null_mut();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token) != 0;
        CloseHandle(process);
        if !opened {
            return None;
        }
        let mut buf = [0u64; 16];
        let mut needed = 0u32;
        let read = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut needed,
        ) != 0;
        CloseHandle(token);
        if !read {
            return None;
        }
        let label = &*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        let count = *GetSidSubAuthorityCount(label.Label.Sid);
        if count == 0 {
            return None;
        }
        Some(*GetSidSubAuthority(label.Label.Sid, u32::from(count - 1)))
    }
}

/// The integrity level of the process of `window` as `turn::dropped`
/// takes it: `None` for no window.
fn window_level(window: HWND) -> Option<Option<u32>> {
    if window.is_null() {
        return None;
    }
    let mut pid = 0u32;
    // SAFETY: a plain call; the window may go away, which only makes the
    // process id 0.
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    (pid != 0).then(|| level_of(pid))
}

/// The window in front on the calling thread's desktop.
fn front_level() -> Option<Option<u32>> {
    // SAFETY: a plain call.
    window_level(unsafe { GetForegroundWindow() })
}

/// Where the cursor is, in pixels of the whole desktop.
pub(crate) fn cursor() -> Option<(i32, i32)> {
    let mut at = POINT { x: 0, y: 0 };
    // SAFETY: the point is written into a local.
    (unsafe { GetCursorPos(&mut at) } != 0).then_some((at.x, at.y))
}

/// The window under the cursor on the calling thread's desktop.
fn under_cursor_level() -> Option<Option<u32>> {
    let (x, y) = cursor()?;
    // SAFETY: a plain call.
    window_level(unsafe { WindowFromPoint(POINT { x, y }) })
}

/// The input helper: whether the window under the cursor is the one with which
/// the user's Floe waits for the press of a drag of files
/// ([`dnd::GRIP_CLASS`]), a press on which reaches no window above the user's
/// integrity level: there is none at all at that place, and no program of the
/// user's can put one there as it takes its own away meanwhile. Any may make
/// one that looks like the one waited for, and gets no more by it than a click
/// on a window of the user's. Else why not.
pub(crate) fn on_drag_grip() -> Result<(), String> {
    let Some((x, y)) = cursor() else {
        return Err("where the cursor is cannot be had".into());
    };
    let at = POINT { x, y };
    // SAFETY: a plain call.
    let grip = unsafe { WindowFromPoint(at) };
    if class_of(grip) != dnd::GRIP_CLASS
        || window_level(grip).is_none_or(turn::raised)
        || !runs_floe(grip)
    {
        return Err("the cursor is not on its window for that".into());
    }
    let mut below = grip;
    // As many as there may be, should they change places all the while.
    for _ in 0..4096 {
        let mut r = RECT::default();
        // SAFETY: plain calls; a window that is gone has none below it, and
        // the rectangle is written into a local.
        let there = unsafe {
            below = GetWindow(below, GW_HWNDNEXT);
            if below.is_null() {
                return Ok(());
            }
            // Clicks go through one drawn over the others that wants none.
            let through = WS_EX_LAYERED | WS_EX_TRANSPARENT;
            IsWindowVisible(below) != 0
                && GetWindowLongW(below, GWL_EXSTYLE) as u32 & through != through
                && GetWindowRect(below, &mut r) != 0
                && PtInRect(&r, at) != 0
        };
        if there && window_level(below).is_none_or(turn::raised) {
            let class = class_of(below);
            return Err(format!("a window above its rights is there ({class:?})"));
        }
    }
    Err("the windows there do not stay".into())
}

/// The name of the class of `window`, empty for none.
fn class_of(window: HWND) -> String {
    let mut class = [0u16; 256];
    // SAFETY: fills the buffer, as long as it is said to be.
    let n = unsafe { GetClassNameW(window, class.as_mut_ptr(), class.len() as i32) };
    String::from_utf16_lossy(&class[..n.max(0) as usize])
}

/// Whether the process of `window` runs a program named as Floe is: `floe.exe`
/// once it is installed, and with more in its name as it was downloaded. No
/// proof, as any program may have that name: what that could gain is up to
/// [`on_drag_grip`].
fn runs_floe(window: HWND) -> bool {
    let mut pid = 0u32;
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: plain calls; the handle is closed before returning, and the path
    // is read from the buffer it was written into.
    let read = unsafe {
        GetWindowThreadProcessId(window, &mut pid);
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let read =
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(process);
        read != 0
    };
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    read && turn::named_floe(&path)
}

/// Whether the window in front on the calling thread's desktop drops the
/// user's client's input (see `turn::raised`). No window in front: no.
pub fn front_raised() -> bool {
    front_level().is_some_and(turn::raised)
}

/// The input helper: the window in front on the calling thread's desktop, 0
/// for none or one that is gone by now, and whether the user's Floe could put
/// input in there. With none it could: no key reaches anything then.
pub(crate) fn helper_front() -> (u32, bool) {
    // SAFETY: a plain call.
    let window = unsafe { GetForegroundWindow() };
    let level = window_level(window);
    let own = !level.is_some_and(turn::raised) && thread_desktop().is_some_and(|d| d == "Default");
    // A handle has 32 bits that tell.
    (level.map_or(0, |_| window as usize as u32), own)
}

/// The input helper: the window under the cursor on the calling thread's
/// desktop, as [`helper_front`] has the one in front: buttons and the wheel
/// go there. The window is the one at the top that it is in, its level that
/// of the very one.
pub(crate) fn helper_under() -> (u32, bool) {
    let mut at = POINT { x: 0, y: 0 };
    // SAFETY: the point is written into a local.
    if unsafe { GetCursorPos(&mut at) } == 0 {
        return (0, false);
    }
    // SAFETY: plain calls; a window that is gone has none above it.
    let (hit, top) = unsafe {
        let hit = WindowFromPoint(at);
        (hit, GetAncestor(hit, GA_ROOT))
    };
    let level = window_level(hit);
    let own = !level.is_some_and(turn::raised) && thread_desktop().is_some_and(|d| d == "Default");
    let top = if top.is_null() { hit } else { top };
    (level.map_or(0, |_| top as usize as u32), own)
}

/// Whether the window in front on the calling thread's desktop, or the one
/// under the cursor, drops the user's client's input (see `turn::dropped`):
/// keys go to the one, clicks and the wheel to the other.
pub fn input_raised() -> bool {
    turn::dropped(front_level(), under_cursor_level())
}

/// What the turns take of [`input_raised`].
static STEADY: Mutex<turn::Steady> = Mutex::new(turn::Steady::new());

/// Looks at [`input_raised`] while the helper takes all of the client's input
/// (see `turn::Steady::helped`). Logs nothing: nothing changes by it.
fn look_raised() {
    let raised = input_raised();
    let held = raised && button_held() && !front_raised();
    let mut steady = STEADY.lock().unwrap_or_else(|e| e.into_inner());
    steady.helped(raised, held, Instant::now());
}

/// Whether the last look saw another state than the one taken: it is looked
/// at again soon.
fn raised_changing() -> bool {
    let steady = STEADY.lock().unwrap_or_else(|e| e.into_inner());
    steady.changing()
}

/// [`input_raised`] as the turns take it (see `turn::Steady`), the same
/// in both sides. Logs each change it takes, and with `FLOE_LOG=debug`
/// each one it does not take yet, with the windows it saw.
fn steady_raised() -> bool {
    let raised = input_raised();
    let mut steady = STEADY.lock().unwrap_or_else(|e| e.into_inner());
    let (before, changing) = (steady.raised(), steady.changing());
    // While a mouse button is held (a drag, a stroke) the turn stays: the
    // side taking it over would start with the button let go of, and the
    // drag would drop. The change is taken once the buttons are up. Not
    // with a window above the user's level in front: the user's Floe then
    // reads no button held (the state of a higher process is hidden from
    // it) while the helper reads it held, so each would wait for the other
    // and the input would go nowhere; and the user's Floe could not put the
    // release in anyway. Both sides see that window in front alike, and the
    // helper takes the turn, button and all.
    if button_held() && !front_raised() {
        return steady.held(Instant::now());
    }
    let taken = steady.step(raised, Instant::now());
    if taken != before {
        proto::logln!(
            "{} client: a window above the user's integrity level {} the front or the cursor \
             ({})",
            crate::APP,
            if taken { "came to" } else { "left" },
            input_words()
        );
    } else if steady.changing() && !changing && proto::status::verbose() {
        proto::logln!(
            "{} client: a window above the user's integrity level {} the front or the cursor, \
             not taken until it holds for {} ms ({})",
            crate::APP,
            if raised { "came to" } else { "left" },
            turn::STEADY.as_millis(),
            input_words()
        );
    }
    taken
}

/// Whether a mouse button is down on the input desktop, as Windows has it
/// (Floe's own injected presses included).
pub(crate) fn button_held() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };
    // SAFETY: plain calls; the high bit is "down now".
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
        .into_iter()
        .any(|k| unsafe { GetAsyncKeyState(k as i32) } < 0)
}

/// Where the cursor is from the virtual desktop's top left corner, as the
/// server's positions are, and whether a mouse button is down (see
/// `drag_out::System::local`). A button is not seen down while a window
/// above the user's integrity level is in front.
pub(crate) fn cursor_here() -> Option<((i32, i32), bool)> {
    let mut at = POINT { x: 0, y: 0 };
    // SAFETY: plain calls; the point is written into a local.
    let (known, x, y) = unsafe {
        (
            GetCursorPos(&mut at) != 0,
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        )
    };
    known.then(|| ((at.x - x, at.y - y), button_held()))
}

/// The window in front and the one under the cursor, with their process
/// and its integrity level, for the log.
fn input_words() -> String {
    fn words(window: HWND) -> String {
        if window.is_null() {
            return "none".into();
        }
        let mut pid = 0u32;
        // SAFETY: a plain call.
        unsafe { GetWindowThreadProcessId(window, &mut pid) };
        match level_of(pid) {
            Some(level) => format!("pid {pid} at {level:#x}"),
            None => format!("pid {pid}, level not readable"),
        }
    }
    let mut at = POINT { x: 0, y: 0 };
    // SAFETY: plain calls; the point is written into a local.
    let under = if unsafe { GetCursorPos(&mut at) } != 0 {
        unsafe { WindowFromPoint(at) }
    } else {
        std::ptr::null_mut()
    };
    format!(
        "in front: {}, under the cursor: {}",
        words(unsafe { GetForegroundWindow() }),
        words(under)
    )
}

/// The session this process is in.
fn own_session() -> Option<u32> {
    let mut mine = 0u32;
    // SAFETY: plain calls.
    let known = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut mine) } != 0;
    known.then_some(mine)
}

/// Whether this process is in the session at the console.
pub(crate) fn on_console() -> bool {
    // SAFETY: a plain call.
    own_session().is_some_and(|mine| mine == unsafe { WTSGetActiveConsoleSessionId() })
}

/// The input helper: the last sign-in to this session.
static SIGN_IN: Mutex<turn::SignIn> = Mutex::new(turn::SignIn::new());

/// The input helper: whether it keeps the turn on `desktop`, which gets the
/// input, as somebody just signed in whose Floe is yet to start (see
/// [`turn::SignIn`]).
fn signs_in(desktop: Option<&str>) -> bool {
    let mut sign_in = SIGN_IN.lock().unwrap_or_else(|e| e.into_inner());
    sign_in.keeps(desktop, Instant::now(), signed, || {
        let starts = starts_floe();
        proto::logln!(
            "{} client: somebody signed in, whose Floe {}",
            crate::APP,
            if starts {
                format!(
                    "starts at login: injecting for up to {} s until it is there",
                    turn::SIGNED_IN_WAIT.as_secs()
                )
            } else {
                "does not start at login: leaving the user's desktop".into()
            }
        );
        starts
    })
}

/// Who is signed in to this session.
fn signed() -> Option<turn::Signed> {
    let info = session_info()?;
    if info.UserName[0] == 0 {
        return Some(turn::Signed::Nobody);
    }
    // In 100 ns; both by the same clock.
    let ago = info.CurrentTime.saturating_sub(info.LogonTime).max(0) as u64;
    Some(turn::Signed::In {
        ago: Duration::from_micros(ago / 10),
        locked: turn::locked(Some(info.SessionFlags as u32)) == Some(true),
    })
}

/// The registry key of the user signed in to this session, in `HKEY_USERS`.
/// Only SYSTEM may ask.
fn users_key() -> Option<String> {
    let mut token = std::ptr::null_mut();
    // SAFETY: the token is closed; the user is read from the buffer it was
    // written into, whose alignment fits it, and its SID points into that
    // buffer; Windows allocates the string, which ends with a zero and is freed
    // here.
    unsafe {
        if WTSQueryUserToken(own_session()?, &mut token) == 0 {
            return None;
        }
        let mut buf = [0u64; 16];
        let mut needed = 0u32;
        let read = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut needed,
        ) != 0;
        CloseHandle(token);
        let mut text: *mut u16 = std::ptr::null_mut();
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        if !read || ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return None;
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Some(sid)
    }
}

/// Whether the Floe of the user signed in to this session starts at login: the
/// value `floe install` makes is there, and was not turned off in Task Manager
/// or Settings. What it would run is not looked at.
fn starts_floe() -> bool {
    const IN: &str = r"Software\Microsoft\Windows\CurrentVersion";
    let Some(user) = users_key() else {
        return false;
    };
    let value = |key: &str, types: u32, data: &mut [u8]| {
        let key = wide(&format!(r"{user}\{IN}\{key}"));
        let name = wide("Floe");
        let mut len = data.len() as u32;
        let to = match data.is_empty() {
            true => (std::ptr::null_mut(), std::ptr::null_mut()),
            false => (data.as_mut_ptr(), &raw mut len),
        };
        // SAFETY: the strings end with a zero, and the buffer, if there is one,
        // is as long as said.
        let got = unsafe {
            RegGetValueW(
                HKEY_USERS,
                key.as_ptr(),
                name.as_ptr(),
                types,
                std::ptr::null_mut(),
                to.0.cast(),
                to.1,
            )
        };
        (got == 0).then_some(len as usize)
    };
    let text = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let mut approved = [0u8; 64];
    value("Run", text, &mut []).is_some()
        && !value(
            r"Explorer\StartupApproved\Run",
            RRF_RT_REG_BINARY,
            &mut approved,
        )
        .is_some_and(|len| turn::startup_off(&approved[..len]))
}

/// What is known of the lock of this session.
static LOCK: turn::Lock = turn::Lock::new();

/// Whether this session is locked, with the input on `desktop`; `None` on
/// another than the user's, and when Windows does not say.
fn session_locked(desktop: Option<&str>) -> Option<bool> {
    session_locked_within(desktop, None)
}

/// [`session_locked`], by what Windows said no longer ago than `within`.
fn session_locked_within(desktop: Option<&str>, within: Option<Duration>) -> Option<bool> {
    let told = turns().heard.told;
    LOCK.locked(desktop, told, within, ask_locked)
}

/// [`session_locked_within`] for the desktop that gets the input, which is
/// looked at only when it may have switched: the main loop asks often, and
/// looks at that one with the turn all the same ([`desktop_now`]).
fn locked_here(within: Option<Duration>) -> Option<bool> {
    let told = turns().heard.told;
    LOCK.known(told, within)
        .or_else(|| session_locked_within(input_desktop().as_deref(), within))
}

/// How old what is known of the lock may be for the word of the input helper
/// that the user's own has the input, while the cursor is here: asked that
/// often, by the thread that puts nothing in.
const LOCK_SURE: Duration = Duration::from_secs(1);

/// [`session_locked`] as Windows has it now. Measured: a millisecond.
fn ask_locked() -> Option<bool> {
    turn::locked(session_info().map(|i| i.SessionFlags as u32))
}

/// What Windows has of this session now.
fn session_info() -> Option<WTSINFOEX_LEVEL1_W> {
    let mut buf: *mut u16 = std::ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: Windows allocates the buffer, read as the structure it holds
    // when long enough and of the level that has the flags, and freed here.
    unsafe {
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buf,
            &mut len,
        ) == 0
            || buf.is_null()
        {
            return None;
        }
        let info = (len as usize >= size_of::<WTSINFOEXW>())
            .then(|| buf.cast::<WTSINFOEXW>().read_unaligned())
            .filter(|i| i.Level == 1)
            .map(|i| i.Data.WTSInfoExLevel1);
        WTSFreeMemory(buf.cast());
        info
    }
}

/// Whether this session is used from another computer (see
/// `proto::remote`): `SM_REMOTESESSION`, or a client protocol other than
/// the console's.
pub(crate) fn remote_session() -> bool {
    // SAFETY: a plain call.
    let metric = unsafe { GetSystemMetrics(SM_REMOTESESSION) };
    let mut buf: *mut u16 = std::ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: Windows allocates the buffer, read as the USHORT it holds when
    // long enough, and freed here.
    let protocol = unsafe {
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSClientProtocolType,
            &mut buf,
            &mut len,
        ) == 0
            || buf.is_null()
        {
            None
        } else {
            let p = (len as usize >= size_of::<u16>()).then(|| *buf);
            WTSFreeMemory(buf.cast());
            p
        }
    };
    proto::remote::windows(metric, protocol)
}

/// The state of the input helper's service (`SERVICE_RUNNING` and so on)
/// and the id of its process (0 while none runs), or why it cannot be
/// read. Any user may ask.
fn service_state() -> Result<(u32, u32), String> {
    let name = wide(SERVICE);
    // SAFETY: the handles are closed before returning; the status is
    // written into a local as long as said.
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(format!(
                "the service manager: {}",
                std::io::Error::last_os_error()
            ));
        }
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS);
        let state = if svc.is_null() {
            Err(std::io::Error::last_os_error().to_string())
        } else {
            let mut st: SERVICE_STATUS_PROCESS = std::mem::zeroed();
            let mut needed = 0u32;
            let ok = QueryServiceStatusEx(
                svc,
                SC_STATUS_PROCESS_INFO,
                (&raw mut st).cast(),
                std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            ) != 0;
            let state = if ok {
                Ok((st.dwCurrentState, st.dwProcessId))
            } else {
                Err(std::io::Error::last_os_error().to_string())
            };
            CloseServiceHandle(svc);
            state
        };
        CloseServiceHandle(scm);
        state
    }
}

/// Whether the input helper's service runs. Any user may ask.
pub fn service_running() -> bool {
    service_state().is_ok_and(|(state, _)| state == SERVICE_RUNNING)
}

/// What `state` (see [`service_state`]) is, in words.
fn service_words(state: &Result<(u32, u32), String>) -> String {
    match state {
        Ok((SERVICE_RUNNING, pid)) => format!("runs (process {pid})"),
        Ok((SERVICE_STOPPED, _)) => "is stopped".into(),
        Ok((SERVICE_START_PENDING, _)) => "is starting".into(),
        Ok((SERVICE_STOP_PENDING, _)) => "is stopping".into(),
        Ok((s, _)) => format!("is in state {s}"),
        Err(e) => format!("cannot be read ({e})"),
    }
}

/// The state of the input helper's service and its process id, or why it
/// cannot be read.
type ServiceState = Result<(u32, u32), String>;

/// Whether the input helper's service runs, as this side last looked:
/// both sides look the same way, so that they take turns only while it
/// runs (see `turn`). The helper looks for its own service: the process
/// it first saw running (see `turn::own_service`). Logs each change.
struct ServiceSeen {
    /// When the service was looked at, and what it was then. Not held while
    /// looking or logging: the motion thread asks too.
    seen: Mutex<Option<(Instant, ServiceState)>>,
    /// For the helper: whether the service it looks for is its own, and
    /// the id of that one's process once seen.
    own: Option<Mutex<Option<u32>>>,
}

impl ServiceSeen {
    fn new(own: bool) -> ServiceSeen {
        ServiceSeen {
            seen: Mutex::new(None),
            own: own.then(|| Mutex::new(None)),
        }
    }

    /// What the service is: as last seen, or as `look` finds it when that
    /// was [`SERVICE_CHECK_EVERY`] ago.
    fn state(&self, look: impl FnOnce() -> ServiceState) -> ServiceState {
        let seen = || self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, state)) = &*seen()
            && at.elapsed() < SERVICE_CHECK_EVERY
        {
            return state.clone();
        }
        let asked = Instant::now();
        let state = look();
        let changed = {
            let mut s = seen();
            // Another thread that looked later knows better.
            if s.as_ref().is_some_and(|(at, _)| *at > asked) {
                return state;
            }
            let changed = s.as_ref().is_none_or(|(_, was)| *was != state);
            *s = Some((asked, state.clone()));
            changed
        };
        if changed {
            proto::logln!(
                "{} client: the input helper's service {}",
                crate::APP,
                service_words(&state)
            );
        }
        state
    }

    fn running(&self) -> bool {
        let state = self.state(service_state);
        let (running, pid) = match state {
            Ok((state, pid)) => (state == SERVICE_RUNNING, pid),
            Err(_) => (false, 0),
        };
        let Some(own) = &self.own else {
            return running;
        };
        let (mine, own) = {
            let mut own = own.lock().unwrap_or_else(|e| e.into_inner());
            (turn::own_service(running, pid, &mut own), *own)
        };
        if running && !mine {
            log_other_service(own.unwrap_or_default(), pid);
        }
        mine
    }
}

/// Says once per process id that another service process than the one
/// that started this helper runs.
fn log_other_service(own: u32, other: u32) {
    static TOLD: Mutex<u32> = Mutex::new(0);
    let told = std::mem::replace(&mut *TOLD.lock().unwrap_or_else(|e| e.into_inner()), other);
    if told == other {
        return;
    }
    proto::logln!(
        "{} client: the input helper's service runs as another process ({other}) than the \
         one that started this helper ({own}): leaving the turns to the helper it started",
        crate::APP
    );
}

/// The user's client's turn: always without the service, else while the
/// user's desktop gets the input in this session and no window in front
/// there or under the cursor drops this client's input.
pub(crate) struct UserTurn {
    service: ServiceSeen,
}

impl UserTurn {
    pub(crate) fn new() -> UserTurn {
        UserTurn {
            service: ServiceSeen::new(false),
        }
    }
}

impl Turn for UserTurn {
    fn mine(&self) -> bool {
        let service = self.service.running();
        if !service {
            return true;
        }
        let desktop = input_desktop();
        turn::mine(
            Who::User { service },
            desktop.as_deref(),
            steady_raised() || session_locked(desktop.as_deref()) == Some(true),
            on_console(),
        )
    }

    fn mine_helped(&self) -> bool {
        look_raised();
        turn::mine_helped(
            Who::User {
                service: self.service.running(),
            },
            desktop_now().as_deref(),
            on_console(),
        )
    }

    fn stays(&self) -> bool {
        turn::stays(
            Who::User {
                service: self.service.running(),
            },
            on_console(),
        )
    }

    fn own_front(&self) -> Option<Instant> {
        // Not where nothing tells of a change.
        if FRONTS.load(Ordering::Acquire) == 0 {
            return None;
        }
        let front = look_front(Came::Nothing);
        let own = front.own && locked_here(None) == Some(false);
        own.then_some(front.only)
    }

    fn front_changes(&self) -> u32 {
        CAME.load(Ordering::Acquire)
    }

    /// Not seen while an administrator's window is in front or another desktop
    /// has the input ([`cursor_here`]).
    fn button_held(&self) -> bool {
        button_held()
    }

    fn changes(&self) -> bool {
        self.service.running()
    }

    fn quiet(&self) -> bool {
        turns().heard.quiet(Instant::now()) && !raised_changing()
    }
}

/// The input helper's turn: while the service that started it runs and
/// another desktop
/// than the user's, or a window in front on the user's or under the cursor
/// there that drops the user's client's input, gets the input in the
/// session at the console; and there until the user's Floe has started after a
/// sign-in ([`turn::SignIn`]).
pub(crate) struct AgentTurn {
    service: ServiceSeen,
    opens: Mutex<Opens>,
}

impl AgentTurn {
    pub(crate) fn new() -> AgentTurn {
        AgentTurn {
            service: ServiceSeen::new(true),
            opens: Mutex::default(),
        }
    }
}

impl Turn for AgentTurn {
    fn mine(&self) -> bool {
        let service = self.service.running();
        if !service {
            return false;
        }
        let desktop = input_desktop();
        let signs_in = signs_in(desktop.as_deref());
        turn::mine(
            Who::Agent { service },
            desktop.as_deref(),
            steady_raised() || session_locked(desktop.as_deref()) == Some(true) || signs_in,
            on_console(),
        )
    }

    fn mine_helped(&self) -> bool {
        // The server has both sides: the user's Floe is there.
        SIGN_IN.lock().unwrap_or_else(|e| e.into_inner()).came();
        // As the user's Floe does, for the two to take turns again alike.
        look_raised();
        let desktop = desktop_now().filter(|_| REACHED.load(Ordering::Acquire));
        let opens = self
            .opens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .step(desktop.is_some(), Instant::now());
        turn::mine_helped(
            Who::Agent {
                service: self.service.running(),
            },
            desktop.as_deref().or(opens.then_some("")),
            on_console(),
        )
    }

    fn stays(&self) -> bool {
        turn::stays(
            Who::Agent {
                service: self.service.running(),
            },
            on_console(),
        )
    }

    fn own(&self, watched: bool) -> Option<(bool, bool)> {
        // The switches the last look knew of: a UAC prompt that came and
        // went since is one of them, though the user's desktop has the input
        // again.
        static KNOWN: AtomicU64 = AtomicU64::new(u64::MAX);
        let switches = switches();
        let all_along = KNOWN.swap(switches, Ordering::AcqRel) == switches;
        // What the lock screen shows first is on the user's desktop, in a
        // window no higher than the user's own: what is typed there is of the
        // password.
        let within = watched.then_some(LOCK_SURE);
        // What is in front and under the cursor only when it may have changed:
        // this is asked ten times a second.
        static RAISED: Mutex<turn::Looked<Scene>> = Mutex::new(turn::Looked::new());
        let clear = || {
            let mut looked = RAISED.lock().unwrap_or_else(|e| e.into_inner());
            match scene() {
                Some(s) => looked.find(s, watched, Instant::now(), || !input_raised()),
                None => !input_raised(),
            }
        };
        let now = on_console() && locked_here(within) == Some(false) && clear();
        Some((now, all_along))
    }

    fn quiet(&self) -> bool {
        // One that does not open for a moment is looked at until it does, or
        // has not for long enough.
        turns().heard.quiet(Instant::now()) && REACHED.load(Ordering::Acquire) && !raised_changing()
    }
}

/// What the main loop is told of the turns.
struct Turns {
    heard: Heard,
    /// To the main loop, for [`Event::Look`].
    events: Option<Sender<Event>>,
}

static TURNS: Mutex<Turns> = Mutex::new(Turns {
    heard: Heard {
        told: false,
        at: None,
    },
    events: None,
});

fn turns() -> MutexGuard<'static, Turns> {
    TURNS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The input desktop switched, or opens or does not: the main loop looks at
/// once whose turn it is, and often for a while.
fn stir() {
    let mut t = turns();
    t.heard.at = Some(Instant::now());
    if let Some(events) = &t.events {
        let _ = events.send(Event::Look);
    }
}

/// Has the main loop that takes `events` hear of what may change the turn.
/// The user's client, not the helper (`agent`), which watches them already
/// ([`watch_switches`]), starts to watch the switches of the input desktop.
pub(crate) fn tell_turns(events: Sender<Event>, agent: bool) {
    turns().events = Some(events);
    stir();
    static WATCHING: Once = Once::new();
    if !agent {
        WATCHING.call_once(|| watch_with(on_user_switch, Some(on_front)));
    }
}

/// Counts the switches of the input desktop, heard of ([`watch_switches`])
/// or seen by a thread that looked.
static SWITCHES: AtomicU64 = AtomicU64::new(0);
/// When the last of them was.
static SWITCHED: Mutex<Option<Instant>> = Mutex::new(None);

fn switched() {
    *SWITCHED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    SWITCHES.fetch_add(1, Ordering::AcqRel);
    LOCK.switched();
}

/// The switches of the input desktop so far.
pub(crate) fn switches() -> u64 {
    SWITCHES.load(Ordering::Acquire)
}

/// When the input desktop last switched.
pub(crate) fn switched_at() -> Option<Instant> {
    *SWITCHED.lock().unwrap_or_else(|e| e.into_inner())
}

type WinEventProc =
    unsafe extern "system" fn(*mut core::ffi::c_void, u32, HWND, i32, i32, u32, u32);

// In a feature of `windows-sys` not used otherwise.
#[link(name = "user32")]
unsafe extern "system" {
    fn SetWinEventHook(
        first: u32,
        last: u32,
        module: *mut core::ffi::c_void,
        proc: Option<WinEventProc>,
        process: u32,
        thread: u32,
        flags: u32,
    ) -> *mut core::ffi::c_void;
}

const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
const EVENT_SYSTEM_DESKTOPSWITCH: u32 = 0x0020;
const WINEVENT_OUTOFCONTEXT: u32 = 0;

unsafe extern "system" fn on_switch(
    _: *mut core::ffi::c_void,
    _: u32,
    _: HWND,
    _: i32,
    _: i32,
    _: u32,
    at: u32,
) {
    lock_came().came(at, 0, false);
    switched();
    stir();
}

/// The input helper: how often Windows told of another window in front.
static FRONTS_THERE: AtomicU32 = AtomicU32::new(0);

/// The injecting thread is to look at that one, and did not yet: should this
/// helper be killed, the next one knows since when it is there.
static TO_NOTE: AtomicBool = AtomicBool::new(false);

/// What the windows in front and under the cursor are as they were by:
/// the switches of the desktop, the windows that came to the front, the one
/// there now, and the last input, which may have moved the cursor.
pub(crate) type Scene = (u64, u32, usize, Option<u32>);

/// That of now; `None` where nothing tells of the switches or the windows.
pub(crate) fn scene() -> Option<Scene> {
    let told = turns().heard.told && FRONTS.load(Ordering::Acquire) != 0;
    // SAFETY: a plain call.
    let window = || unsafe { GetForegroundWindow() } as usize;
    // One that comes from now on is told again.
    TO_NOTE.swap(false, Ordering::AcqRel);
    told.then(|| {
        let fronts = FRONTS_THERE.load(Ordering::Acquire);
        (switches(), fronts, window(), crate::win::last_input())
    })
}

/// The input helper: what came to the front, for [`other_came`].
static CAME_THERE: Mutex<winmap::Came> = Mutex::new(winmap::Came::new());

fn lock_came() -> std::sync::MutexGuard<'static, winmap::Came> {
    CAME_THERE.lock().unwrap_or_else(|e| e.into_inner())
}

unsafe extern "system" fn on_helper_front(
    _: *mut core::ffi::c_void,
    _: u32,
    window: HWND,
    _: i32,
    _: i32,
    _: u32,
    at: u32,
) {
    FRONTS_THERE.fetch_add(1, Ordering::AcqRel);
    // One that is gone again is not known: not the user's own.
    let own = window_level(window).is_some_and(|l| !turn::raised(l));
    lock_came().came(at, window as usize as u32, own);
    if !TO_NOTE.swap(true, Ordering::AcqRel)
        && let Some(events) = &turns().events
    {
        let _ = events.send(Event::Look);
    }
}

/// How long the injecting thread of a helper that was held up waits to be
/// told what came meanwhile.
const CAME_WAIT: Duration = Duration::from_millis(100);

/// The input helper, held up since it looked at `at`, with `was` in front:
/// whether another window or desktop came meanwhile, be it gone again; also
/// when that is not known.
pub(crate) fn other_came(at: u32, was: (u32, bool)) -> bool {
    // Windows told of it by now, but this process had no time to hear of it.
    front_there(CAME_WAIT).is_none() || lock_came().other_since(at, was)
}

/// [`on_switch`] in the user's client, whose injection does not go by them.
unsafe extern "system" fn on_user_switch(
    _: *mut core::ffi::c_void,
    _: u32,
    _: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    LOCK.switched();
    look_front(Came::Other);
    stir();
    if let Some(events) = &turns().events {
        let _ = events.send(Event::Look);
    }
}

/// The user's Floe: the window in front, as last seen or heard of.
#[derive(Clone, Copy)]
struct Front {
    window: usize,
    /// It is the user's own: not an administrator's, nor none.
    own: bool,
    since: Instant,
    /// Since when only the user's own were in front on the user's desktop
    /// and no other desktop came between.
    only: Instant,
}

static FRONT: Mutex<Option<Front>> = Mutex::new(None);
/// How often another window, or another desktop, came to the front there.
static CAME: AtomicU32 = AtomicU32::new(0);
/// The thread that is told of the windows that come to the front.
static FRONTS: AtomicU32 = AtomicU32::new(0);

/// What is known to have come to the front since it was looked last.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Came {
    Nothing,
    /// A window of the user's own, be it the same again.
    Own,
    /// Another desktop, or a window that is not, or not known to be.
    Other,
}

/// Looks what is in front.
fn look_front(came: Came) -> Front {
    // SAFETY: a plain call.
    let window = unsafe { GetForegroundWindow() };
    let own = window_level(window).is_some_and(|l| !turn::raised(l));
    let mut front = FRONT.lock().unwrap_or_else(|e| e.into_inner());
    let window = window as usize;
    let same = |f: &Front| came == Came::Nothing && f.window == window && f.own == own;
    if let Some(f) = front.filter(same) {
        return f;
    }
    if came == Came::Other || front.is_none_or(|f| f.window != window) {
        CAME.fetch_add(1, Ordering::AcqRel);
    }
    let now = Instant::now();
    let only = front
        .filter(|f| f.own && own && came != Came::Other)
        .map_or(now, |f| f.only);
    *front.insert(Front {
        window,
        own,
        since: now,
        only,
    })
}

unsafe extern "system" fn on_front(
    _: *mut core::ffi::c_void,
    _: u32,
    window: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    let told = |f: Front| f.own.then_some(f.only);
    let was = *FRONT.lock().unwrap_or_else(|e| e.into_inner());
    let came_before = CAME.load(Ordering::Acquire);
    // The one it came with may be behind another again.
    let came = match window_level(window).is_some_and(|l| !turn::raised(l)) {
        true => Came::Own,
        false => Came::Other,
    };
    // The turn does not change with it: only the one who told of it looks.
    // Also as one that is not the user's own came in place of another: the
    // server is told again ([`Turn::front_changes`]).
    let now = look_front(came);
    if (told(now) != was.and_then(told) || CAME.load(Ordering::Acquire) != came_before)
        && let Some(events) = &turns().events
    {
        let _ = events.send(Event::Look);
    }
}

/// Asks the thread of [`FRONTS`], with a `Sender<Front>` it takes.
const ASK_FRONT: u32 = WM_APP + 1;
/// How long that may take.
const FRONT_WAIT: Duration = Duration::from_millis(20);

/// For how long the window in front on the user's desktop has been; `None`
/// for one that is not the user's own, or under the cursor, and when that is
/// not known.
pub(crate) fn own_front() -> Option<OwnFront> {
    let front = front_there(FRONT_WAIT).filter(|f| f.own)?;
    let here = session_locked(input_desktop().as_deref()) == Some(false);
    (here && !input_raised()).then(|| OwnFront {
        one: front.since.elapsed(),
        only: front.only.elapsed(),
    })
}

/// What is in front, by the thread that is told of it, after all that it was
/// told of before; `None` when it does not answer within `wait`.
fn front_there(wait: Duration) -> Option<Front> {
    let thread = FRONTS.load(Ordering::Acquire);
    let (tx, rx) = mpsc::channel::<Front>();
    let tx = Box::into_raw(Box::new(tx));
    // SAFETY: the thread takes the box, unless it was not sent there.
    unsafe {
        if thread == 0 || PostThreadMessageW(thread, ASK_FRONT, 0, tx as LPARAM) == 0 {
            drop(Box::from_raw(tx));
            return None;
        }
    }
    rx.recv_timeout(wait).ok()
}

/// Answers [`own_front`] on its thread, after all that came before.
fn answer_front(msg: &MSG) {
    let mut asked = vec![msg.lParam];
    // SAFETY: as in `watch_with`; each box was sent here by `own_front`.
    unsafe {
        let mut next: MSG = std::mem::zeroed();
        while PeekMessageW(&mut next, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            if next.hwnd.is_null() && next.message == ASK_FRONT {
                asked.push(next.lParam);
            } else {
                DispatchMessageW(&next);
            }
        }
        let front = look_front(Came::Nothing);
        for tx in asked {
            let _ = Box::from_raw(tx as *mut Sender<Front>).send(front);
        }
    }
}

/// The input helper: hears of switches of the input desktop as Windows
/// tells them, on a thread of its own, whose messages hold no injection up.
/// The injecting thread looks now and then all the same.
pub(crate) fn watch_switches() {
    watch_with(on_switch, Some(on_helper_front));
}

/// `fronts`: told of the windows that come to the front.
fn watch_with(told: WinEventProc, fronts: Option<WinEventProc>) {
    let spawned = std::thread::Builder::new()
        .name("desktops".into())
        .spawn(move || {
            // SAFETY: the hook's procedure lives as long as the program, and
            // this thread takes the messages it comes with.
            unsafe {
                let hook = SetWinEventHook(
                    EVENT_SYSTEM_DESKTOPSWITCH,
                    EVENT_SYSTEM_DESKTOPSWITCH,
                    std::ptr::null_mut(),
                    Some(told),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                );
                if hook.is_null() {
                    proto::logln!(
                        "{} client: not told of desktop switches ({}): looking for them now \
                         and then",
                        crate::APP,
                        std::io::Error::last_os_error()
                    );
                    return;
                }
                turns().heard.told = true;
                let mut msg: MSG = std::mem::zeroed();
                // Without it nobody is answered: what is in front is not known.
                let hears = fronts.is_some_and(|told| {
                    !SetWinEventHook(
                        EVENT_SYSTEM_FOREGROUND,
                        EVENT_SYSTEM_FOREGROUND,
                        std::ptr::null_mut(),
                        Some(told),
                        0,
                        0,
                        WINEVENT_OUTOFCONTEXT,
                    )
                    .is_null()
                });
                if hears {
                    look_front(Came::Other);
                    // Has the thread get a queue, for what is posted to it.
                    PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
                    FRONTS.store(GetCurrentThreadId(), Ordering::Release);
                }
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    if msg.hwnd.is_null() && msg.message == ASK_FRONT {
                        answer_front(&msg);
                    } else {
                        DispatchMessageW(&msg);
                    }
                }
            }
        });
    if let Err(e) = spawned {
        proto::logln!("{} client: not told of desktop switches: {e}", crate::APP);
    }
}

/// Whether the injecting thread that looked last got to the input desktop.
static REACHED: AtomicBool = AtomicBool::new(true);

thread_local! {
    static FOLLOW: RefCell<Follow> = RefCell::new(Follow::new());
}

/// Moves the calling thread of the input helper to the desktop that gets
/// the input; whether it is on it.
pub(crate) fn follow() -> bool {
    FOLLOW.with_borrow_mut(Follow::step)
}

/// [`follow`], looking for another desktop only when `turn::look_due`.
pub(crate) fn follow_heard() -> bool {
    FOLLOW.with_borrow_mut(|f| {
        if turn::look_due(f.seen, switches(), f.on) {
            f.step()
        } else {
            true
        }
    })
}

/// Whether the calling thread moved from one desktop to another since this
/// was last asked.
pub(crate) fn follow_moved() -> bool {
    FOLLOW.with_borrow_mut(|f| std::mem::take(&mut f.moved))
}

/// Whether the desktop the calling thread was last moved to is where the
/// helper injects when the two sides take turns (see [`Follow::injects`]).
pub(crate) fn follow_injects() -> bool {
    FOLLOW.with_borrow_mut(Follow::injects)
}

/// The name of the desktop the calling thread was last moved to.
pub(crate) fn follow_desktop() -> String {
    FOLLOW.with_borrow(|f| f.name.clone())
}

/// The desktop an injecting thread of the input helper is on, kept
/// the one that gets the input: `SendInput` reaches only the desktop of the
/// thread that calls it.
struct Follow {
    name: String,
    /// The switches heard of ([`switches`]) before it last looked.
    seen: u64,
    /// It is on the desktop that got the input then.
    on: bool,
    /// See [`follow_moved`].
    moved: bool,
    /// On the user's desktop: whether the window in front or under the
    /// cursor was last seen dropping the user's client's input.
    raised: bool,
    /// The input desktop could not be opened last time (logged once).
    unopened: bool,
    /// When it last failed to go to the input desktop, while it does.
    failed: Option<Instant>,
    /// The desktop it last failed to move to (logged once).
    unmoved: String,
}

/// The desktops the injecting threads went to, by name, kept open while the
/// program runs: a thread that ends leaves its desktop only as it is gone,
/// and one a thread is on cannot be closed. There are three at most.
static DESKS: Mutex<Vec<(String, usize)>> = Mutex::new(Vec::new());

/// The desktop `name` kept open, `desk` if it is the first of that name and
/// else closed.
fn keep_open(name: &str, desk: HDESK) -> HDESK {
    let mut desks = DESKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, kept)) = desks.iter().find(|(n, _)| n == name) {
        // SAFETY: opened by the caller, not set on any thread.
        unsafe { CloseDesktop(desk) };
        return *kept as HDESK;
    }
    desks.push((name.into(), desk as usize));
    desk
}

/// Moves the calling thread, which has no windows yet, to the desktop that
/// gets the input now, and leaves it there.
pub(crate) fn to_input_desktop() -> bool {
    open_input(GENERIC_ALL).is_some_and(|desk| {
        let desk = keep_open(&name_of(desk).unwrap_or_default(), desk);
        // SAFETY: as in `Follow::to_input`.
        unsafe { SetThreadDesktop(desk) != 0 }
    })
}

impl Follow {
    fn new() -> Follow {
        Follow {
            name: String::new(),
            seen: 0,
            on: false,
            moved: false,
            raised: false,
            unopened: false,
            failed: None,
            unmoved: String::new(),
        }
    }

    /// Moves the calling thread to the input desktop if that changed;
    /// whether it is on it. Logs each move and each failure to move.
    fn step(&mut self) -> bool {
        // Before the look: a switch that comes during it is looked for again.
        let heard = switches();
        if !turn::move_due(self.failed, heard != self.seen, Instant::now()) {
            return false;
        }
        let before = std::mem::take(&mut self.moved);
        self.on = self.to_input();
        self.failed = (!self.on).then(Instant::now);
        if REACHED.swap(self.on, Ordering::AcqRel) != self.on {
            stir();
        }
        let moved = self.moved;
        self.moved |= before;
        if moved && heard == self.seen {
            // Seen first here: the other injecting thread looks too.
            switched();
            self.seen = heard + 1;
        } else {
            self.seen = heard;
        }
        self.on
    }

    fn to_input(&mut self) -> bool {
        let Some(desk) = open_input(GENERIC_ALL) else {
            if !self.unopened {
                self.unopened = true;
                proto::logln!(
                    "{} client: cannot open the input desktop: {} (not injecting until it opens)",
                    crate::APP,
                    std::io::Error::last_os_error()
                );
            }
            return false;
        };
        if self.unopened {
            self.unopened = false;
            proto::logln!("{} client: the input desktop opens again", crate::APP);
        }
        let name = name_of(desk).unwrap_or_default();
        if name == self.name {
            // SAFETY: opened above, not set on any thread.
            unsafe { CloseDesktop(desk) };
            return !self.name.is_empty();
        }
        let desk = keep_open(&name, desk);
        // SAFETY: this thread has no windows or hooks, which would keep it
        // on its desktop.
        if unsafe { SetThreadDesktop(desk) } == 0 {
            if self.unmoved != name {
                proto::logln!(
                    "{} client: cannot move to the desktop {name:?}: {} (tried again every {} ms)",
                    crate::APP,
                    std::io::Error::last_os_error(),
                    turn::MOVE_AGAIN.as_millis()
                );
                self.unmoved = name;
            }
            return false;
        }
        self.unmoved.clear();
        proto::logln!(
            "{} client: on the desktop {name:?} (thread {})",
            crate::APP,
            // SAFETY: a plain call.
            unsafe { GetCurrentThreadId() }
        );
        self.moved = !self.name.is_empty();
        self.name = name;
        self.raised = false;
        !self.name.is_empty()
    }

    /// Whether the desktop the thread is on is where the helper injects when
    /// the two sides take turns: another than the user's, or the user's with
    /// a window in front or under the cursor that drops the user's client's
    /// input, while the session is locked, or after a sign-in until the user's
    /// Floe is there. Logs each such window coming and going.
    fn injects(&mut self) -> bool {
        if self.name.is_empty() {
            return false;
        }
        let signs_in = signs_in(Some(&self.name));
        if !self.name.eq_ignore_ascii_case(turn::USER_DESKTOP) {
            return true;
        }
        let raised = steady_raised() || session_locked(Some(&self.name)) == Some(true);
        if raised != self.raised {
            self.raised = raised;
            if raised {
                proto::logln!(
                    "{} client: a window above the user's integrity level is in front or under \
                     the cursor, or the computer is locked: injecting on the desktop {:?}",
                    crate::APP,
                    self.name
                );
            } else {
                proto::logln!(
                    "{} client: no window above the user's integrity level is in front or under \
                     the cursor any more, nor is the computer locked: leaving the desktop {:?} to \
                     the user's client",
                    crate::APP,
                    self.name
                );
            }
        }
        raised || signs_in
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What was in front before the helper took all of the client's input
    /// does not count once it is gone.
    #[test]
    fn a_side_looks_what_is_in_front_while_the_helper_has_the_input() {
        let (user, agent) = (UserTurn::new(), AgentTurn::new());
        let sides: [&dyn Turn; 2] = [&user, &agent];
        for side in sides {
            let now = input_raised();
            {
                let mut steady = STEADY.lock().unwrap();
                *steady = turn::Steady::new();
                let start = Instant::now() - turn::STEADY * 2;
                steady.step(!now, start);
                steady.step(!now, start + turn::STEADY);
                assert_eq!(steady.raised(), !now);
            }
            // More than two looks only where this computer is busy.
            let taken = (0..100).any(|_| {
                side.mine_helped();
                std::thread::sleep(turn::STEADY);
                STEADY.lock().unwrap().raised() == input_raised()
            });
            assert!(taken, "still {} as before", !now);
        }
    }

    /// The main loop is told once of however many came until they are looked at.
    #[test]
    fn windows_that_come_to_the_front_wake_the_helper_once_until_it_looks() {
        let (tx, rx) = std::sync::mpsc::channel();
        tell_turns(tx, true);
        let came = || {
            (0..300).for_each(|_| {
                let (none, no) = (std::ptr::null_mut(), std::ptr::null_mut());
                // SAFETY: no window is looked up for none.
                unsafe { on_helper_front(none, 0, no, 0, 0, 0, 0) };
            });
            rx.try_iter().count()
        };
        let _ = scene();
        rx.try_iter().for_each(drop);
        assert_eq!(came(), 1);
        assert_eq!(came(), 0);
        let _ = scene();
        assert_eq!(came(), 1);
        turns().events = None;
    }

    /// What is in front is held against the times that Windows tells of.
    #[test]
    fn the_time_of_what_is_in_front_is_that_of_windows_to_the_ms() {
        // SAFETY: a plain call.
        let tick = || unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount() };
        let (start, mut times) = (Instant::now(), std::collections::BTreeSet::new());
        while start.elapsed() < Duration::from_millis(200) {
            let (before, now, after) = (tick(), crate::win::front_time(), tick());
            assert!(now.wrapping_sub(before) < u32::MAX / 2, "{now} {before}");
            // That clock goes on by 15 ms at once, on a busy virtual machine by more.
            assert!(
                after.wrapping_add(1000).wrapping_sub(now) < u32::MAX / 2,
                "{now} {after}"
            );
            times.insert(now);
        }
        assert!(times.len() > 50, "{} times in 200 ms", times.len());
        let (start, mut n) = (Instant::now(), 0);
        while start.elapsed() < Duration::from_millis(50) {
            for _ in 0..100 {
                std::hint::black_box(crate::win::front_time());
            }
            n += 100;
        }
        eprintln!("{} ns each", start.elapsed().as_nanos() / n);
    }

    #[test]
    fn a_process_reads_its_own_integrity_level() {
        // SAFETY: a plain call.
        let level = level_of(unsafe { GetCurrentProcessId() });
        assert!(
            matches!(level, Some(0x1000 | 0x2000 | 0x2100 | 0x3000 | 0x4000)),
            "{level:?}"
        );
    }

    /// Another thread is not kept waiting while one looks at the service.
    #[test]
    fn the_service_is_looked_at_without_the_lock() {
        let s = ServiceSeen::new(false);
        let runs = Ok((SERVICE_RUNNING, 7));
        let looked = s.state(|| {
            assert!(s.seen.try_lock().is_ok(), "held while looking");
            Ok((SERVICE_RUNNING, 7))
        });
        assert_eq!(looked, runs);
        assert_eq!(s.state(|| panic!("looked again at once")), runs);
    }

    /// What a slower look found does not replace what a later one did.
    #[test]
    fn the_later_look_at_the_service_stays() {
        let s = ServiceSeen::new(false);
        s.state(|| {
            std::thread::sleep(Duration::from_millis(5));
            s.state(|| Ok((SERVICE_RUNNING, 7))).unwrap();
            Ok((SERVICE_STOPPED, 0))
        })
        .unwrap();
        assert_eq!(s.state(|| panic!("looked again")), Ok((SERVICE_RUNNING, 7)));
    }

    /// Run by hand with `FLOE_EXPECT_RAISED=0|1` and the window in front
    /// that is to be (or not to be) above the user's integrity level.
    #[test]
    #[ignore]
    fn the_window_in_front_is_raised_as_expected() {
        let expected = std::env::var("FLOE_EXPECT_RAISED").expect("FLOE_EXPECT_RAISED") == "1";
        assert_eq!(front_raised(), expected);
    }
}
