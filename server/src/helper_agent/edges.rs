//! Tells the server when the mouse gets to the edge of a monitor
//! ([`helper::EDGE`]), on a thread and with a hook of its own.
//!
//! Windows has every move of the mouse wait for a low-level hook. This one
//! only compares the place with the monitor's edges and posts a message there,
//! which waits for nobody, and its thread does nothing else: whatever holds up
//! the helper's other thread (the server's answer, a look at the window in
//! front) does not hold up the mouse. The thread sleeps while the hook is out,
//! and while the mouse rests.

use std::cell::RefCell;
use std::ptr::{null, null_mut};
use std::sync::mpsc;
use std::thread;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, HC_ACTION, HHOOK, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW,
    PostMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_APP,
    WM_MOUSEMOVE, WM_QUIT,
};

use super::say;
use crate::edge::Rect;
use crate::helper::{self, Touch};

/// Posted to the thread: put the hook in, for the server's window in wparam
/// and its token in lparam.
const WM_ON: u32 = WM_APP + 1;
/// Posted to the thread: take the hook out.
const WM_OFF: u32 = WM_APP + 2;

/// The threads started so far.
#[cfg(test)]
pub(super) static RUNS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The server's window, and its token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct To {
    pub server: HWND,
    pub token: usize,
}

/// The thread, and whom it tells.
pub(super) struct Edges {
    /// `None`: it could not be started, and the server's own looks have to
    /// do.
    thread: Option<u32>,
    told: Option<To>,
}

impl Edges {
    /// Starts the thread, and waits for that: to be called before the helper
    /// has anything else to do. A new thread may get its first turn only
    /// seconds later on a busy computer.
    pub fn start() -> Edges {
        let thread = start()
            .map_err(|e| say(&format!("cannot watch the edges of the monitors: {e}")))
            .ok();
        Edges { thread, told: None }
    }

    /// Has the thread tell `to`, or nobody. Does not wait for it.
    pub fn watch(&mut self, to: Option<To>) {
        if to == self.told {
            return;
        }
        let (msg, w, l) = to.map_or((WM_OFF, 0, 0), |to| {
            (WM_ON, to.server as WPARAM, to.token as LPARAM)
        });
        if let Some(id) = self.thread
            // SAFETY: a plain call; the thread lives as long as this.
            && unsafe { PostThreadMessageW(id, msg, w, l) } != 0
        {
            self.told = to;
        }
    }
}

impl Drop for Edges {
    fn drop(&mut self) {
        if let Some(id) = self.thread {
            // SAFETY: a plain call.
            unsafe { PostThreadMessageW(id, WM_QUIT, 0, 0) };
        }
    }
}

struct Watch {
    to: To,
    hook: HHOOK,
    touch: Touch,
}

thread_local! {
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

/// Starts the thread; its number, once it takes messages.
fn start() -> std::io::Result<u32> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("edges".into())
        .spawn(move || run(&tx))?;
    rx.recv()
        .map_err(|_| std::io::Error::other("its thread ended"))
}

fn run(ready: &mpsc::Sender<u32>) {
    // SAFETY: an ordinary message loop on this thread; the hook is taken out
    // on it before it ends.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        #[cfg(test)]
        RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // From here on the thread has a queue.
        PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
        if ready.send(GetCurrentThreadId()).is_err() {
            return;
        }
        let mut told = false;
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            match msg.message {
                WM_ON => {
                    take_out();
                    let to = To {
                        server: msg.wParam as HWND,
                        token: msg.lParam as usize,
                    };
                    let module = GetModuleHandleW(null());
                    let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0);
                    if !hook.is_null() {
                        WATCH.with(|w| {
                            *w.borrow_mut() = Some(Watch {
                                to,
                                hook,
                                touch: Touch::default(),
                            })
                        });
                    } else if !std::mem::replace(&mut told, true) {
                        say(&format!(
                            "cannot hook the mouse for the edges of the monitors: {} (not told again)",
                            std::io::Error::last_os_error()
                        ));
                    }
                }
                WM_OFF => take_out(),
                _ => {}
            }
        }
        take_out();
    }
}

fn take_out() {
    if let Some(w) = WATCH.with(|w| w.borrow_mut().take()) {
        // SAFETY: a hook of this thread.
        unsafe { UnhookWindowsHookEx(w.hook) };
    }
}

/// The monitor at `(x, y)`, or the nearest one.
fn monitor(info: &MSLLHOOKSTRUCT) -> Option<Rect> {
    // SAFETY: plain calls; `mi` has its size set.
    unsafe {
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        let m = MonitorFromPoint(info.pt, MONITOR_DEFAULTTONEAREST);
        (GetMonitorInfoW(m, &mut mi) != 0).then_some(Rect {
            left: mi.rcMonitor.left,
            top: mi.rcMonitor.top,
            right: mi.rcMonitor.right,
            bottom: mi.rcMonitor.bottom,
        })
    }
}

/// Tells the server of a move to an edge; hands on nothing else, and lets
/// everything through.
unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && wparam as u32 == WM_MOUSEMOVE {
        // SAFETY: Windows passes this structure with the hook code.
        let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        if !helper::ours(info.dwExtraInfo) {
            WATCH.with(|w| {
                if let Ok(mut w) = w.try_borrow_mut()
                    && let Some(w) = w.as_mut()
                    && let Some(area) = monitor(info)
                    && let Some((x, y)) = w.touch.moved((info.pt.x, info.pt.y), area)
                {
                    // SAFETY: a plain call; the window may be gone, which
                    // fails it.
                    unsafe {
                        PostMessageW(w.to.server, helper::EDGE, w.to.token, helper::pack_xy(x, y))
                    };
                }
            });
        }
    }
    // SAFETY: the arguments are the hook's own.
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GetSystemMetrics, HWND_MESSAGE, PM_REMOVE, SM_CXSCREEN,
        SM_CYSCREEN,
    };

    use super::*;

    fn put(x: i32, y: i32, flags: u32) {
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: (x * 65535 + (w - 1) / 2) / (w - 1),
                    dy: (y * 65535 + (h - 1) / 2) / (h - 1),
                    mouseData: 0,
                    dwFlags: flags | MOUSEEVENTF_ABSOLUTE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        assert_eq!(
            unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) },
            1
        );
    }

    /// What the window was posted within `most`: tokens and places.
    fn posted(window: HWND, most: Duration) -> Vec<(usize, (i32, i32))> {
        let until = Instant::now() + most;
        let mut got = Vec::new();
        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while Instant::now() < until {
            while unsafe { PeekMessageW(&mut msg, window, 0, 0, PM_REMOVE) } != 0 {
                assert_eq!(msg.message, helper::EDGE, "nothing else is told");
                got.push((msg.wParam, helper::unpack_xy(msg.lParam)));
            }
            thread::sleep(Duration::from_millis(1));
        }
        got
    }

    /// Needs a desktop, and moves the mouse there. Clicks do nothing: they
    /// come where the pointer is, on whatever window that is.
    #[test]
    #[ignore = "moves the mouse and clicks"]
    fn the_server_is_told_of_the_edge_and_of_nothing_else() {
        let class: Vec<u16> = "Static\0".encode_utf16().collect();
        let window = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                null_mut(),
                null(),
            )
        };
        assert!(!window.is_null());
        let right = unsafe { GetSystemMetrics(SM_CXSCREEN) } - 1;
        let wait = Duration::from_millis(300);
        put(400, 300, MOUSEEVENTF_MOVE);
        let mut edges = Edges::start();
        edges.watch(Some(To {
            server: window,
            token: 77,
        }));
        assert_eq!(posted(window, wait), []);
        put(500, 300, MOUSEEVENTF_MOVE);
        put(500, 300, MOUSEEVENTF_LEFTDOWN);
        put(500, 300, MOUSEEVENTF_LEFTUP);
        assert_eq!(posted(window, wait), [], "moves and clicks inside");
        let sent = Instant::now();
        put(right, 300, MOUSEEVENTF_MOVE);
        put(right, 300, MOUSEEVENTF_LEFTDOWN);
        put(right, 300, MOUSEEVENTF_LEFTUP);
        println!("SendInput took {:?}", sent.elapsed());
        assert_eq!(posted(window, wait), [(77, (right, 300))]);
        // The input goes to the server otherwise now.
        edges.watch(None);
        put(500, 300, MOUSEEVENTF_MOVE);
        thread::sleep(wait);
        put(right, 400, MOUSEEVENTF_MOVE);
        assert_eq!(posted(window, wait), [], "not watched");
        edges.watch(Some(To {
            server: window,
            token: 78,
        }));
        thread::sleep(wait);
        put(right, 401, MOUSEEVENTF_MOVE);
        assert_eq!(posted(window, wait), [(78, (right, 401))]);
        unsafe { DestroyWindow(window) };
    }
}
