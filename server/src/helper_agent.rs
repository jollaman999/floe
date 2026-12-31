//! The input helper's side of `helper`, on a Windows server: runs in
//! `floe agent` as SYSTEM, on the user's desktop of the session at the
//! console.
//!
//! It keeps a hidden window, tells the server that says hello whether a
//! window above the user's integrity level is in front, puts the cursor
//! where the server asks, and hooks the mouse and keyboard only while that
//! server asks for the input and such a window is in front. While the server
//! asks only for the keys of its combinations (`helper::COMBOS`), it hooks
//! the keyboard alone and hands on those keys alone.
//!
//! Any program of the user can post to the window. A window says hello as
//! the server only when its process runs in the session at the console and
//! its program is this helper's, byte for byte (see [`trusted`]); the
//! others' hellos are dropped, each process told of in the log once
//! ([`helper::Refused`]). The window taken is given a random token
//! (`helper::RAISED`), and only what carries it is followed: a program
//! that posts with the server's window named is not. That keeps out a
//! program that posts from a window of its own. It does not keep out one
//! that starts Floe and puts its code into it: a program of the user can
//! do that, and no check of the helper's tells it apart.

use std::cell::RefCell;
use std::ffi::{OsString, c_void};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::time::Instant;

use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSGetActiveConsoleSessionId,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DispatchMessageW,
    EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND, GetMessageW, GetWindowThreadProcessId,
    HC_ACTION, HHOOK, HWND_MESSAGE, IsWindow, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG, MSGFLT_ALLOW,
    MSLLHOOKSTRUCT, PostMessageW, RegisterClassExW, SMTO_ABORTIFHUNG, SMTO_BLOCK,
    SendMessageTimeoutW, SetCursorPos, SetTimer, SetWindowsHookExW, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT, WM_TIMER, WNDCLASSEXW,
};

use crate::helper::{self, Answer, Refused, Relay, Stop, Stops};
use crate::{crossing, keymap};
use edges::{Edges, To};

mod edges;

/// How often the window in front and the server's window are looked at, in
/// case Windows did not tell of a change (see [`front_changed`]).
const LOOK_EVERY_MS: u32 = 200;
const LOOK_TIMER: usize = 1;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn say(line: &str) {
    proto::logln!("floe agent: {line}");
}

/// What the helper knows, on the thread of its window and hooks.
struct State {
    window: HWND,
    /// Whether a window above the user's integrity level is in front of
    /// the user's desktop, while that gets the input.
    raised_now: Box<dyn Fn() -> bool>,
    /// The server's window, once it said hello.
    server: HWND,
    /// The token given to `server` (see `helper::RAISED`); 0 while there
    /// is none.
    token: usize,
    /// The windows whose hello was refused (see [`trusted`]).
    refused: Refused,
    /// What of the input the server asks for.
    wants: Relay,
    /// How the cursor crosses (`helper::COMBOS`): the keys of it are handed
    /// on without `wants` too.
    combos: u64,
    /// As last told the server.
    raised: bool,
    mouse: HHOOK,
    keys: HHOOK,
    /// Events the server did not answer in time, in a row.
    unanswered: u32,
    /// The times it stopped handing on the input by itself, for the log.
    stops: Stops,
    edges: Edges,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok()?.as_mut().map(f))
}

/// The process of the window `w` and its program, if Windows tells.
fn image_of(w: HWND) -> (u32, Option<PathBuf>) {
    let mut pid = 0u32;
    // SAFETY: plain calls; the handle is closed before returning and the
    // path is read from the buffer it was written into.
    unsafe {
        GetWindowThreadProcessId(w, &mut pid);
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return (pid, None);
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let read =
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
                != 0;
        CloseHandle(process);
        let path = read.then(|| PathBuf::from(OsString::from_wide(&buf[..len as usize])));
        (pid, path)
    }
}

/// What the drive `letter` stands for in this process, as a path of the
/// object manager. Only a name is looked up: the drive is not opened, which
/// `GetDriveTypeW` may do.
fn device_of(letter: char) -> Option<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryDosDeviceW(name: *const u16, target: *mut u16, len: u32) -> u32;
    }
    let name = wide(&format!("{letter}:"));
    let mut buf = [0u16; 1024];
    // SAFETY: the name ends in 0 and lives through the call, which writes
    // at most the length given.
    let n = unsafe { QueryDosDeviceW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    // Several names, each ending in 0: the first is the one in use.
    let first = buf[..n.min(buf.len())].split(|&c| c == 0).next()?;
    (!first.is_empty()).then(|| String::from_utf16_lossy(first))
}

/// The process of the window `w` and its program, for the log.
fn owner_of(w: HWND) -> String {
    match image_of(w) {
        (pid, Some(path)) => format!("process {pid}, {}", path.display()),
        (pid, None) => format!("process {pid}"),
    }
}

/// Whether the window of process `pid`, running the program at `path`,
/// may say hello as the server: its process runs in the session at the
/// console and its program is this helper's, byte for byte (another build
/// or version is not), read only from a local disk ([`helper::may_open`]).
/// Why not, if not.
fn trusted(pid: u32, path: Option<PathBuf>) -> Result<(), String> {
    let mut session = u32::MAX;
    // SAFETY: plain calls; the session is written into a local.
    let console = unsafe { WTSGetActiveConsoleSessionId() };
    if unsafe { ProcessIdToSessionId(pid, &mut session) } == 0 || session != console {
        return Err(format!(
            "process {pid} is not in the session at the console ({console})"
        ));
    }
    let path = path.ok_or_else(|| format!("the program of process {pid} cannot be read"))?;
    helper::may_open(&path, device_of).map_err(|e| format!("process {pid}: {e}"))?;
    let own = proto::exe::current_exe().map_err(|e| format!("this helper's program: {e}"))?;
    match helper::same_program(&path, &own) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "{} (process {pid}) is not this helper's program {}",
            path.display(),
            own.display()
        )),
        Err(e) => Err(format!(
            "cannot compare {} with {}: {e}",
            path.display(),
            own.display()
        )),
    }
}

/// Hooks the mouse and keyboard while the server asks for the input and a
/// window above the user's integrity level is in front; unhooks otherwise.
/// The keyboard alone while it asks for some keys only.
fn apply(s: &mut State) {
    apply_input(s);
    // After the hook that hands on every move is in, before it is out.
    s.edges.watch(
        helper::watches_edges(!s.server.is_null(), s.raised, s.wants).then_some(To {
            server: s.server,
            token: s.token,
        }),
    );
    let want = !s.server.is_null() && s.raised && (s.wants != Relay::Nothing || s.combos != 0);
    if want == !s.keys.is_null() {
        return;
    }
    // SAFETY: plain calls; the hook is this thread's.
    unsafe {
        if want {
            let module = GetModuleHandleW(null());
            s.keys = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0);
            if s.keys.is_null() {
                let e = std::io::Error::last_os_error();
                if s.stops.stopped(Stop::Unhooked, Instant::now()) {
                    say(&format!("cannot hook the keyboard: {e}"));
                }
                s.combos = 0;
            }
            s.unanswered = 0;
        } else {
            UnhookWindowsHookEx(s.keys);
            s.keys = null_mut();
        }
    }
}

/// The part of [`apply`] for the mouse.
fn apply_input(s: &mut State) {
    let want = !s.server.is_null() && s.wants != Relay::Nothing && s.raised;
    let hooked = !s.mouse.is_null();
    if want == hooked {
        return;
    }
    // SAFETY: plain calls; the hooks are this thread's.
    unsafe {
        if want {
            let module = GetModuleHandleW(null());
            s.mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0);
            if s.keys.is_null() {
                s.keys = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0);
            }
            if s.mouse.is_null() || s.keys.is_null() {
                let e = std::io::Error::last_os_error();
                if s.stops.stopped(Stop::Unhooked, Instant::now()) {
                    say(&format!(
                        "cannot hook the mouse and keyboard: {e} (tried again each second, not told again meanwhile)"
                    ));
                }
                for h in [s.mouse, s.keys] {
                    if !h.is_null() {
                        UnhookWindowsHookEx(h);
                    }
                }
                s.mouse = null_mut();
                s.keys = null_mut();
                s.wants = Relay::Nothing;
                s.combos = 0;
            } else {
                if !s.stops.going_on() && s.wants == Relay::All {
                    say(
                        "handing the server the input: a window above the user's integrity level is in front and the cursor is on a client",
                    );
                }
            }
            s.unanswered = 0;
        } else {
            UnhookWindowsHookEx(s.mouse);
            if !s.stops.going_on() {
                say("no longer handing the server the input");
            }
        }
    }
    if !want {
        s.mouse = null_mut();
    }
}

/// Looks at the window in front and at the server's window, and tells the
/// server when the one changed.
fn look(s: &mut State) {
    if !s.server.is_null() && unsafe { IsWindow(s.server) } == 0 {
        say("the server's window is gone");
        s.server = null_mut();
        s.token = 0;
        s.wants = Relay::Nothing;
        s.combos = 0;
    }
    let raised = (s.raised_now)();
    if raised != s.raised {
        s.raised = raised;
        if !s.server.is_null() {
            // SAFETY: a plain call; the window may be gone, which fails it.
            unsafe {
                PostMessageW(
                    s.server,
                    helper::RAISED,
                    raised as WPARAM,
                    s.token as LPARAM,
                )
            };
        }
    }
    apply(s);
    if s.stops.over(Instant::now()) && !s.mouse.is_null() {
        say("handing the server the input again");
    }
}

/// Another window came to the front, or the input went to another desktop
/// or came back: looked at right away. The hooks for these are the desktop's
/// this thread is on, which it never leaves, so they stay in while the input
/// is on another one. Called from the message loop.
unsafe extern "system" fn front_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    with_state(look);
}

/// A random token for the server's window (see `helper::RAISED`), never
/// 0.
fn new_token() -> usize {
    loop {
        let t = clip::files::copy_id() as usize;
        if t != 0 {
            return t;
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let from = wparam as HWND;
    match msg {
        helper::HELLO => {
            with_state(|s| {
                if from.is_null()
                    || unsafe { IsWindow(from) } == 0
                    || s.refused.knows(from as usize)
                {
                    return;
                }
                if from != s.server {
                    let (pid, path) = image_of(from);
                    if let Err(why) = trusted(pid, path) {
                        if s.refused.note(from as usize, pid) {
                            say(&format!(
                                "refused the hello of window {from:?}: {why} (not told again for process {pid})"
                            ));
                        }
                        return;
                    }
                    say(&format!(
                        "a server said hello: window {from:?} of {}",
                        owner_of(from)
                    ));
                    s.server = from;
                    s.token = new_token();
                    s.wants = Relay::Nothing;
                    s.combos = 0;
                }
                // SAFETY: a plain call.
                unsafe {
                    PostMessageW(from, helper::RAISED, s.raised as WPARAM, s.token as LPARAM)
                };
                apply(s);
            });
            0
        }
        helper::RELAY => {
            with_state(|s| {
                if !s.server.is_null() && helper::from_server(s.token, wparam) {
                    s.wants = Relay::from_lparam(lparam);
                    apply(s);
                }
            });
            0
        }
        helper::COMBOS => {
            with_state(|s| {
                if !s.server.is_null() && helper::from_server(s.token, wparam) {
                    s.combos = lparam as u64;
                    apply(s);
                }
            });
            0
        }
        helper::WARP => {
            let ours = with_state(|s| {
                !s.server.is_null() && helper::warps(s.token, wparam, s.raised || (s.raised_now)())
            }) == Some(true);
            if ours {
                let (x, y) = helper::unpack_xy(lparam);
                // SAFETY: a plain call.
                unsafe { SetCursorPos(x, y) };
            }
            0
        }
        helper::RELAY_OFF => {
            with_state(|s| {
                if s.stops.stopped(Stop::Unanswered, Instant::now()) {
                    say(&format!(
                        "the server did not answer {} events in a row: not handing it the input until it asks again (each second, not told again meanwhile)",
                        helper::UNANSWERED_MAX
                    ));
                }
                s.wants = Relay::Nothing;
                s.combos = 0;
                apply(s);
            });
            0
        }
        WM_TIMER if wparam == LOOK_TIMER => {
            with_state(look);
            0
        }
        // SAFETY: the arguments are the window procedure's own.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Sends an event to the server and waits up to `helper::ANSWER_WAIT` for
/// its answer; `None` when there is none (no server, or it did not answer).
fn ask(msg: u32, w: WPARAM, l: LPARAM) -> Option<Answer> {
    let (server, window) = with_state(|s| (s.server, s.window))?;
    if server.is_null() {
        return None;
    }
    let mut result = 0usize;
    // SAFETY: a plain call; the result is written into a local.
    let ok = unsafe {
        SendMessageTimeoutW(
            server,
            msg,
            w,
            l,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            helper::ANSWER_WAIT.as_millis() as u32,
            &mut result,
        )
    } != 0;
    let off = with_state(|s| {
        if ok {
            s.unanswered = 0;
            false
        } else {
            s.unanswered += 1;
            s.unanswered == helper::UNANSWERED_MAX
        }
    }) == Some(true);
    if off {
        // Not from inside the hook: the window takes the hooks out.
        // SAFETY: a plain call.
        unsafe { PostMessageW(window, helper::RELAY_OFF, 0, 0) };
    }
    ok.then(|| Answer::from_lresult(result as isize))
}

/// Does what the server answered, inside the hook: puts the cursor where it
/// says and tells whether the event goes no further.
fn carry_out(a: Option<Answer>) -> bool {
    let Some(a) = a else {
        return false;
    };
    if let Some((x, y)) = a.warp {
        // SAFETY: a plain call.
        unsafe { SetCursorPos(x, y) };
    }
    a.swallow
}

/// Hands each mouse event to the server, but Floe's own (see
/// `helper::ours`).
unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: Windows passes this structure with the hook code.
        let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        if !helper::ours(info.dwExtraInfo) {
            let answer = ask(
                helper::MOUSE,
                helper::pack_mouse(wparam as u32, info.mouseData),
                helper::pack_xy(info.pt.x, info.pt.y),
            );
            if carry_out(answer) {
                return 1;
            }
        }
    }
    // SAFETY: the arguments are the hook's own.
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

/// Whether the key of `info` is to be handed on: each while the server asks
/// for the input, else those of the combinations it named.
fn key_wanted(info: &KBDLLHOOKSTRUCT) -> bool {
    let extended = info.flags & LLKHF_EXTENDED != 0;
    with_state(|s| {
        s.wants == Relay::All
            || keymap::to_evdev(info.vkCode, info.scanCode, extended)
                .is_some_and(|code| crossing::watches(s.combos, code))
    }) == Some(true)
}

/// Hands each key wanted to the server, but Floe's own (see
/// `helper::ours`).
unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: Windows passes this structure with the hook code.
        let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        if !helper::ours(info.dwExtraInfo) && key_wanted(info) {
            let answer = ask(
                helper::KEY,
                helper::pack_key(info.vkCode, info.scanCode),
                helper::pack_key_flags(info.flags, info.time),
            );
            if carry_out(answer) {
                return 1;
            }
        }
    }
    // SAFETY: the arguments are the hook's own.
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

/// Runs the helper until its window's message loop ends. `raised_now`
/// tells whether a window above the user's integrity level is in front of
/// the user's desktop, while that gets the input.
pub fn run(raised_now: impl Fn() -> bool + 'static) -> Result<(), String> {
    crate::win::init_process();
    proto::prio::keep_fine_timer();
    let class = wide(helper::AGENT_CLASS);
    // SAFETY: the class name lives through the calls; the window is this
    // thread's until the process ends.
    let window = unsafe {
        let module = GetModuleHandleW(null());
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: module,
            lpszClassName: class.as_ptr(),
            ..zeroed()
        };
        RegisterClassExW(&wc);
        CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            module,
            null::<c_void>(),
        )
    };
    if window.is_null() {
        return Err(format!(
            "cannot make the helper's window: {}",
            std::io::Error::last_os_error()
        ));
    }
    // The server runs with less than SYSTEM's integrity level: its posts
    // are let through, these alone.
    for m in [helper::HELLO, helper::RELAY, helper::WARP, helper::COMBOS] {
        // SAFETY: a plain call.
        if unsafe { ChangeWindowMessageFilterEx(window, m, MSGFLT_ALLOW, null_mut()) } == 0 {
            return Err(format!(
                "cannot let the server's messages through: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    STATE.with(|s| {
        *s.borrow_mut() = Some(State {
            window,
            raised_now: Box::new(raised_now),
            server: null_mut(),
            token: 0,
            refused: Refused::default(),
            wants: Relay::Nothing,
            combos: 0,
            raised: false,
            mouse: null_mut(),
            keys: null_mut(),
            unanswered: 0,
            stops: Stops::default(),
            edges: Edges::start(),
        })
    });
    let events = [EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_DESKTOPSWITCH].map(|event| {
        // SAFETY: a plain call; the callback runs on this thread, from the
        // message loop below.
        let hook = unsafe {
            SetWinEventHook(
                event,
                event,
                null_mut(),
                Some(front_changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        if hook.is_null() {
            say(&format!(
                "Windows does not tell of event {event:#x}: the window in front is looked at every {LOOK_EVERY_MS} ms"
            ));
        }
        hook
    });
    // SAFETY: plain calls on this thread's window and queue.
    unsafe {
        SetTimer(window, LOOK_TIMER, LOOK_EVERY_MS, None);
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
        for hook in events {
            if !hook.is_null() {
                UnhookWinEvent(hook);
            }
        }
    }
    STATE.with(|s| *s.borrow_mut() = None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS, DPI_AWARENESS_PER_MONITOR_AWARE, GetAwarenessFromDpiAwarenessContext,
        GetThreadDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

    const CHILD: &str = "FLOE_HELPER_AGENT_DPI_CHILD";

    fn awareness() -> DPI_AWARENESS {
        unsafe { GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext()) }
    }

    /// Started only when a window above the user's level came to the front,
    /// the thread that watches the edges had the helper's own wait for it: on
    /// a busy computer the hooks went in two seconds late.
    #[test]
    fn the_edges_thread_runs_before_a_window_is_raised() {
        let (tx, rx) = std::sync::mpsc::channel();
        let helper = std::thread::spawn(move || {
            tx.send(unsafe { GetCurrentThreadId() }).unwrap();
            super::run(|| false)
        });
        let thread = rx.recv().unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        let runs = || super::edges::RUNS.load(std::sync::atomic::Ordering::SeqCst);
        while runs() == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let seen = runs();
        while unsafe { PostThreadMessageW(thread, WM_QUIT, 0, 0) } == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        helper.join().unwrap().unwrap();
        assert_eq!(seen, 1);
    }

    /// Where the server asks for the cursor in physical pixels and the
    /// helper is not DPI aware, Windows scales the `SetCursorPos` of the
    /// helper on a monitor scaled above 100%: the cursor held on a client
    /// went off the anchor and came back to the server at once. In a
    /// process of its own, as the awareness is the whole process's.
    #[test]
    fn the_helper_puts_the_cursor_in_physical_pixels() {
        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .args([
                "helper_agent::tests::helper_child",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
    }

    #[test]
    #[ignore = "run by the_helper_puts_the_cursor_in_physical_pixels"]
    fn helper_child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        if awareness() == DPI_AWARENESS_PER_MONITOR_AWARE {
            // Measured: so from the start in session 0 (over ssh), where
            // nothing is left to tell.
            println!("aware before the helper ran: not looked at here");
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let helper = std::thread::spawn(move || {
            tx.send(unsafe { GetCurrentThreadId() }).unwrap();
            super::run(|| false)
        });
        let thread = rx.recv().unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while awareness() != DPI_AWARENESS_PER_MONITOR_AWARE && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let seen = awareness();
        while unsafe { PostThreadMessageW(thread, WM_QUIT, 0, 0) } == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        helper.join().unwrap().unwrap();
        assert_eq!(seen, DPI_AWARENESS_PER_MONITOR_AWARE);
    }
}
