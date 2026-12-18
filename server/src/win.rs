//! Windows input capture: low-level mouse and keyboard hooks plus Raw Input on a
//! message-only window, all on one dedicated thread.

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use proto::{BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, Msg};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, MOUSE_VIRTUAL_DESKTOP, RAWINPUT,
    RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEMOUSE,
    RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, HC_ACTION, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, KillTimer, LLKHF_EXTENDED,
    LLKHF_UP, MONITORINFOF_PRIMARY, MSG, MSLLHOOKSTRUCT, PostThreadMessageW, RegisterClassExW,
    SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SetCursorPos, SetTimer, SetWindowsHookExW, UnhookWindowsHookEx,
    UnregisterClassW, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_INPUT, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_TIMER, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW,
};

use crate::edge::{self, Rect};
use crate::engine::{Engine, Out};
use crate::{Capture, CaptureParams, Event, MotionOut, ServerError, Side};

/// Posted to the capture thread to end it.
const WM_STOP: u32 = WM_APP + 1;
const STATS_TIMER: usize = 1;

type HookProc = unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT;

/// Makes cursor and monitor coordinates physical pixels on every monitor.
pub(crate) fn init_process() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

struct WinCapture {
    thread_id: u32,
    thread: JoinHandle<()>,
}

impl Capture for WinCapture {
    fn stop(self: Box<Self>) {
        unsafe {
            PostThreadMessageW(self.thread_id, WM_STOP, 0, 0);
        }
        let _ = self.thread.join();
    }
}

pub(crate) fn start_capture(p: CaptureParams) -> Result<Box<dyn Capture>, ServerError> {
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let thread = thread::Builder::new()
        .name("capture".into())
        .spawn(move || capture_thread(p, ready_tx))?;
    match ready_rx.recv() {
        Ok(Ok(thread_id)) => Ok(Box::new(WinCapture { thread_id, thread })),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(ServerError::Capture(e))
        }
        Err(_) => {
            let _ = thread.join();
            Err(ServerError::Capture("capture thread exited".into()))
        }
    }
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
}

/// Runs `f` on the capture state unless it is missing or already borrowed.
fn with_ctx<R>(f: impl FnOnce(&mut Ctx) -> R) -> Option<R> {
    CTX.with(|c| c.try_borrow_mut().ok()?.as_mut().map(f))
}

#[derive(Default)]
struct Stats {
    raw: u64,
    hook_moves: u64,
    motions_logged: u64,
    send_errors: u64,
}

struct Ctx {
    side: Side,
    engine: Engine,
    motion: MotionOut,
    events: mpsc::Sender<Event>,
    out: Vec<Out>,
    last_abs: Option<(i32, i32)>,
    stats: Stats,
}

impl Ctx {
    /// Carries out queued outputs. Returns where to put the local cursor, if anywhere;
    /// the caller does that after releasing the state.
    fn flush(&mut self) -> Option<(i32, i32)> {
        let mut warp = None;
        for out in self.out.drain(..) {
            match out {
                Out::Send(msg) => {
                    let _ = self.events.send(Event::Send(msg));
                }
                Out::Motion(x, y) => {
                    if self.motion.send(x, y).is_err() {
                        self.stats.send_errors += 1;
                    }
                }
                Out::Entered { client, server } => {
                    let _ = self.events.send(Event::Send(Msg::Enter {
                        x: client.0,
                        y: client.1,
                    }));
                    log!(
                        "enter: server ({}, {}) -> client ({}, {})",
                        server.0,
                        server.1,
                        client.0,
                        client.1
                    );
                    self.last_abs = None;
                    warp = Some(server);
                }
                Out::Left { reason, warp: to } => {
                    let _ = self.events.send(Event::Send(Msg::Leave));
                    log!("leave ({reason:?}): server cursor at ({}, {})", to.0, to.1);
                    warp = Some(to);
                }
            }
        }
        warp
    }

    fn on_mouse(&mut self, msg: u32, info: &MSLLHOOKSTRUCT) -> bool {
        let out = &mut self.out;
        let wheel = ((info.mouseData >> 16) as u16 as i16) as i32;
        match msg {
            WM_MOUSEMOVE => {
                if self.engine.is_remote() {
                    self.stats.hook_moves += 1;
                    return true;
                }
                let (x, y, edge) = probe(self.side, info.pt);
                self.engine.on_local_move(x, y, edge, out)
            }
            WM_LBUTTONDOWN => self.engine.on_button(BUTTON_LEFT, true, out),
            WM_LBUTTONUP => self.engine.on_button(BUTTON_LEFT, false, out),
            WM_RBUTTONDOWN => self.engine.on_button(BUTTON_RIGHT, true, out),
            WM_RBUTTONUP => self.engine.on_button(BUTTON_RIGHT, false, out),
            WM_MBUTTONDOWN => self.engine.on_button(BUTTON_MIDDLE, true, out),
            WM_MBUTTONUP => self.engine.on_button(BUTTON_MIDDLE, false, out),
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let button = match info.mouseData >> 16 {
                    1 => BUTTON_BACK,
                    2 => BUTTON_FORWARD,
                    _ => 0,
                };
                self.engine.on_button(button, msg == WM_XBUTTONDOWN, out)
            }
            WM_MOUSEWHEEL => self.engine.on_wheel(0, wheel, out),
            WM_MOUSEHWHEEL => self.engine.on_wheel(wheel, 0, out),
            _ => self.engine.is_remote(),
        }
    }

    fn on_raw(&mut self, raw: RawMove) {
        if !self.engine.is_remote() {
            self.last_abs = None;
            return;
        }
        let (dx, dy) = match raw {
            RawMove::Relative(dx, dy) => (dx, dy),
            RawMove::Absolute { x, y, virtual_desk } => {
                let area = if virtual_desk {
                    virtual_screen()
                } else {
                    primary_screen()
                };
                let px = area.left + (i64::from(x) * i64::from(area.width()) / 65_535) as i32;
                let py = area.top + (i64::from(y) * i64::from(area.height()) / 65_535) as i32;
                let prev = self.last_abs.replace((px, py));
                match prev {
                    Some((lx, ly)) => (px - lx, py - ly),
                    None => return,
                }
            }
        };
        if dx == 0 && dy == 0 {
            return;
        }
        self.stats.raw += 1;
        self.engine.on_raw_motion(dx, dy, &mut self.out);
    }

    /// At most one line per second, only while something happens.
    fn log_stats(&mut self) {
        let motions = self.motion.sent() - self.stats.motions_logged;
        let s = &self.stats;
        if motions == 0 && s.raw == 0 && s.hook_moves == 0 && s.send_errors == 0 {
            return;
        }
        let at = self
            .engine
            .virtual_cursor()
            .map(|(x, y)| format!(", client cursor ({x}, {y})"))
            .unwrap_or_default();
        log!(
            "motion: {motions}/s sent, raw {}/s, hook moves {}/s, send errors {}{at}",
            s.raw,
            s.hook_moves,
            s.send_errors
        );
        self.stats = Stats {
            motions_logged: self.motion.sent(),
            ..Stats::default()
        };
    }
}

fn rect(r: RECT) -> Rect {
    Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn virtual_screen() -> Rect {
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        Rect {
            left,
            top,
            right: left + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: top + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

fn primary_screen() -> Rect {
    unsafe {
        Rect {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        }
    }
}

fn monitor_info(m: HMONITOR) -> Option<MONITORINFO> {
    let mut mi: MONITORINFO = unsafe { zeroed() };
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    (unsafe { GetMonitorInfoW(m, &mut mi) } != 0).then_some(mi)
}

/// Cursor position clamped to its monitor, plus that monitor if the position is on
/// the client side border of the whole desktop.
fn probe(side: Side, pt: POINT) -> (i32, i32, Option<Rect>) {
    let desk = virtual_screen();
    let (vx, vy) = desk.clamp(pt.x, pt.y);
    if !edge::at_edge(side, vx, vy, desk) {
        return (pt.x, pt.y, None);
    }
    let monitor = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    let Some(mi) = monitor_info(monitor) else {
        return (vx, vy, None);
    };
    let mon = rect(mi.rcMonitor);
    let (x, y) = mon.clamp(pt.x, pt.y);
    let hit = edge::at_edge(side, x, y, desk);
    (x, y, hit.then_some(mon))
}

unsafe extern "system" fn collect_monitor(
    m: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> windows_sys::core::BOOL {
    let list = unsafe { &mut *(data as *mut Vec<(Rect, bool)>) };
    if let Some(mi) = monitor_info(m) {
        list.push((rect(mi.rcMonitor), mi.dwFlags & MONITORINFOF_PRIMARY != 0));
    }
    1
}

fn log_screens(side: Side) {
    let mut list: Vec<(Rect, bool)> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(collect_monitor),
            &mut list as *mut _ as LPARAM,
        );
    }
    for (i, (r, primary)) in list.iter().enumerate() {
        log!(
            "monitor {i}: ({}, {})-({}, {}) {}x{}{}",
            r.left,
            r.top,
            r.right,
            r.bottom,
            r.width(),
            r.height(),
            if *primary { " primary" } else { "" }
        );
    }
    let d = virtual_screen();
    log!(
        "virtual screen: ({}, {})-({}, {}), entering on its {side} border",
        d.left,
        d.top,
        d.right,
        d.bottom
    );
}

enum RawMove {
    Relative(i32, i32),
    Absolute { x: i32, y: i32, virtual_desk: bool },
}

fn read_raw_mouse(lparam: LPARAM) -> Option<RawMove> {
    let mut raw: RAWINPUT = unsafe { zeroed() };
    let mut size = size_of::<RAWINPUT>() as u32;
    let n = unsafe {
        GetRawInputData(
            lparam as HRAWINPUT,
            RID_INPUT,
            &mut raw as *mut RAWINPUT as *mut c_void,
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if n == u32::MAX || raw.header.dwType != RIM_TYPEMOUSE {
        return None;
    }
    let m = unsafe { raw.data.mouse };
    if m.usFlags & MOUSE_MOVE_ABSOLUTE != 0 {
        Some(RawMove::Absolute {
            x: m.lLastX,
            y: m.lLastY,
            virtual_desk: m.usFlags & MOUSE_VIRTUAL_DESKTOP != 0,
        })
    } else {
        Some(RawMove::Relative(m.lLastX, m.lLastY))
    }
}

fn warp(to: Option<(i32, i32)>) {
    if let Some((x, y)) = to {
        unsafe {
            SetCursorPos(x, y);
        }
    }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        if let Some((swallow, to)) = with_ctx(|c| {
            let s = c.on_mouse(wparam as u32, info);
            (s, c.flush())
        }) {
            warp(to);
            if swallow {
                return 1;
            }
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let down = info.flags & LLKHF_UP == 0;
        let extended = info.flags & LLKHF_EXTENDED != 0;
        if let Some((swallow, to)) = with_ctx(|c| {
            let s = c
                .engine
                .on_key(info.vkCode, info.scanCode, extended, down, &mut c.out);
            (s, c.flush())
        }) {
            warp(to);
            if swallow {
                return 1;
            }
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_INPUT => {
            if let Some(raw) = read_raw_mouse(lparam) {
                warp(
                    with_ctx(|c| {
                        c.on_raw(raw);
                        c.flush()
                    })
                    .flatten(),
                );
            }
        }
        WM_TIMER if wparam == STATS_TIMER => {
            with_ctx(Ctx::log_stats);
            return 0;
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Window, Raw Input registration and hooks of one capture thread.
struct Resources {
    class: Vec<u16>,
    hinstance: *mut c_void,
    hwnd: HWND,
    raw_registered: bool,
    hooks: Vec<HHOOK>,
}

impl Resources {
    fn new() -> Result<Self, String> {
        let class = wide("InputCaptureWindow");
        let hinstance = unsafe { GetModuleHandleW(null()) };
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            lpszClassName: class.as_ptr(),
            ..unsafe { zeroed() }
        };
        unsafe { RegisterClassExW(&wc) };
        let hwnd = unsafe {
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
                hinstance,
                null(),
            )
        };
        let mut res = Resources {
            class,
            hinstance,
            hwnd,
            raw_registered: false,
            hooks: Vec::new(),
        };
        if hwnd.is_null() {
            return Err(format!(
                "CreateWindowExW failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let device = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        };
        if unsafe { RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) } == 0 {
            return Err(format!(
                "RegisterRawInputDevices failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        res.raw_registered = true;
        unsafe { SetTimer(hwnd, STATS_TIMER, 1000, None) };
        Ok(res)
    }

    fn hook(&mut self) -> Result<(), String> {
        let hooks: [(i32, HookProc); 2] =
            [(WH_MOUSE_LL, mouse_hook), (WH_KEYBOARD_LL, keyboard_hook)];
        for (id, proc_) in hooks {
            let h = unsafe { SetWindowsHookExW(id, Some(proc_), self.hinstance, 0) };
            if h.is_null() {
                return Err(format!(
                    "SetWindowsHookExW({id}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            self.hooks.push(h);
        }
        Ok(())
    }
}

impl Drop for Resources {
    fn drop(&mut self) {
        unsafe {
            for h in self.hooks.drain(..) {
                UnhookWindowsHookEx(h);
            }
            if self.raw_registered {
                let device = RAWINPUTDEVICE {
                    usUsagePage: 0x01,
                    usUsage: 0x02,
                    dwFlags: RIDEV_REMOVE,
                    hwndTarget: null_mut(),
                };
                RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32);
            }
            if !self.hwnd.is_null() {
                KillTimer(self.hwnd, STATS_TIMER);
                DestroyWindow(self.hwnd);
            }
            UnregisterClassW(self.class.as_ptr(), self.hinstance);
        }
    }
}

fn capture_thread(p: CaptureParams, ready: mpsc::SyncSender<Result<u32, String>>) {
    let mut res = match Resources::new() {
        Ok(r) => r,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    log_screens(p.side);
    CTX.with(|c| {
        *c.borrow_mut() = Some(Ctx {
            side: p.side,
            engine: Engine::new(p.side, p.client),
            motion: p.motion,
            events: p.events,
            out: Vec::new(),
            last_abs: None,
            stats: Stats::default(),
        })
    });
    if let Err(e) = res.hook() {
        drop(res);
        CTX.with(|c| c.borrow_mut().take());
        let _ = ready.send(Err(e));
        return;
    }
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
    log!("input capture started");

    let mut msg: MSG = unsafe { zeroed() };
    loop {
        let r = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if r == 0 || r == -1 || (msg.hwnd.is_null() && msg.message == WM_STOP) {
            break;
        }
        unsafe { DispatchMessageW(&msg) };
    }

    drop(res);
    let was_remote = CTX
        .with(|c| c.borrow_mut().take())
        .is_some_and(|c| c.engine.is_remote());
    if was_remote {
        log!("input capture stopped while remote, local input released");
    } else {
        log!("input capture stopped");
    }
}
