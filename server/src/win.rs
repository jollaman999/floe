//! Windows input capture: low-level mouse and keyboard hooks and a message-only
//! window for the statistics timer, all on one dedicated thread. While remote,
//! each hooked mouse move is swallowed and sent (see `pointer`).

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
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputBuffer, GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, MOUSE_VIRTUAL_DESKTOP,
    RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE,
    RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EVENT_SYSTEM_FOREGROUND, GetCursorPos, GetMessageW, GetSystemMetrics, HC_ACTION, HHOOK,
    HWND_MESSAGE, HWND_TOPMOST, KBDLLHOOKSTRUCT, KillTimer, LLKHF_EXTENDED, LLKHF_UP, LWA_ALPHA,
    MA_NOACTIVATE, MONITORINFOF_PRIMARY, MSG, MSLLHOOKSTRUCT, PostThreadMessageW, RegisterClassExW,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SetCursor, SetCursorPos, SetLayeredWindowAttributes, SetTimer,
    SetWindowPos, SetWindowsHookExW, ShowWindow, UnhookWindowsHookEx, UnregisterClassW,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT, WM_APP, WM_INPUT, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WM_XBUTTONDOWN,
    WM_XBUTTONUP, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use crate::edge::{self, Rect};
use crate::engine::{Engine, Out};
use crate::pointer::{self, Anchor};
use crate::{Capture, CaptureParams, Event, MotionOut, ServerError, Side};

/// Posted to the capture thread to end it.
const WM_STOP: u32 = WM_APP + 1;
/// Asks the capture thread to put its keyboard hook in front again.
const WM_REHOOK: u32 = WM_APP + 2;
/// Asks the capture thread to put the cursor back in the middle of its monitor.
const WM_RECENTER: u32 = WM_APP + 3;
/// While remote, how far the server's cursor may wander from the anchor
/// before it is put back.
const RECENTER_AT: i32 = 200;
/// Remote moves are the moves Windows makes of the server's own cursor, with
/// its pointer speed, "Enhance pointer precision" and sub-pixel remainder,
/// as the user feels them locally. Raw Input counts are only the fallback.
const MOVES_FROM_HOOK: bool = true;
/// Shows (wparam 1) or hides (0) the veil that hides the server's cursor.
const WM_VEIL: u32 = WM_APP + 4;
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
    /// The keyboard hook of this capture thread and the module it came from.
    /// It is installed again whenever another program may have put its own
    /// low-level keyboard hook in front of it (see [`rehook_keyboard`]).
    static KBD_HOOK: std::cell::Cell<(HHOOK, *mut c_void)> =
        const { std::cell::Cell::new((null_mut(), null_mut())) };
    /// The veil: an almost transparent window over the monitor the server's
    /// cursor is held on while remote, with no cursor shape, so the cursor
    /// does not show there (and the windows below see no hovering). It never
    /// takes the focus. Where it is shown next.
    static VEIL: std::cell::Cell<HWND> = const { std::cell::Cell::new(null_mut()) };
    static VEIL_AT: std::cell::Cell<Rect> = const {
        std::cell::Cell::new(Rect { left: 0, top: 0, right: 0, bottom: 0 })
    };
}

/// Runs `f` on the capture state unless it is missing or already borrowed.
fn with_ctx<R>(f: impl FnOnce(&mut Ctx) -> R) -> Option<R> {
    CTX.with(|c| c.try_borrow_mut().ok()?.as_mut().map(f))
}

#[derive(Default)]
struct Stats {
    hook_moves: u64,
    raw: u64,
    motions_logged: u64,
    errors_logged: u64,
}

struct Ctx {
    side: Side,
    engine: Engine,
    motion: MotionOut,
    events: mpsc::Sender<Event>,
    out: Vec<Out>,
    /// Where the local cursor is held while remote.
    anchor: Anchor,
    stats: Stats,
    /// Last position of an absolute pointing device (remote desktop, tablet),
    /// to turn its positions into moves.
    last_abs: Option<(i32, i32)>,
    /// Where the server's cursor was at the last hooked move while remote.
    last_pt: Option<(i32, i32)>,
    /// After the cursor was put back on the anchor: where it was before, for
    /// moves Windows had already worked out from there and that arrive after.
    old_frame: Option<(i32, i32)>,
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
                Out::Motion(x, y) => self.motion.send(x, y),
                Out::Entered { client, server } => {
                    let _ = self.events.send(Event::Send(Msg::Enter {
                        x: client.0,
                        y: client.1,
                    }));
                    let at = monitor_at(server).map_or(server, pointer::center);
                    log!(
                        "enter: server ({}, {}) -> client ({}, {}), cursor held at ({}, {})",
                        server.0,
                        server.1,
                        client.0,
                        client.1,
                        at.0,
                        at.1
                    );
                    self.anchor.hold(at);
                    self.last_pt = Some(at);
                    warp = Some(at);
                    VEIL_AT.with(|v| v.set(monitor_at(server).unwrap_or_else(virtual_screen)));
                    unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_VEIL, 1, 0) };
                    // Not from inside a hook callback: the message loop does it.
                    unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_REHOOK, 0, 0) };
                }
                Out::Left { reason, warp: to } => {
                    self.last_pt = None;
                    self.old_frame = None;
                    unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_VEIL, 0, 0) };
                    let _ = self.events.send(Event::Send(Msg::Leave));
                    log!("leave ({reason:?}): server cursor at ({}, {})", to.0, to.1);
                    self.anchor.release();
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
                    if !MOVES_FROM_HOOK {
                        // Swallowed so the cursor stays on the anchor; the
                        // move comes from Raw Input, read here at the pace of
                        // the mouse since Windows posts WM_INPUT to a window
                        // in the background only about 125 times a second.
                        for raw in drain_raw_buffer() {
                            self.on_raw(raw);
                        }
                        return true;
                    }
                    // Windows moves the server's cursor as it always does;
                    // the move is the difference from the last position.
                    // Not swallowing it keeps Windows' sub-pixel remainder,
                    // which a cursor held in place loses.
                    let pt = (info.pt.x, info.pt.y);
                    let current = self.last_pt.or(self.anchor.held()).unwrap_or(pt);
                    let from = match self.old_frame {
                        Some(old) if dist2(pt, old) < dist2(pt, current) => {
                            // Worked out before the cursor was put back.
                            self.old_frame = Some(pt);
                            old
                        }
                        _ => {
                            self.old_frame = None;
                            self.last_pt = Some(pt);
                            current
                        }
                    };
                    let (dx, dy) = (pt.0 - from.0, pt.1 - from.1);
                    if dx != 0 || dy != 0 {
                        self.engine.on_raw_motion(dx, dy, out);
                    }
                    if let Some((ax, ay)) = self.anchor.held()
                        && ((pt.0 - ax).abs() > RECENTER_AT || (pt.1 - ay).abs() > RECENTER_AT)
                    {
                        // After Windows has applied this move: the loop does it.
                        unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_RECENTER, 0, 0) };
                    }
                    return false;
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
                    monitor_at((0, 0)).unwrap_or_else(virtual_screen)
                };
                let px = area.left + (i64::from(x) * i64::from(area.width()) / 65_535) as i32;
                let py = area.top + (i64::from(y) * i64::from(area.height()) / 65_535) as i32;
                match self.last_abs.replace((px, py)) {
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

    /// Puts the cursor back on the anchor if something else moved it, since
    /// moves are measured from there.
    fn keep_anchor(&mut self) {
        let Some((x, y)) = self.anchor.held() else {
            return;
        };
        let mut p = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut p) } == 0 {
            return;
        }
        let far = (p.x - x).abs() > RECENTER_AT || (p.y - y).abs() > RECENTER_AT;
        if (MOVES_FROM_HOOK && far) || (!MOVES_FROM_HOOK && (p.x, p.y) != (x, y)) {
            self.recenter();
        }
    }

    /// Puts the server's cursor back on the anchor; moves are measured from there.
    fn recenter(&mut self) {
        if let Some((x, y)) = self.anchor.held() {
            unsafe { SetCursorPos(x, y) };
            self.old_frame = self.last_pt.filter(|p| *p != (x, y));
            self.last_pt = Some((x, y));
        }
    }

    /// At most one line per second, only while something happens and only when
    /// verbose logging is on.
    fn log_stats(&mut self) {
        let motions = self.motion.sent() - self.stats.motions_logged;
        let errors = self.motion.send_errors() - self.stats.errors_logged;
        let moves = self.stats.hook_moves;
        let raw = self.stats.raw;
        self.stats = Stats {
            hook_moves: 0,
            raw: 0,
            motions_logged: self.motion.sent(),
            errors_logged: self.motion.send_errors(),
        };
        if (motions == 0 && moves == 0 && errors == 0) || !proto::status::verbose() {
            return;
        }
        let at = self
            .engine
            .virtual_cursor()
            .map(|(x, y)| format!(", client cursor ({x}, {y})"))
            .unwrap_or_default();
        log!(
            "current rate {motions} Hz (raw {raw}/s, hook moves {moves}/s, send errors {errors}){at}"
        );
    }
}

fn dist2(a: (i32, i32), b: (i32, i32)) -> i64 {
    let (dx, dy) = (i64::from(a.0 - b.0), i64::from(a.1 - b.1));
    dx * dx + dy * dy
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

fn monitor_info(m: HMONITOR) -> Option<MONITORINFO> {
    let mut mi: MONITORINFO = unsafe { zeroed() };
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    (unsafe { GetMonitorInfoW(m, &mut mi) } != 0).then_some(mi)
}

/// The monitor (x, y) is on, or the nearest one.
fn monitor_at((x, y): (i32, i32)) -> Option<Rect> {
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    monitor_info(monitor).map(|mi| rect(mi.rcMonitor))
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
        WM_INPUT if !MOVES_FROM_HOOK => {
            let mut moves: Vec<RawMove> = read_raw_mouse(lparam).into_iter().collect();
            moves.extend(drain_raw_buffer());
            if !moves.is_empty() {
                warp(
                    with_ctx(|c| {
                        for raw in moves {
                            c.on_raw(raw);
                        }
                        c.flush()
                    })
                    .flatten(),
                );
            }
        }
        WM_TIMER if wparam == STATS_TIMER => {
            let remote = with_ctx(|c| {
                c.keep_anchor();
                c.log_stats();
                c.engine.is_remote()
            });
            if remote == Some(true) {
                rehook_keyboard();
            }
            return 0;
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Installs the keyboard hook again, in front of every other one, then
/// removes the old one. Windows calls the most recently installed low-level
/// hook first, and a program that takes the keyboard for itself, such as the
/// Remote Desktop client in full screen, installs its hook when it is
/// activated and does not pass keys on: without this, keys typed while the
/// cursor is on the client would never reach us.
fn rehook_keyboard() {
    let (old, hinstance) = KBD_HOOK.with(|k| k.get());
    if hinstance.is_null() {
        return;
    }
    let new = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), hinstance, 0) };
    if new.is_null() {
        return;
    }
    KBD_HOOK.with(|k| k.set((new, hinstance)));
    if !old.is_null() {
        unsafe { UnhookWindowsHookEx(old) };
    }
}

/// Another window came to the front: it may have hooked the keyboard.
unsafe extern "system" fn foreground_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    if with_ctx(|c| c.engine.is_remote()) == Some(true) {
        rehook_keyboard();
    }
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
    if n == u32::MAX {
        return None;
    }
    raw_move_of(&raw)
}

fn raw_move_of(raw: &RAWINPUT) -> Option<RawMove> {
    if raw.header.dwType != RIM_TYPEMOUSE {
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

/// Every raw input report waiting for this thread, read with
/// GetRawInputBuffer, oldest first.
fn drain_raw_buffer() -> Vec<RawMove> {
    thread_local! {
        static BUF: RefCell<Vec<u64>> = RefCell::new(vec![0u64; 8192]);
    }
    let header = size_of::<RAWINPUTHEADER>() as u32;
    let mut out = Vec::new();
    BUF.with(|b| {
        let mut buf = b.borrow_mut();
        let bytes = (buf.len() * size_of::<u64>()) as u32;
        let base = buf.as_mut_ptr() as *mut u8;
        loop {
            let mut size = bytes;
            let n = unsafe { GetRawInputBuffer(base as *mut RAWINPUT, &mut size, header) };
            if n == 0 || n == u32::MAX {
                break;
            }
            let mut at = 0usize;
            for _ in 0..n {
                if at + size_of::<RAWINPUTHEADER>() > bytes as usize {
                    break;
                }
                // SAFETY: the buffer is 8-byte aligned and Windows wrote `n`
                // records into it, each at the 8-byte boundary after the last.
                let raw = unsafe { &*(base.add(at) as *const RAWINPUT) };
                let len = raw.header.dwSize as usize;
                if len == 0 {
                    break;
                }
                if let Some(m) = raw_move_of(raw) {
                    out.push(m);
                }
                at += (len + 7) & !7;
            }
        }
    });
    out
}

unsafe extern "system" fn veil_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            unsafe { SetCursor(null_mut()) };
            1
        }
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn create_veil(hinstance: *mut c_void) {
    let class = wide("FloeVeil");
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(veil_proc),
        hInstance: hinstance,
        lpszClassName: class.as_ptr(),
        ..unsafe { zeroed() }
    };
    unsafe { RegisterClassExW(&wc) };
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if hwnd.is_null() {
        log!(
            "no veil for the cursor: {}",
            std::io::Error::last_os_error()
        );
        return;
    }
    // Alpha 1, not 0: a fully transparent window lets the mouse through.
    unsafe { SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA) };
    VEIL.with(|v| v.set(hwnd));
}

fn show_veil(r: Rect) {
    let hwnd = VEIL.with(|v| v.get());
    if hwnd.is_null() {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            r.left,
            r.top,
            r.width(),
            r.height(),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    };
}

fn hide_veil() {
    let hwnd = VEIL.with(|v| v.get());
    if !hwnd.is_null() {
        unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Window, timer and hooks of one capture thread.
struct Resources {
    class: Vec<u16>,
    hinstance: *mut c_void,
    hwnd: HWND,
    hooks: Vec<HHOOK>,
    raw_registered: bool,
    /// Tells us when another window comes to the front.
    foreground: HWINEVENTHOOK,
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
        create_veil(hinstance);
        let res = Resources {
            class,
            hinstance,
            hwnd,
            hooks: Vec::new(),
            raw_registered: false,
            foreground: null_mut(),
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
        let mut res = res;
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
            if id == WH_KEYBOARD_LL {
                KBD_HOOK.with(|k| k.set((h, self.hinstance)));
            } else {
                self.hooks.push(h);
            }
        }
        self.foreground = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                null_mut(),
                Some(foreground_changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        Ok(())
    }
}

impl Drop for Resources {
    fn drop(&mut self) {
        unsafe {
            for h in self.hooks.drain(..) {
                UnhookWindowsHookEx(h);
            }
            let (kbd, _) = KBD_HOOK.with(|k| k.replace((null_mut(), null_mut())));
            if !kbd.is_null() {
                UnhookWindowsHookEx(kbd);
            }
            if !self.foreground.is_null() {
                UnhookWinEvent(self.foreground);
            }
            let veil = VEIL.with(|v| v.replace(null_mut()));
            if !veil.is_null() {
                DestroyWindow(veil);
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
            anchor: Anchor::default(),
            stats: Stats::default(),
            last_abs: None,
            last_pt: None,
            old_frame: None,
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
        if msg.hwnd.is_null() && msg.message == WM_REHOOK {
            rehook_keyboard();
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_VEIL {
            let remote = with_ctx(|c| c.engine.is_remote()) == Some(true);
            if msg.wParam == 1 && remote {
                show_veil(VEIL_AT.with(|v| v.get()));
            } else {
                hide_veil();
            }
            continue;
        }
        if msg.hwnd.is_null() && msg.message == WM_RECENTER {
            with_ctx(|c| {
                if c.engine.is_remote() {
                    c.recenter();
                }
            });
            continue;
        }
        unsafe { DispatchMessageW(&msg) };
    }

    drop(res);
    let released = with_ctx(|c| {
        let was_remote = c.engine.is_remote();
        c.engine.release(&mut c.out);
        (was_remote, c.flush())
    });
    CTX.with(|c| c.borrow_mut().take());
    let (was_remote, to) = released.unwrap_or((false, None));
    warp(to);
    if was_remote {
        log!("input capture stopped while remote, local input released");
    } else {
        log!("input capture stopped");
    }
}
