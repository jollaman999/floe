//! Crosses the right border of the virtual screen with `SendInput` and
//! records the cursor with `GetCursorInfo` about every millisecond, for
//! testing the server without a person: whether the server's cursor shows in
//! the middle of the monitor as it goes over to the client.
//!
//! Run it next to a server with a client on the right. Each trial puts the
//! cursor `--start` pixels left of the border, moves right `--step` pixels
//! every `--every` milliseconds until the cursor jumps away from the border
//! (or `--moves` moves), moves `--after` times more the same way, records
//! for `--watch` milliseconds, then moves left to come back to the server.
//!
//! Usage: cursor_probe [--trials N] [--y Y] [--start PX] [--step PX]
//!   [--every MS] [--moves N] [--after N] [--watch MS] [--near PX] [--window MS] [--log FILE] [--drag FILE] [--hold MS]
//!
//! Prints one line per trial and a total: samples with the cursor showing
//! (`CURSOR_SHOWING` and a cursor handle) within `--near` pixels of the
//! middle of the monitor, in the `--window` milliseconds after the cursor
//! first got there, and in the whole trial. `--log` writes every sample.
//!
//! `--drag FILE` presses the left button on a small window of the probe's
//! own (a press on another program's window would give that window the
//! mouse capture) and drags FILE from there with the shell's own data object
//! and drop source (`SHDoDragDrop`, as Explorer does) while crossing, so the
//! server carries a file drag over. The moves start `--hold` milliseconds
//! after the press. After each trial the
//! drag is called off with Escape if it still runs, then the button goes up.

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    imp::main()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("cursor_probe only runs on Windows");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::io::Write;
    use std::mem::{size_of, zeroed};
    use std::process::ExitCode;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::CreateBitmap;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
    use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, FORMATETC};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Ole::{DROPEFFECT_COPY, OleInitialize, OleUninitialize};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE,
        MOUSEINPUT, SendInput, VK_ESCAPE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, CreateWindowExW, DefWindowProcW, DestroyWindow,
        DispatchMessageW, EnumWindows, GUITHREADINFO, GetClassNameW, GetCursorInfo, GetCursorPos,
        GetGUIThreadInfo, GetSystemMetrics, GetWindowThreadProcessId, HWND_TOPMOST,
        IsWindowVisible, LWA_ALPHA, MA_NOACTIVATE, MSG, PM_REMOVE, PeekMessageW, PostMessageW,
        PostThreadMessageW, RegisterClassExW, SM_CXVIRTUALSCREEN, SM_XVIRTUALSCREEN, SW_HIDE,
        SWP_NOACTIVATE, SWP_SHOWWINDOW, SetCursorPos, SetLayeredWindowAttributes, SetWindowPos,
        ShowWindow, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WNDCLASSEXW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
        WindowFromPoint,
    };
    use windows_sys::core::{BOOL, GUID, HRESULT};

    // In windows-sys only with features the server does not ask for.
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ILCreateFromPathW(path: *const u16) -> *mut c_void;
        fn ILFree(pidl: *mut c_void);
        fn ILFindLastID(pidl: *const c_void) -> *mut c_void;
        fn SHCreateDataObject(
            folder: *const c_void,
            count: u32,
            items: *const *const c_void,
            inner: *mut c_void,
            riid: *const GUID,
            out: *mut *mut c_void,
        ) -> HRESULT;
        fn SHDoDragDrop(
            hwnd: *mut c_void,
            data: *mut c_void,
            source: *mut c_void,
            allowed: u32,
            effect: *mut u32,
        ) -> HRESULT;
    }

    const IID_IDATAOBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);
    const CLSID_DRAGDROPHELPER: GUID = GUID::from_u128(0x4657278a_411b_11d2_839a_00c04fd918d0);
    const IID_IDRAGSOURCEHELPER: GUID = GUID::from_u128(0xde5bf786_477a_11d2_839d_00c04fd918d0);

    /// `SHDRAGIMAGE`.
    #[repr(C)]
    struct DragImage {
        size: (i32, i32),
        offset: POINT,
        bitmap: *mut c_void,
        color_key: u32,
    }

    /// Gives `data` a 96 px square drag image with `IDragSourceHelper`, as
    /// Explorer's drags have. Returns the `HRESULT`.
    unsafe fn set_drag_image(data: *mut c_void) -> HRESULT {
        const SIDE: i32 = 96;
        let mut helper: *mut c_void = std::ptr::null_mut();
        let hr = unsafe {
            CoCreateInstance(
                &CLSID_DRAGDROPHELPER,
                std::ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_IDRAGSOURCEHELPER,
                &mut helper,
            )
        };
        if hr < 0 || helper.is_null() {
            return hr;
        }
        // Premultiplied BGRA, half opaque blue.
        let pixels: Vec<u32> = vec![0x8000_0080; (SIDE * SIDE) as usize];
        let bitmap = unsafe { CreateBitmap(SIDE, SIDE, 1, 32, pixels.as_ptr() as *const c_void) };
        let mut image = DragImage {
            size: (SIDE, SIDE),
            offset: POINT {
                x: SIDE / 2,
                y: SIDE / 2,
            },
            bitmap: bitmap as *mut c_void,
            color_key: 0xffff_ffff,
        };
        unsafe {
            let vtable = *(helper as *const *const usize);
            // IDragSourceHelper::InitializeFromBitmap, fourth in the table;
            // it takes the bitmap.
            let init: unsafe extern "system" fn(
                *mut c_void,
                *mut DragImage,
                *mut c_void,
            ) -> HRESULT = std::mem::transmute(*vtable.add(3));
            let hr = init(helper, &mut image, data);
            let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*vtable.add(2));
            release(helper);
            hr
        }
    }

    struct Opts {
        trials: u32,
        y: Option<i32>,
        start: i32,
        step: i32,
        every: u64,
        moves: u32,
        after: u32,
        watch: u64,
        near: i32,
        window: u64,
        log: Option<String>,
        drag: Option<String>,
        hold: u64,
    }

    #[derive(Clone, Copy)]
    struct Sample {
        t_us: u64,
        flags: u32,
        cursor: usize,
        x: i32,
        y: i32,
    }

    impl Sample {
        fn showing(&self) -> bool {
            self.flags & CURSOR_SHOWING != 0 && self.cursor != 0
        }
    }

    fn usage() -> ExitCode {
        eprintln!(
            "usage: cursor_probe [--trials N] [--y Y] [--start PX] [--step PX] [--every MS] [--moves N] [--after N] [--watch MS] [--near PX] [--window MS] [--log FILE] [--drag FILE] [--hold MS]"
        );
        ExitCode::from(2)
    }

    fn parse() -> Option<Opts> {
        let mut o = Opts {
            trials: 20,
            y: None,
            start: 30,
            step: 6,
            every: 2,
            moves: 60,
            after: 0,
            watch: 300,
            near: 40,
            window: 50,
            log: None,
            drag: None,
            hold: 600,
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            let value = args.next()?;
            match arg.as_str() {
                "--trials" => o.trials = value.parse().ok()?,
                "--y" => o.y = Some(value.parse().ok()?),
                "--start" => o.start = value.parse().ok()?,
                "--step" => o.step = value.parse().ok()?,
                "--every" => o.every = value.parse().ok()?,
                "--moves" => o.moves = value.parse().ok()?,
                "--after" => o.after = value.parse().ok()?,
                "--watch" => o.watch = value.parse().ok()?,
                "--near" => o.near = value.parse().ok()?,
                "--window" => o.window = value.parse().ok()?,
                "--log" => o.log = Some(value),
                "--drag" => o.drag = Some(value),
                "--hold" => o.hold = value.parse().ok()?,
                _ => return None,
            }
        }
        Some(o)
    }

    fn send_move(dx: i32, dy: i32) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
    }

    fn send_button(flags: u32) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
    }

    /// A file drag on a thread of its own, from a press on its grip window
    /// under the cursor: `done` gets the result and the effect once
    /// `SHDoDragDrop` returns, or an error.
    struct Drag {
        thread_id: u32,
        /// `QueryGetData` for `CF_HDROP` on the data object.
        hdrop: HRESULT,
        /// What giving it a drag image answered.
        image: HRESULT,
        done: mpsc::Receiver<Result<(HRESULT, u32), String>>,
    }

    thread_local! {
        static PRESSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    unsafe extern "system" fn grip_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_LBUTTONDOWN => {
                PRESSED.with(|p| p.set(true));
                0
            }
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// A 64 px window centred on the cursor, almost transparent, on top.
    unsafe fn show_grip() -> HWND {
        let class: Vec<u16> = "CursorProbeGrip".encode_utf16().chain(Some(0)).collect();
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(grip_proc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..zeroed()
            };
            RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return hwnd;
            }
            SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA);
            let (x, y) = pos();
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x - 32,
                y - 32,
                64,
                64,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            hwnd
        }
    }

    /// Runs this thread's messages until the grip is pressed, two seconds
    /// at most.
    fn wait_press() -> bool {
        let start = Instant::now();
        let mut msg: MSG = unsafe { zeroed() };
        while start.elapsed() < Duration::from_secs(2) {
            while unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
                unsafe { DispatchMessageW(&msg) };
            }
            if PRESSED.with(|p| p.get()) {
                return true;
            }
            thread::sleep(Duration::from_millis(1));
        }
        false
    }

    impl Drag {
        fn new(path: &str) -> Result<Drag, String> {
            let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
            let dir = std::path::Path::new(path)
                .parent()
                .ok_or_else(|| format!("{path} has no folder"))?;
            let dir: Vec<u16> = dir
                .as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, HRESULT, HRESULT), String>>();
            let (done_tx, done) = mpsc::channel();
            thread::spawn(move || unsafe {
                OleInitialize(std::ptr::null());
                let pidl = ILCreateFromPathW(wide.as_ptr());
                let folder = ILCreateFromPathW(dir.as_ptr());
                if pidl.is_null() || folder.is_null() {
                    let _ = ready_tx.send(Err("ILCreateFromPathW failed".into()));
                    OleUninitialize();
                    return;
                }
                // The item relative to its folder: the last part of its list.
                let items = [ILFindLastID(pidl) as *const c_void];
                let mut data: *mut c_void = std::ptr::null_mut();
                let hr = SHCreateDataObject(
                    folder,
                    1,
                    items.as_ptr(),
                    std::ptr::null_mut(),
                    &IID_IDATAOBJECT,
                    &mut data,
                );
                if hr < 0 || data.is_null() {
                    let _ = ready_tx.send(Err(format!("SHCreateDataObject: {hr:#010x}")));
                    ILFree(pidl);
                    ILFree(folder);
                    OleUninitialize();
                    return;
                }
                let format = FORMATETC {
                    cfFormat: 15,
                    ptd: std::ptr::null_mut(),
                    dwAspect: 1,
                    lindex: -1,
                    tymed: 1,
                };
                // IDataObject::QueryGetData, sixth in the table.
                let vtable = *(data as *const *const usize);
                let query: unsafe extern "system" fn(*mut c_void, *const FORMATETC) -> HRESULT =
                    std::mem::transmute(*vtable.add(5));
                let hdrop = query(data, &format);
                let image = set_drag_image(data);
                let grip = show_grip();
                if grip.is_null() {
                    let _ = ready_tx.send(Err("no grip window".into()));
                    ILFree(pidl);
                    ILFree(folder);
                    OleUninitialize();
                    return;
                }
                let _ = ready_tx.send(Ok((GetCurrentThreadId(), hdrop, image)));
                PRESSED.with(|p| p.set(false));
                let pressed = wait_press();
                ShowWindow(grip, SW_HIDE);
                let mut effect = 0u32;
                let result = if pressed {
                    Ok((
                        SHDoDragDrop(
                            grip,
                            data,
                            std::ptr::null_mut(),
                            DROPEFFECT_COPY,
                            &mut effect,
                        ),
                        effect,
                    ))
                } else {
                    Err("the grip was not pressed".to_string())
                };
                DestroyWindow(grip);
                // IUnknown::Release, third in the table.
                let vtable = *(data as *const *const usize);
                let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(*vtable.add(2));
                release(data);
                ILFree(pidl);
                ILFree(folder);
                OleUninitialize();
                let _ = done_tx.send(result);
            });
            let (thread_id, hdrop, image) = ready_rx
                .recv()
                .map_err(|_| "the drag thread ended".to_string())??;
            Ok(Drag {
                thread_id,
                hdrop,
                image,
                done,
            })
        }

        /// Calls the drag off as Escape would, posted to the window holding
        /// the mouse capture, else to the thread.
        fn escape(&self) {
            let mut gui: GUITHREADINFO = unsafe { zeroed() };
            gui.cbSize = size_of::<GUITHREADINFO>() as u32;
            let capture = if unsafe { GetGUIThreadInfo(self.thread_id, &mut gui) } != 0 {
                gui.hwndCapture
            } else {
                std::ptr::null_mut()
            };
            let down: LPARAM = 1 | (1 << 16);
            let up: LPARAM = down | (1 << 30) | (1 << 31);
            unsafe {
                if capture.is_null() {
                    PostThreadMessageW(self.thread_id, WM_KEYDOWN, VK_ESCAPE as WPARAM, down);
                    PostThreadMessageW(self.thread_id, WM_KEYUP, VK_ESCAPE as WPARAM, up);
                } else {
                    PostMessageW(capture, WM_KEYDOWN, VK_ESCAPE as WPARAM, down);
                    PostMessageW(capture, WM_KEYUP, VK_ESCAPE as WPARAM, up);
                }
            }
        }
    }

    unsafe extern "system" fn collect_window(hwnd: HWND, data: LPARAM) -> BOOL {
        let list = unsafe { &mut *(data as *mut Vec<HWND>) };
        list.push(hwnd);
        1
    }

    /// The classes of this program's visible top-level windows but the
    /// grip: the shell's drag image window, if it shows one.
    fn own_windows() -> Vec<String> {
        let mut list: Vec<HWND> = Vec::new();
        unsafe { EnumWindows(Some(collect_window), &mut list as *mut _ as LPARAM) };
        let me = std::process::id();
        list.into_iter()
            .filter(|&h| unsafe { IsWindowVisible(h) } != 0)
            .filter(|&h| {
                let mut pid = 0u32;
                unsafe { GetWindowThreadProcessId(h, &mut pid) };
                pid == me
            })
            .map(|h| {
                let mut buf = [0u16; 64];
                let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) };
                String::from_utf16_lossy(&buf[..n.max(0) as usize])
            })
            .filter(|c| c != "CursorProbeGrip")
            .collect()
    }

    /// The window class under the cursor.
    fn class_under() -> String {
        let (x, y) = pos();
        let hwnd = unsafe { WindowFromPoint(POINT { x, y }) };
        let mut buf = [0u16; 64];
        let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    fn pos() -> (i32, i32) {
        let mut p = POINT { x: 0, y: 0 };
        unsafe { GetCursorPos(&mut p) };
        (p.x, p.y)
    }

    fn sample(start: Instant) -> Sample {
        let mut ci: CURSORINFO = unsafe { zeroed() };
        ci.cbSize = size_of::<CURSORINFO>() as u32;
        unsafe { GetCursorInfo(&mut ci) };
        Sample {
            t_us: start.elapsed().as_micros() as u64,
            flags: ci.flags,
            cursor: ci.hCursor as usize,
            x: ci.ptScreenPos.x,
            y: ci.ptScreenPos.y,
        }
    }

    /// The middle of the monitor (x, y) is on, and that monitor's rectangle.
    fn monitor_of(x: i32, y: i32) -> ((i32, i32), (i32, i32, i32, i32)) {
        let m = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
        let mut mi: MONITORINFO = unsafe { zeroed() };
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        unsafe { GetMonitorInfoW(m, &mut mi) };
        let r = mi.rcMonitor;
        (
            (
                r.left + (r.right - r.left) / 2,
                r.top + (r.bottom - r.top) / 2,
            ),
            (r.left, r.top, r.right, r.bottom),
        )
    }

    /// Records a sample about every millisecond, and at once whenever the
    /// cursor changes, until `stop`.
    fn record(start: Instant, stop: Arc<AtomicBool>) -> Vec<Sample> {
        let mut out: Vec<Sample> = Vec::with_capacity(4096);
        let mut next = 0u64;
        while !stop.load(Ordering::Acquire) {
            let s = sample(start);
            let changed = out
                .last()
                .is_none_or(|l| (l.flags, l.cursor, l.x, l.y) != (s.flags, s.cursor, s.x, s.y));
            if changed || s.t_us >= next {
                out.push(s);
                next = s.t_us + 1000;
            }
            thread::yield_now();
        }
        out
    }

    pub fn main() -> ExitCode {
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let Some(o) = parse() else {
            return usage();
        };
        let right = unsafe {
            GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN) - 1
        };
        let x0 = right - o.start;
        let (_, (_, top, _, bottom)) = monitor_of(right, 0);
        let y0 = o.y.unwrap_or(top + (bottom - top) / 3);
        let (mid, mon) = monitor_of(x0, y0);
        println!(
            "right border x {right}, start ({x0}, {y0}), monitor {mon:?}, middle {mid:?}, near {} px, window {} ms",
            o.near, o.window
        );
        let mut log = match &o.log {
            Some(path) => match std::fs::File::create(path) {
                Ok(f) => Some(std::io::BufWriter::new(f)),
                Err(e) => {
                    eprintln!("cannot write {path}: {e}");
                    return ExitCode::FAILURE;
                }
            },
            None => None,
        };
        let near = |s: &Sample| (s.x - mid.0).abs() <= o.near && (s.y - mid.1).abs() <= o.near;
        let (mut crossed, mut in_window_total, mut all_total, mut trials_seen) = (0, 0, 0, 0);
        for trial in 0..o.trials {
            unsafe { SetCursorPos(x0, y0) };
            thread::sleep(Duration::from_millis(150));
            // Moves the cursor once so the server sees it here, on the server.
            send_move(-1, 0);
            thread::sleep(Duration::from_millis(100));
            let drag = match &o.drag {
                Some(path) => match Drag::new(path) {
                    Ok(d) => {
                        send_button(MOUSEEVENTF_LEFTDOWN);
                        // The server's border strips show while a button is
                        // down; the drag loop takes a while to start.
                        thread::sleep(Duration::from_millis(o.hold));
                        Some(d)
                    }
                    Err(e) => {
                        eprintln!("trial {trial}: no drag: {e}");
                        return ExitCode::FAILURE;
                    }
                },
                None => None,
            };
            let mut image = std::collections::BTreeSet::new();
            let start = Instant::now();
            let stop = Arc::new(AtomicBool::new(false));
            let recorder = {
                let stop = stop.clone();
                thread::spawn(move || record(start, stop))
            };
            thread::sleep(Duration::from_millis(5));
            let mut sent = 0;
            let mut jumped_at = None;
            while sent < o.moves {
                send_move(o.step, 0);
                sent += 1;
                thread::sleep(Duration::from_millis(o.every));
                if drag.is_some() {
                    image.extend(own_windows());
                }
                let (x, _) = pos();
                if x < x0 - 100 {
                    jumped_at = Some(start.elapsed().as_micros() as u64);
                    break;
                }
            }
            let under = class_under();
            for _ in 0..o.after {
                send_move(o.step, 0);
                thread::sleep(Duration::from_millis(o.every));
            }
            thread::sleep(Duration::from_millis(o.watch));
            stop.store(true, Ordering::Release);
            let samples = recorder.join().unwrap_or_default();
            let dragged = drag.map(|d| {
                let wait = Duration::from_millis(1000);
                let (result, escaped) = match d.done.recv_timeout(wait) {
                    Ok(r) => (Some(r), false),
                    Err(_) => {
                        d.escape();
                        (d.done.recv_timeout(wait).ok(), true)
                    }
                };
                send_button(MOUSEEVENTF_LEFTUP);
                thread::sleep(Duration::from_millis(50));
                format!(
                    ", CF_HDROP offered {:#x}, image set {:#x}, under the cursor {under:?}, drag {}{}, own windows seen {:?}",
                    d.hdrop,
                    d.image,
                    match result {
                        None => "still running".to_string(),
                        Some(Ok((hr, effect))) => format!("ended {hr:#010x} effect {effect}"),
                        Some(Err(e)) => format!("not started: {e}"),
                    },
                    if escaped { " after our Escape" } else { "" },
                    image
                )
            });
            // Back to the server: far enough left on the client to leave it.
            for _ in 0..80 {
                send_move(-40, 0);
                thread::sleep(Duration::from_millis(1));
            }
            thread::sleep(Duration::from_millis(200));
            let back = pos();

            let first_mid = samples.iter().find(|s| near(s)).map(|s| s.t_us);
            let in_window = first_mid.map_or(0, |t0| {
                samples
                    .iter()
                    .filter(|s| s.t_us >= t0 && s.t_us <= t0 + o.window * 1000)
                    .filter(|s| near(s) && s.showing())
                    .count()
            });
            let all = samples.iter().filter(|s| near(s) && s.showing()).count();
            let shapes: std::collections::BTreeSet<String> = samples
                .iter()
                .filter(|s| near(s))
                .map(|s| format!("{:#x}/{}", s.cursor, s.flags))
                .collect();
            if first_mid.is_some() {
                crossed += 1;
            }
            trials_seen += 1;
            in_window_total += in_window;
            all_total += all;
            println!(
                "trial {trial}: moves {sent}, jumped {}, first in the middle {}, samples {}, showing in the middle: {in_window} in {} ms, {all} in all, cursor/flags in the middle {shapes:?}, back at {back:?}{}",
                jumped_at.map_or("no".to_string(), |t| format!(
                    "at {:.1} ms",
                    t as f64 / 1000.0
                )),
                first_mid.map_or("never".to_string(), |t| format!(
                    "at {:.1} ms",
                    t as f64 / 1000.0
                )),
                samples.len(),
                o.window,
                dragged.unwrap_or_default(),
            );
            if let Some(f) = log.as_mut() {
                for s in &samples {
                    let _ = writeln!(
                        f,
                        "{trial} {} {} {:#x} {} {}",
                        s.t_us, s.flags, s.cursor, s.x, s.y
                    );
                }
            }
        }
        println!(
            "total: {trials_seen} trials, {crossed} reached the middle, showing in the middle: {in_window_total} samples within {} ms of getting there, {all_total} in all",
            o.window
        );
        ExitCode::SUCCESS
    }
}
