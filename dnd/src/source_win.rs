//! Windows drag source: learns which files the user drags toward a client.
//!
//! While a mouse button is down, a thin, almost transparent topmost window
//! lies along each border that leads to a client (a "strip"). Each strip is an
//! OLE drop target (`RegisterDragDrop`): when a drag from Explorer or another
//! program reaches the border, `DragEnter` reads `CF_HDROP` and reports the
//! paths, and the drag is answered with "copy" so the user sees it will be
//! carried. When the cursor crosses to the client the drag on this computer
//! must end without a drop: the button-up goes to the client, so Windows would
//! keep dragging here. [`WinSource::crossed`] posts Escape to the thread that
//! runs the drag (found with `CoGetCallerTID` in `DragEnter`), which cancels
//! it, and the strips refuse it until then. A cursor that comes back with the
//! button held finds no drag to take up again: [`WinSource::goes_on`] drags
//! the same files anew from this process
//! ([`drag_again`](crate::sink_win::drag_again)), which the strips report
//! like any other drag.
//!
//! The strips show only while a button is down (looked at every
//! [`POLL_MS`] while one may be, see [`poll_every`], and at once as the
//! cursor comes near a border with one down, see
//! [`Approach`](crate::source::Approach)): shown all the time,
//! they would take clicks at the screen border, such as on a scroll bar or
//! the taskbar. On a client a button the server holds near the border
//! counts too ([`OnFiles::near`]), and while up a strip is put back on top
//! at a poll that finds another window at its middle ([`raise_again`]), not
//! at every poll: the order of the windows stays as it is while a button is
//! held for anything else, such as drawing in a paint program.
//!
//! [`OnFiles::near`]: crate::source::OnFiles::near
//!
//! On a client ([`WinSource::holding`]) the button-up that ends a crossed
//! drag is injected here after the crossing. There the strips stay up,
//! refusing, until the buttons are up (and [`HOLD_UP`] more), so
//! that button-up drops nothing on the window under the border even when it
//! comes before the drag takes the Escape.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::{Rect, Side};

/// Thickness of each strip, in pixels. The cursor stops on the last pixel of
/// the border, so one would do; two leave room for rounding.
const STRIP: i32 = 2;
/// How often the mouse buttons are looked at, in milliseconds.
const POLL_MS: u32 = 40;
/// How often they are looked at while none is down and [`OnFiles::on_stir`]
/// tells of the next: only for a press it missed.
///
/// [`OnFiles::on_stir`]: crate::source::OnFiles::on_stir
const REST_MS: u32 = 500;
/// How long after it told of one they are looked at every [`POLL_MS`]: a
/// press is told of before Windows says that the button is down.
const STIRRED: Duration = Duration::from_secs(1);
/// Holding strips stay up this long after the buttons of a crossed drag were
/// seen to be up, for the drop that button-up makes to land on them: until
/// the second poll after it, at the times Windows gives them.
const HOLD_UP: Duration = Duration::from_millis(70);
/// How long the server holds a button near the border before it counts (see
/// [`press`]): from one poll to the next.
const HELD_NEAR: Duration = Duration::from_millis(30);

/// How long [`WinSource::stop`] waits for the strip thread, which may be
/// asking a slow network folder about a drag's files.
const STOP_WAIT: Duration = Duration::from_secs(1);

/// How long [`WinSource::goes_on`] waits for the drag it takes the place of
/// to let go of the mouse, and how often it looks.
#[cfg(windows)]
const GONE_WAIT: Duration = Duration::from_secs(2);
#[cfg(windows)]
const GONE_EVERY: Duration = Duration::from_millis(5);

const DROPEFFECT_NONE: u32 = 0;
const DROPEFFECT_COPY: u32 = 1;

/// The strip along `side` of `area` (a monitor or the whole desktop).
fn strip(side: Side, area: Rect) -> Rect {
    match side {
        Side::Left => Rect {
            right: area.left + STRIP.min(area.width()),
            ..area
        },
        Side::Right => Rect {
            left: area.right - STRIP.min(area.width()),
            ..area
        },
        Side::Top => Rect {
            bottom: area.top + STRIP.min(area.height()),
            ..area
        },
        Side::Bottom => Rect {
            top: area.bottom - STRIP.min(area.height()),
            ..area
        },
    }
}

/// The strips for `edges` (side, monitor number) on a desktop `desk` with
/// `monitors` in `EnumDisplayMonitors` order. An edge on a monitor that does
/// not exist gets none (it cannot be entered either); the same strip twice is
/// listed once.
fn strips(edges: &[(Side, Option<usize>)], desk: Rect, monitors: &[Rect]) -> Vec<Rect> {
    let mut out: Vec<Rect> = Vec::new();
    for &(side, monitor) in edges {
        let area = match monitor {
            Some(n) => match monitors.get(n) {
                Some(m) => *m,
                None => continue,
            },
            None => desk,
        };
        if area.width() <= 0 || area.height() <= 0 {
            continue;
        }
        let s = strip(side, area);
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// The answer to a drag over a strip: copy, if the source allows it, while
/// the drag carries files and has not crossed yet; else nothing.
fn effect(files: bool, crossed: bool, allowed: u32) -> u32 {
    if files && !crossed {
        allowed & DROPEFFECT_COPY
    } else {
        DROPEFFECT_NONE
    }
}

/// Whether the strips should be up: a button is down, and it was pressed
/// after the last crossing. `armed` turns true once no button is down; a
/// crossing turns it false, since the button-up that ends that drag is
/// swallowed and Windows may still think the button is down.
fn want_strips(down: bool, armed: &mut bool) -> bool {
    if !down {
        *armed = true;
        return false;
    }
    *armed
}

/// How long until the buttons are looked at again, in milliseconds. `busy`:
/// one is down, the strips are up or a drag that crossed is not over, or on
/// a client, the cursor is there. `stirred`: how long ago a press was last
/// told of; `None` when none is told of.
fn poll_every(busy: bool, stirred: Option<Duration>) -> u32 {
    if busy || stirred.is_none_or(|t| t < STIRRED) {
        POLL_MS
    } else {
        REST_MS
    }
}

/// Where a held button is known from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Press {
    Up,
    /// Read here (`GetAsyncKeyState`) only.
    Read,
    /// Held by the server near the border only.
    Server,
    Both,
}

impl Press {
    fn down(self) -> bool {
        self != Press::Up
    }
}

/// The button state the strips go by: `read` here, or on a client held by
/// the server near the border now (`near`) and for [`HELD_NEAR`] before
/// (`near_before`), so the press itself has landed before a strip comes up
/// under it.
fn press(read: bool, near: bool, near_before: bool) -> Press {
    match (read, near && near_before) {
        (false, false) => Press::Up,
        (true, false) => Press::Read,
        (false, true) => Press::Server,
        (true, true) => Press::Both,
    }
}

/// Whether `p` is within `margin` pixels of any of `rects`.
fn near_strip(p: (i32, i32), rects: &[Rect], margin: i32) -> bool {
    rects.iter().any(|r| {
        p.0 >= r.left - margin
            && p.0 < r.right + margin
            && p.1 >= r.top - margin
            && p.1 < r.bottom + margin
    })
}

/// Whether a shown strip is put back on top, given the window found at its
/// middle (`over`, 0 for none): only when that is another window, which
/// would take the drag. None there means the point is off the screen, as
/// while the monitors change, where raising does nothing.
fn raise_again(strip: usize, over: usize) -> bool {
    over != 0 && over != strip
}

/// Holding strips ([`WinSource::holding`]): whether they should be up, and
/// whether the crossing is over. Up while a button is down; after a
/// crossing, also for [`HOLD_UP`] once no button is down, `up` being since
/// when none was seen to be.
fn hold_strips(down: bool, crossed: bool, up: &mut Option<Instant>, now: Instant) -> (bool, bool) {
    if down || !crossed {
        *up = None;
        return (down, false);
    }
    if now.duration_since(*up.get_or_insert(now)) >= HOLD_UP {
        *up = None;
        return (false, true);
    }
    (true, false)
}

/// Waits for `thread`, whose end drops the sender of `ended`, at most
/// `max`; false when it still runs then and is left to end by itself.
fn join_within(thread: JoinHandle<()>, ended: &Receiver<()>, max: Duration) -> bool {
    if ended.recv_timeout(max) == Err(RecvTimeoutError::Timeout) {
        return false;
    }
    let _ = thread.join();
    true
}

/// Reports `paths` through `on_files` unless the source was `stopped`.
/// Stopped while that took its time, it is taken back: no strip is there any
/// more to tell that the drag left. Returns whether the report stands.
fn report(stopped: &AtomicBool, on_files: impl Fn(Vec<PathBuf>), paths: Vec<PathBuf>) -> bool {
    if stopped.load(Ordering::SeqCst) {
        return false;
    }
    on_files(paths);
    if stopped.load(Ordering::SeqCst) {
        on_files(Vec::new());
        return false;
    }
    true
}

#[cfg(windows)]
pub use imp::WinSource;

#[cfg(windows)]
mod imp {
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::path::PathBuf;
    use std::ptr::{null, null_mut};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    use windows_sys::Win32::Foundation::{
        E_NOINTERFACE, E_POINTER, HWND, LPARAM, LRESULT, POINT, POINTL, RECT, S_OK, WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };
    use windows_sys::Win32::System::Com::{
        CoGetCallerTID, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Ole::{
        CF_HDROP, OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium,
        RevokeDragDrop,
    };
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_ESCAPE, VK_LBUTTON, VK_RBUTTON,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GUITHREADINFO,
        GetClassNameW, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetMessageW,
        GetSystemMetrics, GetWindowThreadProcessId, HWND_TOPMOST, KillTimer, LWA_ALPHA,
        MA_NOACTIVATE, MSG, PostMessageW, PostThreadMessageW, RegisterClassExW, SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetTimer, SetWindowPos,
        ShowWindow, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_MOUSEACTIVATE, WM_QUIT, WM_TIMER, WNDCLASSEXW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
        WindowFromPoint,
    };
    use windows_sys::core::{BOOL, GUID, HRESULT};

    use super::{
        GONE_EVERY, GONE_WAIT, HELD_NEAR, POLL_MS, Press, STOP_WAIT, effect, hold_strips,
        join_within, near_strip, poll_every, press, raise_again, report, strips, want_strips,
    };
    use crate::source::{DragSource, Edge, NEAR_BORDER, OnFiles};
    use crate::{Log, Rect};

    /// Posted to the strip thread: the drag crossed, take the strips down.
    const WM_CROSSED: u32 = WM_APP + 1;
    /// Posted to the strip thread: a button may be down soon.
    const WM_STIR: u32 = WM_APP + 2;
    /// Posted to the strip thread: the drag that crossed goes on here.
    const WM_BACK: u32 = WM_APP + 3;
    /// Largest `CF_HDROP` read.
    const HDROP_MAX: usize = 16 << 20;

    const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
    const IID_IDROPTARGET: GUID = GUID::from_u128(0x00000122_0000_0000_c000_000000000046);

    /// What the hub thread and the strip thread share, from one start to its
    /// stop.
    #[derive(Default)]
    struct Shared {
        /// The last reported drag crossed to a client.
        crossed: AtomicBool,
        /// The thread running the drag last seen over a strip (0: none).
        source_thread: AtomicU32,
        /// The source was stopped: nothing is reported any more.
        stopped: AtomicBool,
    }

    struct Worker {
        thread_id: u32,
        thread: JoinHandle<()>,
        /// Its sender goes when the thread ends.
        ended: mpsc::Receiver<()>,
    }

    /// Has the button of a drag that is back put in down under the cursor.
    /// Sets the flag when it is not, and when Escape calls that drag off.
    pub type Presses = fn(Arc<AtomicBool>);

    /// The Windows [`DragSource`].
    pub struct WinSource {
        shared: Arc<Shared>,
        worker: Option<Worker>,
        log: Log,
        /// Strips stay up after a crossing until the buttons are up.
        hold: bool,
        /// See [`WinSource::pressing`].
        presses: Option<Presses>,
        /// Calls off the drag begun last by [`DragSource::goes_on`], as it
        /// crosses.
        again: Option<Arc<AtomicBool>>,
    }

    impl WinSource {
        pub fn new(log: Log) -> WinSource {
            WinSource {
                shared: Arc::default(),
                worker: None,
                log,
                hold: false,
                presses: None,
                again: None,
            }
        }

        /// For a client, where the button-up after a crossing is injected
        /// on this computer: the strips stay up and refuse the drag after
        /// [`DragSource::crossed`] until the buttons are up, instead of
        /// going down at once.
        pub fn holding(log: Log) -> WinSource {
            let mut s = WinSource::new(log);
            s.hold = true;
            s
        }

        /// For a server, which has Windows let go of the button of a drag
        /// that crosses: one that comes back goes on here
        /// ([`DragSource::goes_on`]), from a press put in by `presses`.
        pub fn pressing(mut self, presses: Presses) -> WinSource {
            self.presses = Some(presses);
            self
        }

        /// The monitors in the order [`Edge::server_monitor`] numbers them
        /// (`EnumDisplayMonitors`), as the strips are placed on them.
        pub fn monitors() -> Vec<Rect> {
            list_monitors()
        }
    }

    impl Drop for WinSource {
        fn drop(&mut self) {
            self.stop();
        }
    }

    impl DragSource for WinSource {
        fn start(&mut self, edges: Vec<Edge>, on_files: OnFiles) -> Result<(), String> {
            self.stop();
            // Its own: a thread stopped before may still run.
            self.shared = Arc::default();
            let edges: Vec<_> = edges.iter().map(|e| (e.side, e.server_monitor)).collect();
            if edges.is_empty() {
                return Ok(());
            }
            let (tx, rx) = mpsc::sync_channel(1);
            let shared = self.shared.clone();
            let hold = self.hold;
            let log = self.log;
            let (running, ended) = mpsc::channel();
            let thread = thread::Builder::new()
                .name("drag-source".into())
                .spawn(move || {
                    strip_thread(edges, hold, on_files, shared, log, tx);
                    drop(running);
                })
                .map_err(|e| format!("starting the drag thread: {e}"))?;
            match rx.recv() {
                Ok(Ok(thread_id)) => {
                    self.worker = Some(Worker {
                        thread_id,
                        thread,
                        ended,
                    });
                    Ok(())
                }
                Ok(Err(e)) => {
                    let _ = thread.join();
                    Err(e)
                }
                Err(_) => {
                    let _ = thread.join();
                    Err("the drag thread ended".into())
                }
            }
        }

        fn crossed(&mut self) {
            self.shared.crossed.store(true, Ordering::SeqCst);
            if let Some(crossed) = self.again.take() {
                crossed.store(true, Ordering::SeqCst);
            }
            if let Some(w) = &self.worker {
                // SAFETY: plain call; the thread may have ended, then it fails.
                unsafe { PostThreadMessageW(w.thread_id, WM_CROSSED, 0, 0) };
            }
            // Called off at once: nothing on this computer waits for it, and
            // the button-up that would end it goes to the client.
            let tid = self.shared.source_thread.load(Ordering::SeqCst);
            if tid != 0 {
                cancel_drag(tid, false, self.log);
            }
        }

        fn end_drag(&mut self) {
            // Normally over since `crossed`; this catches a drag that did not
            // take the first Escape. Only while it still holds the mouse
            // capture, so no Escape reaches a program that is done.
            let tid = self.shared.source_thread.swap(0, Ordering::SeqCst);
            if tid != 0 {
                cancel_drag(tid, true, self.log);
            }
        }

        fn goes_on(&mut self, paths: Vec<PathBuf>) {
            let strips = self.worker.as_ref().map(|w| w.thread_id);
            let (Some(strips), Some(presses)) = (strips, self.presses) else {
                return self.end_drag();
            };
            let before = self.shared.source_thread.swap(0, Ordering::SeqCst);
            let (crossed, off): (Arc<AtomicBool>, Arc<AtomicBool>) = Default::default();
            self.again = Some(crossed.clone());
            let (shared, log) = (self.shared.clone(), self.log);
            let drag = move || {
                let until = Instant::now() + GONE_WAIT;
                while before != 0 && !capture_of(before).is_null() {
                    if Instant::now() >= until {
                        log(format_args!(
                            "file drag: the drag before still has the mouse: it does not go on \
                             here"
                        ));
                        return;
                    }
                    thread::sleep(GONE_EVERY);
                }
                // Such as those an archive was unpacked to for the drag only.
                if !paths.iter().all(|p| p.exists()) {
                    log(format_args!(
                        "file drag: its files are there no more: it does not go on here"
                    ));
                    return;
                }
                shared.crossed.store(false, Ordering::SeqCst);
                if !shared.stopped.load(Ordering::SeqCst) {
                    // SAFETY: plain call; the thread may have ended, then it
                    // fails.
                    unsafe { PostThreadMessageW(strips, WM_BACK, 0, 0) };
                }
                let press = Box::new({
                    let off = off.clone();
                    move || presses(off)
                });
                crate::sink_win::drag_again(&paths, press, [crossed, off], log);
            };
            let started = thread::Builder::new().name("drag-again".into()).spawn(drag);
            if let Err(e) = started {
                (self.log)(format_args!("file drag: it does not go on here: {e}"));
            }
        }

        fn stop(&mut self) {
            if let Some(w) = self.worker.take() {
                self.shared.stopped.store(true, Ordering::SeqCst);
                // SAFETY: plain call; the thread ends its loop on WM_QUIT.
                unsafe { PostThreadMessageW(w.thread_id, WM_QUIT, 0, 0) };
                if !join_within(w.thread, &w.ended, STOP_WAIT) {
                    (self.log)(format_args!(
                        "file drag source: still looking at the files of a drag (a slow \
                         network folder?); left to end by itself"
                    ));
                }
            }
        }
    }

    /// The window of thread `tid` that has the mouse capture; null for none.
    fn capture_of(tid: u32) -> HWND {
        let mut gui: GUITHREADINFO = unsafe { zeroed() };
        gui.cbSize = size_of::<GUITHREADINFO>() as u32;
        // SAFETY: `gui` is a GUITHREADINFO with its size set.
        if unsafe { GetGUIThreadInfo(tid, &mut gui) } != 0 {
            gui.hwndCapture
        } else {
            null_mut()
        }
    }

    /// Ends the OLE drag that thread `tid` runs, as Escape would: `DoDragDrop`
    /// looks at the keyboard messages of its own thread, and its drop source
    /// then cancels, so nothing is dropped on any window. Posted to the window
    /// holding the mouse capture (the drag's), else to the thread unless
    /// `only_captured`.
    fn cancel_drag(tid: u32, only_captured: bool, log: Log) {
        let capture = capture_of(tid);
        if capture.is_null() && only_captured {
            return;
        }
        // Repeat count 1, scan code 1 (Escape); the up also has the previous
        // state and transition bits.
        let down: LPARAM = 1 | (1 << 16);
        let up: LPARAM = down | (1 << 30) | (1 << 31);
        // SAFETY: plain calls; posting to a window or thread that is gone fails.
        let posted = unsafe {
            if capture.is_null() {
                PostThreadMessageW(tid, WM_KEYDOWN, VK_ESCAPE as WPARAM, down) != 0
                    && PostThreadMessageW(tid, WM_KEYUP, VK_ESCAPE as WPARAM, up) != 0
            } else {
                PostMessageW(capture, WM_KEYDOWN, VK_ESCAPE as WPARAM, down) != 0
                    && PostMessageW(capture, WM_KEYUP, VK_ESCAPE as WPARAM, up) != 0
            }
        };
        if posted {
            log(format_args!(
                "file drag: called off the drag on this computer (Escape to {})",
                if capture.is_null() {
                    "its thread"
                } else {
                    "its capture window"
                }
            ));
        } else {
            log(format_args!(
                "file drag: could not cancel the drag on this computer: {}",
                std::io::Error::last_os_error()
            ));
        }
    }

    /// The strip windows, on the strip thread.
    struct Strips {
        edges: Vec<(crate::Side, Option<usize>)>,
        windows: Vec<HWND>,
        shown: bool,
        armed: bool,
        /// See [`WinSource::holding`].
        hold: bool,
        /// Since when the buttons of a crossed drag are up (holding).
        up: Option<Instant>,
        log: Log,
        /// Where the strips are now, one per shown window.
        rects: Vec<Rect>,
        /// The button state of the last poll, and since when the server
        /// holds one near the border.
        press: Press,
        near_since: Option<Instant>,
        /// A window over a strip was logged since the strips came up.
        covered: bool,
    }

    impl Strips {
        /// Puts the strips where the borders are now (monitors may have
        /// changed since the last time) and shows them.
        fn show(&mut self) {
            let list = list_monitors();
            let rects = strips(&self.edges, virtual_screen(), &list);
            if proto::status::verbose() {
                (self.log)(format_args!(
                    "file drag source: strips up at {rects:?} ({:?}), {}",
                    self.press,
                    front()
                ));
            }
            for (i, hwnd) in self.windows.iter().enumerate() {
                // SAFETY: windows of this thread.
                unsafe {
                    match rects.get(i) {
                        Some(r) => {
                            SetWindowPos(
                                *hwnd,
                                HWND_TOPMOST,
                                r.left,
                                r.top,
                                r.width(),
                                r.height(),
                                SWP_NOACTIVATE | SWP_SHOWWINDOW,
                            );
                        }
                        None => {
                            ShowWindow(*hwnd, SW_HIDE);
                        }
                    }
                }
            }
            self.rects = rects;
            self.shown = true;
            self.covered = false;
        }

        fn hide(&mut self) {
            for hwnd in &self.windows {
                // SAFETY: windows of this thread.
                unsafe { ShowWindow(*hwnd, SW_HIDE) };
            }
            if self.shown && proto::status::verbose() {
                (self.log)(format_args!("file drag source: strips down"));
            }
            self.shown = false;
        }

        /// Puts a shown strip back on top when another window lies over
        /// its middle: a window made topmost after them would take the drag.
        fn keep_on_top(&mut self) {
            for (hwnd, r) in self.windows.iter().zip(&self.rects) {
                let at = POINT {
                    x: r.left + r.width() / 2,
                    y: r.top + r.height() / 2,
                };
                // SAFETY: plain call.
                let over = unsafe { WindowFromPoint(at) };
                if !raise_again(*hwnd as usize, over as usize) {
                    continue;
                }
                if !self.covered && proto::status::verbose() {
                    self.covered = true;
                    (self.log)(format_args!(
                        "file drag source: the strip at {r:?} is not the window at its \
                         middle, {}; put back on top",
                        describe(over)
                    ));
                }
                // SAFETY: a window of this thread.
                unsafe {
                    SetWindowPos(
                        *hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    )
                };
            }
        }

        /// Whether the cursor is within [`NEAR_BORDER`] of where a strip
        /// would go.
        fn cursor_near(&self) -> bool {
            let mut p = POINT { x: 0, y: 0 };
            // SAFETY: plain call with a local out pointer.
            if unsafe { GetCursorPos(&mut p) } == 0 {
                return true;
            }
            let rects = strips(&self.edges, virtual_screen(), &list_monitors());
            near_strip((p.x, p.y), &rects, NEAR_BORDER)
        }

        /// Looks at the buttons and shows or hides the strips; whether
        /// that is to be done again soon (see [`poll_every`]).
        fn poll(&mut self, shared: &Shared, on_files: &OnFiles) -> bool {
            // SAFETY: plain calls. The high bit is "down now"; left and right
            // cover swapped buttons, since this reads the physical ones.
            let read = unsafe { GetAsyncKeyState(VK_LBUTTON as i32) < 0 }
                || unsafe { GetAsyncKeyState(VK_RBUTTON as i32) < 0 };
            // After the buttons: the press of a grip is made once it waits.
            let gripped = crate::sink_win::grip_waits();
            let near = self.hold && on_files.near();
            let at = Instant::now();
            self.near_since = near.then(|| self.near_since.unwrap_or(at));
            let near_before = self
                .near_since
                .is_some_and(|since| at.duration_since(since) >= HELD_NEAR);
            let now = press(read, near, near_before);
            if now != self.press {
                if proto::status::verbose() {
                    (self.log)(format_args!(
                        "file drag source: buttons {now:?} (read here {read}, held by the \
                         server near the border {near}), {}",
                        front()
                    ));
                }
                self.press = now;
            }
            let down = now.down();
            let want = if self.hold {
                let crossed = shared.crossed.load(Ordering::SeqCst);
                let (want, over) = hold_strips(down, crossed, &mut self.up, at);
                if over {
                    shared.crossed.store(false, Ordering::SeqCst);
                }
                want
            } else {
                if !down {
                    shared.crossed.store(false, Ordering::SeqCst);
                }
                want_strips(down, &mut self.armed)
            };
            // Up only near a border: strips shown at every press change the
            // windows on top, and the program under the cursor loses the
            // cursor it set.
            // Nor over a grip, whose press they would take.
            let want = want && (self.shown || !gripped && self.cursor_near());
            if want && !self.shown {
                self.show();
            } else if !want && self.shown {
                self.hide();
            } else if self.shown && !gripped {
                self.keep_on_top();
            }
            down || self.shown
                || shared.crossed.load(Ordering::SeqCst)
                || if self.hold {
                    !on_files.away()
                } else {
                    !self.armed
                }
        }
    }

    /// The window in front, for the log.
    fn front() -> String {
        // SAFETY: plain call.
        format!("in front: {}", describe(unsafe { GetForegroundWindow() }))
    }

    /// The class and process of `hwnd`, for the log.
    fn describe(hwnd: HWND) -> String {
        if hwnd.is_null() {
            return "no window".into();
        }
        let mut pid = 0u32;
        let mut class = [0u16; 128];
        // SAFETY: plain calls; the buffer is as long as said.
        let len = unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
            GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32)
        };
        let class = String::from_utf16_lossy(&class[..len.max(0) as usize]);
        format!("{class:?} of pid {pid}")
    }

    fn strip_thread(
        edges: Vec<(crate::Side, Option<usize>)>,
        hold: bool,
        on_files: OnFiles,
        shared: Arc<Shared>,
        log: Log,
        ready: mpsc::SyncSender<Result<u32, String>>,
    ) {
        // SAFETY: once on this thread, undone at the end of it.
        let hr = unsafe { OleInitialize(null()) };
        if hr < 0 {
            let _ = ready.send(Err(format!("OleInitialize failed: {hr:#010x}")));
            return;
        }
        let class = wide("FloeDragStrip");
        // SAFETY: GetModuleHandleW(null) is this program; the class name
        // outlives every window of it, which are destroyed on this thread.
        let instance = unsafe { GetModuleHandleW(null()) };
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(strip_proc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..unsafe { zeroed() }
        };
        // Fails harmlessly when a strip thread before this one registered it.
        unsafe { RegisterClassExW(&wc) };
        let target = DropTarget::create(on_files, shared.clone(), log);
        let mut strips = Strips {
            windows: Vec::new(),
            shown: false,
            armed: true,
            hold,
            up: None,
            edges,
            log,
            rects: Vec::new(),
            press: Press::Up,
            near_since: None,
            covered: false,
        };
        let mut failure = None;
        for _ in 0..strips.edges.len() {
            // SAFETY: the class is registered; the window is this thread's.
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
                    instance,
                    null(),
                )
            };
            if hwnd.is_null() {
                failure = Some(format!(
                    "making a drop window: {}",
                    std::io::Error::last_os_error()
                ));
                break;
            }
            // Alpha 1, not 0: a fully transparent window lets the mouse, and
            // so the drag, through.
            unsafe { SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA) };
            strips.windows.push(hwnd);
            // SAFETY: `target` is a live IDropTarget; OLE takes a reference.
            let hr = unsafe { RegisterDragDrop(hwnd, target as *mut c_void) };
            if hr < 0 {
                failure = Some(format!("RegisterDragDrop failed: {hr:#010x}"));
                break;
            }
        }
        let mut every = POLL_MS;
        // SAFETY: a thread timer: WM_TIMER with no window comes to this loop.
        let timer = if failure.is_none() {
            unsafe { SetTimer(null_mut(), 0, every, None) }
        } else {
            0
        };
        if failure.is_none() && timer == 0 {
            failure = Some(format!("SetTimer: {}", std::io::Error::last_os_error()));
        }
        match failure {
            Some(e) => {
                let _ = ready.send(Err(e));
            }
            None => {
                // SAFETY: plain call.
                let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
                // SAFETY: this thread holds its reference on the target until
                // the end of it.
                let on_files = unsafe { &(*target).on_files };
                let mut stirred = Instant::now();
                let told = {
                    let shared = shared.clone();
                    // SAFETY: plain call.
                    let thread = unsafe { GetCurrentThreadId() };
                    on_files.on_stir(Arc::new(move || {
                        // An ended thread's number may be another's.
                        if !shared.stopped.load(Ordering::SeqCst) {
                            // SAFETY: plain call.
                            unsafe { PostThreadMessageW(thread, WM_STIR, 0, 0) };
                        }
                    }))
                };
                // SAFETY: an ordinary message loop; dispatching also lets COM
                // deliver the calls of other programs' drags to the target.
                let mut msg: MSG = unsafe { zeroed() };
                while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
                    let stir = msg.hwnd.is_null() && msg.message == WM_STIR;
                    if stir {
                        stirred = Instant::now();
                        // The next look is soon, and one now, at the press,
                        // could put a strip under it. With the button known
                        // to be down it is the cursor that came near.
                        if every == POLL_MS && !strips.press.down() {
                            continue;
                        }
                    }
                    if stir || msg.hwnd.is_null() && msg.message == WM_TIMER && msg.wParam == timer
                    {
                        let busy = strips.poll(&shared, on_files);
                        let next = poll_every(busy, told.then(|| stirred.elapsed()));
                        // SAFETY: gives this thread's timer another time.
                        if next != every && unsafe { SetTimer(null_mut(), timer, next, None) } != 0
                        {
                            every = next;
                        }
                        continue;
                    }
                    if msg.hwnd.is_null() && msg.message == WM_BACK {
                        strips.armed = true;
                        continue;
                    }
                    if msg.hwnd.is_null() && msg.message == WM_CROSSED {
                        if strips.hold {
                            // Up (and refusing) while the button is down.
                            let _ = strips.poll(&shared, on_files);
                        } else {
                            strips.armed = false;
                            strips.hide();
                        }
                        continue;
                    }
                    unsafe { DispatchMessageW(&msg) };
                }
            }
        }
        // SAFETY: what this thread made, taken down on it.
        unsafe {
            if timer != 0 {
                KillTimer(null_mut(), timer);
            }
            for hwnd in &strips.windows {
                RevokeDragDrop(*hwnd);
                DestroyWindow(*hwnd);
            }
            DropTarget::release(target as *mut c_void);
            OleUninitialize();
        }
    }

    unsafe extern "system" fn strip_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            // SAFETY: the arguments as the system passed them.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    // --- IDropTarget, by hand -------------------------------------------------

    #[repr(C)]
    struct DropTargetVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        drag_enter:
            unsafe extern "system" fn(*mut c_void, *mut c_void, u32, POINTL, *mut u32) -> HRESULT,
        drag_over: unsafe extern "system" fn(*mut c_void, u32, POINTL, *mut u32) -> HRESULT,
        drag_leave: unsafe extern "system" fn(*mut c_void) -> HRESULT,
        drop: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, POINTL, *mut u32) -> HRESULT,
    }

    /// The start of `IDataObject`'s table: only `GetData` is called.
    #[repr(C)]
    struct DataObjectVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        get_data:
            unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> HRESULT,
    }

    static DROP_TARGET_VTBL: DropTargetVtbl = DropTargetVtbl {
        query_interface: DropTarget::query_interface,
        add_ref: DropTarget::add_ref,
        release: DropTarget::release,
        drag_enter: DropTarget::drag_enter,
        drag_over: DropTarget::drag_over,
        drag_leave: DropTarget::drag_leave,
        drop: DropTarget::drop,
    };

    /// The drop target of every strip. COM calls it on the strip thread only
    /// (an apartment-threaded object), so its state needs no lock.
    #[repr(C)]
    struct DropTarget {
        vtbl: *const DropTargetVtbl,
        refs: AtomicU32,
        on_files: OnFiles,
        shared: Arc<Shared>,
        /// The drag over a strip now carries files.
        files: Cell<bool>,
        log: Log,
    }

    impl DropTarget {
        fn create(on_files: OnFiles, shared: Arc<Shared>, log: Log) -> *mut DropTarget {
            Box::into_raw(Box::new(DropTarget {
                vtbl: &DROP_TARGET_VTBL,
                refs: AtomicU32::new(1),
                on_files,
                shared,
                files: Cell::new(false),
                log,
            }))
        }

        unsafe fn this<'a>(p: *mut c_void) -> &'a DropTarget {
            // SAFETY: COM passes the pointer handed out by `create`, alive
            // while it holds a reference.
            unsafe { &*(p as *const DropTarget) }
        }

        unsafe extern "system" fn query_interface(
            this: *mut c_void,
            riid: *const GUID,
            out: *mut *mut c_void,
        ) -> HRESULT {
            if out.is_null() || riid.is_null() {
                return E_POINTER;
            }
            // SAFETY: checked for null above; COM passes valid pointers.
            unsafe {
                let iid = &*riid;
                if same_guid(iid, &IID_IUNKNOWN) || same_guid(iid, &IID_IDROPTARGET) {
                    Self::add_ref(this);
                    *out = this;
                    S_OK
                } else {
                    *out = null_mut();
                    E_NOINTERFACE
                }
            }
        }

        unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
            // SAFETY: see `this`.
            unsafe { Self::this(this) }
                .refs
                .fetch_add(1, Ordering::Relaxed)
                + 1
        }

        unsafe extern "system" fn release(this: *mut c_void) -> u32 {
            // SAFETY: see `this`; the last reference frees the box.
            unsafe {
                let left = Self::this(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
                if left == 0 {
                    drop(Box::from_raw(this as *mut DropTarget));
                }
                left
            }
        }

        unsafe extern "system" fn drag_enter(
            this: *mut c_void,
            data: *mut c_void,
            _keys: u32,
            _pt: POINTL,
            effect_out: *mut u32,
        ) -> HRESULT {
            // SAFETY: see `this`; COM passes a live data object and effect.
            let me = unsafe { Self::this(this) };
            let paths = unsafe { read_hdrop(data) };
            let files = !paths.is_empty();
            me.files.set(files);
            let crossed = me.shared.crossed.load(Ordering::SeqCst);
            if proto::status::verbose() {
                (me.log)(format_args!(
                    "file drag source: a drag entered a strip with {} file(s), crossed {crossed}, \
                     {}",
                    paths.len(),
                    front()
                ));
            }
            if files && !crossed {
                let mut tid = 0u32;
                // SAFETY: plain call; the caller is the drag's thread, in
                // another process or this one.
                if unsafe { CoGetCallerTID(&mut tid) } >= 0 && tid != 0 {
                    me.shared.source_thread.store(tid, Ordering::SeqCst);
                }
                if !report(&me.shared.stopped, &*me.on_files, paths) {
                    me.files.set(false);
                }
            }
            if !effect_out.is_null() {
                unsafe { *effect_out = effect(files, crossed, *effect_out) };
            }
            S_OK
        }

        unsafe extern "system" fn drag_over(
            this: *mut c_void,
            _keys: u32,
            _pt: POINTL,
            effect_out: *mut u32,
        ) -> HRESULT {
            // SAFETY: see `this`.
            let me = unsafe { Self::this(this) };
            if !effect_out.is_null() {
                let crossed = me.shared.crossed.load(Ordering::SeqCst);
                unsafe { *effect_out = effect(me.files.get(), crossed, *effect_out) };
            }
            S_OK
        }

        /// The drag left the strip, was cancelled or (`drop`) let go on it.
        fn ended(&self) {
            if self.files.replace(false) && !self.shared.crossed.load(Ordering::SeqCst) {
                (self.on_files)(Vec::new());
            }
        }

        unsafe extern "system" fn drag_leave(this: *mut c_void) -> HRESULT {
            // SAFETY: see `this`.
            unsafe { Self::this(this) }.ended();
            S_OK
        }

        unsafe extern "system" fn drop(
            this: *mut c_void,
            _data: *mut c_void,
            _keys: u32,
            _pt: POINTL,
            effect_out: *mut u32,
        ) -> HRESULT {
            // Let go on the border without crossing: nothing is dropped here.
            if !effect_out.is_null() {
                unsafe { *effect_out = super::DROPEFFECT_NONE };
            }
            // SAFETY: see `this`.
            unsafe { Self::this(this) }.ended();
            S_OK
        }
    }

    /// The paths in `data`'s `CF_HDROP`; none when it has none.
    unsafe fn read_hdrop(data: *mut c_void) -> Vec<PathBuf> {
        if data.is_null() {
            return Vec::new();
        }
        let format = FORMATETC {
            cfFormat: CF_HDROP,
            ptd: null_mut(),
            dwAspect: DVASPECT_CONTENT,
            lindex: -1,
            tymed: TYMED_HGLOBAL as u32,
        };
        // SAFETY: `data` is a live IDataObject; the medium is released below
        // and its memory read only between lock and unlock.
        unsafe {
            let vtbl = *(data as *const *const DataObjectVtbl);
            let mut medium: STGMEDIUM = zeroed();
            if ((*vtbl).get_data)(data, &format, &mut medium) < 0 {
                return Vec::new();
            }
            let mut bytes = Vec::new();
            if medium.tymed == TYMED_HGLOBAL as u32 {
                let h = medium.u.hGlobal;
                let size = GlobalSize(h);
                if size <= HDROP_MAX {
                    let p = GlobalLock(h);
                    if !p.is_null() {
                        bytes = std::slice::from_raw_parts(p as *const u8, size).to_vec();
                        GlobalUnlock(h);
                    }
                }
            }
            ReleaseStgMedium(&mut medium);
            clip::files::hdrop::parse(&bytes)
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect()
        }
    }

    fn same_guid(a: &GUID, b: &GUID) -> bool {
        a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn virtual_screen() -> Rect {
        // SAFETY: plain calls.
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

    unsafe extern "system" fn collect_monitor(
        m: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: `data` is the Vec `list_monitors` passed.
        let list = unsafe { &mut *(data as *mut Vec<Rect>) };
        let mut mi: MONITORINFO = unsafe { zeroed() };
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if unsafe { GetMonitorInfoW(m, &mut mi) } != 0 {
            let r = mi.rcMonitor;
            list.push(Rect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            });
        }
        1
    }

    /// Monitors in `EnumDisplayMonitors` order, the numbers `Edge` uses (the
    /// same list as the capture's).
    fn list_monitors() -> Vec<Rect> {
        let mut list: Vec<Rect> = Vec::new();
        // SAFETY: the callback gets `list` for the length of the call.
        unsafe {
            EnumDisplayMonitors(
                null_mut(),
                null(),
                Some(collect_monitor),
                &mut list as *mut _ as LPARAM,
            );
        }
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESK: Rect = Rect {
        left: 0,
        top: 0,
        right: 3840,
        bottom: 1080,
    };
    const LEFT_MON: Rect = Rect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    const RIGHT_MON: Rect = Rect {
        left: 1920,
        top: 0,
        right: 3840,
        bottom: 1080,
    };

    #[test]
    fn strips_lie_on_the_inside_of_each_border() {
        let r = |l, t, rr, b| Rect {
            left: l,
            top: t,
            right: rr,
            bottom: b,
        };
        assert_eq!(strip(Side::Left, DESK), r(0, 0, STRIP, 1080));
        assert_eq!(strip(Side::Right, DESK), r(3840 - STRIP, 0, 3840, 1080));
        assert_eq!(strip(Side::Top, DESK), r(0, 0, 3840, STRIP));
        assert_eq!(strip(Side::Bottom, DESK), r(0, 1080 - STRIP, 3840, 1080));
    }

    #[test]
    fn a_strip_on_a_negative_monitor_stays_on_it() {
        let m = Rect {
            left: -1280,
            top: -200,
            right: 0,
            bottom: 824,
        };
        let s = strip(Side::Left, m);
        assert_eq!(
            (s.left, s.right, s.top, s.bottom),
            (-1280, -1280 + STRIP, -200, 824)
        );
    }

    #[test]
    fn edges_pick_their_monitor_or_the_desktop() {
        let mons = [LEFT_MON, RIGHT_MON];
        let got = strips(
            &[
                (Side::Right, Some(1)),
                (Side::Left, None),
                (Side::Top, Some(0)),
            ],
            DESK,
            &mons,
        );
        assert_eq!(
            got,
            vec![
                strip(Side::Right, RIGHT_MON),
                strip(Side::Left, DESK),
                strip(Side::Top, LEFT_MON),
            ]
        );
    }

    #[test]
    fn a_missing_monitor_and_a_repeated_strip_are_skipped() {
        let got = strips(
            &[
                (Side::Right, Some(5)),
                (Side::Right, None),
                (Side::Right, None),
            ],
            DESK,
            &[LEFT_MON],
        );
        assert_eq!(got, vec![strip(Side::Right, DESK)]);
        let empty = Rect {
            left: 5,
            top: 5,
            right: 5,
            bottom: 5,
        };
        assert!(strips(&[(Side::Left, None)], empty, &[]).is_empty());
    }

    #[test]
    fn a_tiny_area_is_not_overrun() {
        let one = Rect {
            left: 10,
            top: 10,
            right: 11,
            bottom: 11,
        };
        assert_eq!(strip(Side::Right, one), one);
        assert_eq!(strip(Side::Bottom, one), one);
    }

    #[test]
    fn files_are_answered_with_copy_until_they_cross() {
        let all = 1 | 2 | 4;
        assert_eq!(effect(true, false, all), DROPEFFECT_COPY);
        assert_eq!(
            effect(true, false, 2),
            DROPEFFECT_NONE,
            "move only: refused"
        );
        assert_eq!(effect(true, true, all), DROPEFFECT_NONE);
        assert_eq!(effect(false, false, all), DROPEFFECT_NONE);
    }

    #[test]
    fn strips_come_back_only_after_a_release() {
        let mut armed = true;
        assert!(!want_strips(false, &mut armed));
        assert!(want_strips(true, &mut armed));
        // Crossed: the button-up went to the client, Windows may still say down.
        armed = false;
        assert!(!want_strips(true, &mut armed));
        assert!(!want_strips(true, &mut armed));
        assert!(!want_strips(false, &mut armed));
        assert!(armed);
        assert!(want_strips(true, &mut armed));
    }

    #[test]
    fn a_button_the_server_holds_counts_from_the_second_poll() {
        assert_eq!(press(false, false, false), Press::Up);
        assert_eq!(press(true, false, false), Press::Read);
        // Another program in front: Windows reads the button as up here.
        assert_eq!(press(false, true, false), Press::Up, "not before it landed");
        assert_eq!(press(false, true, true), Press::Server);
        assert_eq!(press(true, true, true), Press::Both);
        assert_eq!(press(false, false, true), Press::Up, "let go");
        assert!(!Press::Up.down());
        assert!(Press::Read.down() && Press::Server.down() && Press::Both.down());
        // Held by the server only, the holding strips go up and stay up.
        let mut up = None;
        assert_eq!(
            hold_strips(
                press(false, true, true).down(),
                false,
                &mut up,
                Instant::now()
            ),
            (true, false)
        );
    }

    #[test]
    fn strips_come_up_only_near_a_border() {
        let r = |left, top, right, bottom| crate::Rect {
            left,
            top,
            right,
            bottom,
        };
        // A strip along the left border of a 2560x1440 screen.
        let strips = [r(0, 0, 2, 1440)];
        assert!(near_strip((0, 700), &strips, 200), "on it");
        assert!(near_strip((150, 700), &strips, 200), "near it");
        assert!(
            !near_strip((1200, 700), &strips, 200),
            "a click in the middle"
        );
        assert!(!near_strip((150, 700), &[], 200), "no strips");
    }

    #[test]
    fn a_strip_is_raised_again_only_under_another_window() {
        assert!(!raise_again(0x40, 0x40), "the strip is on top");
        assert!(raise_again(0x40, 0x80), "another window over it");
        assert!(!raise_again(0x40, 0), "off the screen");
    }

    #[test]
    fn holding_strips_stay_up_after_a_crossing_until_the_buttons_are_up() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut up = None;
        assert_eq!(hold_strips(false, false, &mut up, at(0)), (false, false));
        assert_eq!(hold_strips(true, false, &mut up, at(0)), (true, false));
        // Crossed: up while the button is down, and refusing.
        assert_eq!(hold_strips(true, true, &mut up, at(40)), (true, false));
        assert_eq!(hold_strips(true, true, &mut up, at(80)), (true, false));
        // The injected button-up: still up at the next two polls, however
        // many looks come between them.
        for ms in [120, 121, 122, 123, 160] {
            assert_eq!(hold_strips(false, true, &mut up, at(ms)), (true, false));
        }
        assert_eq!(hold_strips(false, true, &mut up, at(200)), (false, true));
        assert_eq!(up, None);
        // The next press shows them again, no release needed first.
        assert_eq!(hold_strips(true, false, &mut up, at(240)), (true, false));
        // A press again during the grace starts it over.
        assert_eq!(hold_strips(false, true, &mut up, at(280)), (true, false));
        assert_eq!(hold_strips(true, true, &mut up, at(320)), (true, false));
        assert_eq!(hold_strips(false, true, &mut up, at(360)), (true, false));
        assert_eq!(hold_strips(false, true, &mut up, at(400)), (true, false));
    }

    #[test]
    fn a_thread_that_takes_long_is_left_behind() {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (running, ended) = std::sync::mpsc::channel();
        let slow = std::thread::spawn(move || {
            let _ = wait.recv();
            drop(running);
        });
        assert!(!join_within(slow, &ended, Duration::from_millis(50)));
        drop(go);
        let (running, ended) = std::sync::mpsc::channel();
        let quick = std::thread::spawn(move || drop(running));
        assert!(join_within(quick, &ended, Duration::from_secs(10)));
    }

    #[test]
    fn the_buttons_are_looked_at_seldom_only_where_a_press_is_told_of() {
        // Not told of any: a drag may begin unheard.
        assert_eq!(poll_every(false, None), POLL_MS);
        assert_eq!(poll_every(true, None), POLL_MS);
        // Told of one: the button is not down yet as it comes.
        assert_eq!(poll_every(false, Some(Duration::ZERO)), POLL_MS);
        assert_eq!(poll_every(true, Some(STIRRED * 60)), POLL_MS, "a long drag");
        assert_eq!(poll_every(false, Some(STIRRED)), REST_MS);
    }

    /// Counts the looks of a source on a client, which asks each time
    /// whether the cursor is near.
    #[cfg(windows)]
    #[derive(Default)]
    struct Looks {
        here: AtomicBool,
        looks: std::sync::atomic::AtomicU32,
        stir: std::sync::Mutex<Option<crate::source::Stir>>,
    }

    #[cfg(windows)]
    impl crate::source::CursorState for Looks {
        fn away(&self) -> bool {
            !self.here.load(Ordering::SeqCst)
        }
        fn crossings(&self) -> u64 {
            0
        }
        fn near(&self) -> bool {
            self.looks.fetch_add(1, Ordering::SeqCst);
            false
        }
        fn on_stir(&self, stir: crate::source::Stir) -> bool {
            *self.stir.lock().unwrap() = Some(stir);
            true
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_source_rests_while_the_cursor_is_away_and_looks_once_it_comes() {
        use crate::source::{DragSource, Edge, OnFiles};
        use std::sync::Arc;
        use std::time::Instant;
        let state = Arc::new(Looks::default());
        let mut source = WinSource::holding(|a| println!("{a}"));
        let edge = Edge {
            side: Side::Right,
            server_monitor: None,
        };
        let on = OnFiles::new(Box::new(|_| {}), state.clone());
        source.start(vec![edge], on).unwrap();
        let looks = || state.looks.load(Ordering::SeqCst);
        std::thread::sleep(STIRRED + Duration::from_millis(300));
        let (from, since) = (looks(), Instant::now());
        std::thread::sleep(Duration::from_secs(2));
        let most = since.elapsed().as_millis() as u32 / REST_MS + 2;
        let rested = looks() - from;
        assert!(rested <= most, "looked {rested} times, not {most}");
        // The cursor comes: more looks than the ones that rest make.
        state.here.store(true, Ordering::SeqCst);
        state.stir.lock().unwrap().as_ref().expect("told")();
        let (from, since) = (looks(), Instant::now());
        while looks() - from < 20 {
            assert!(since.elapsed() < Duration::from_secs(5), "it rests");
            std::thread::sleep(Duration::from_millis(5));
        }
        source.stop();
    }

    /// Needs a desktop, and drags the mouse there from its middle to the
    /// right edge, on whatever window that is.
    #[cfg(windows)]
    #[test]
    #[ignore = "moves the mouse with its button down"]
    fn a_strip_is_up_as_a_drag_comes_near_the_border() {
        use crate::source::{DragSource, Edge, OnFiles};
        use std::sync::Arc;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
            MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, IsWindowVisible};
        // `x` in 65535ths of the screen.
        let put = |x: i32, flags: u32| {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: x,
                        dy: 32768,
                        mouseData: 0,
                        dwFlags: flags | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_MOVE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            // SAFETY: one event, with its size.
            assert_eq!(
                unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) },
                1
            );
        };
        let class: Vec<u16> = "FloeDragStrip\0".encode_utf16().collect();
        let up = || unsafe {
            let strip = FindWindowW(class.as_ptr(), std::ptr::null());
            assert!(!strip.is_null());
            IsWindowVisible(strip) != 0
        };
        let state = Arc::new(Looks::default());
        state.here.store(true, Ordering::SeqCst);
        let mut source = WinSource::holding(|a| println!("{a}"));
        let edge = Edge {
            side: Side::Right,
            server_monitor: None,
        };
        let on = OnFiles::new(Box::new(|_| {}), state.clone());
        put(32768, 0);
        source.start(vec![edge], on).unwrap();
        let mut took = Vec::new();
        for i in 0..20 {
            put(32768, MOUSEEVENTF_LEFTDOWN);
            // Another part of the time between two looks each time.
            std::thread::sleep(Duration::from_millis(150 + 7 * i));
            assert!(!up(), "up in the middle of the screen");
            let since = Instant::now();
            // Told of twice, as `Approach` does: the first look may come
            // before Windows has the cursor there.
            for x in [65000, 65100] {
                put(x, 0);
                state.stir.lock().unwrap().as_ref().expect("told")();
                std::thread::sleep(Duration::from_millis(1));
            }
            while !up() {
                assert!(since.elapsed() < Duration::from_secs(5), "it stays down");
                std::thread::yield_now();
            }
            took.push(since.elapsed());
            put(32768, MOUSEEVENTF_LEFTUP);
            std::thread::sleep(Duration::from_millis(150));
            assert!(!up(), "up with no button down");
        }
        source.stop();
        took.sort();
        println!("up after {took:?}");
        assert!(took[10] < Duration::from_millis(5), "{took:?}");
    }

    #[test]
    fn a_report_that_comes_after_the_stop_does_not_stand() {
        let stopped = AtomicBool::new(false);
        let told = std::cell::RefCell::new(Vec::new());
        let files = vec![PathBuf::from("a")];
        assert!(report(
            &stopped,
            |f| told.borrow_mut().push(f),
            files.clone()
        ));
        assert_eq!(told.take(), std::slice::from_ref(&files));
        // Stopped while it is made: taken back.
        let slow = |f: Vec<PathBuf>| {
            stopped.store(true, Ordering::SeqCst);
            told.borrow_mut().push(f);
        };
        assert!(!report(&stopped, slow, files.clone()));
        assert_eq!(told.take(), [files.clone(), Vec::new()]);
        // Stopped before: not made.
        assert!(!report(&stopped, |f| told.borrow_mut().push(f), files));
        assert!(told.take().is_empty());
    }
}
