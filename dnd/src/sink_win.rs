//! Windows drag sink: a native drag of the files coming from the server.
//!
//! [`WinSink::begin`] runs `DoDragDrop` on a thread of its own (an OLE
//! single-threaded apartment) with a data object that offers `CF_HDROP` and
//! `Preferred DropEffect` = copy, and allows only copying: the files stay in
//! Floe's incoming folder. The drop source follows the mouse buttons Windows
//! reports, which are the injected ones. `cancel` sets a flag the drop
//! source answers with `DRAGDROP_S_CANCEL`, so the button-up that follows it
//! drops nothing.
//!
//! The sink asks for the press after `begin` ([`WinSink::press_after_begin`]):
//! `begin` puts an almost transparent topmost window (the "grip") over the
//! whole monitor the cursor is on, the core injects the button-down onto it,
//! and the drag starts from that press; the grip goes as soon as it has it.
//! It covers the monitor, not only the cursor, as the cursor goes on moving
//! between the two: a quick move took it off a small grip before the press.
//! Pressed on another program's window instead, the press
//! gives that window the mouse capture (a selection rectangle on the desktop,
//! say) and `DoDragDrop` on this thread never follows the mouse: tried on
//! Windows 11, no drop and no end. Then the core moves the cursor as usual
//! and injects the button-up once the files are complete, which drops them
//! where the cursor is.
//!
//! The files do not exist yet when the drag starts; programs read the paths
//! when they are dropped on.
//!
//! The drag shows an image (`IDragSourceHelper`): the icon of the first
//! item's type, by its name, with the number of items on it when there are
//! more. Without one the drag goes on as it is.
//!
//! A drag begun with [`crate::sink::DragSink::begin_streamed`] (every one,
//! once the core knows what its copy holds) is offered as placeholders
//! instead: `CF_HDROP` of files named and sized as the copy's that Windows
//! fills while they come ([`clip::files::cloud_win`]). When there can be
//! none, it is offered as virtual files: `FileGroupDescriptorW` (names with
//! their sub-folders, sizes, folders) and `FileContents`, an `IStream` per
//! file that reads it while it comes ([`crate::stream::Reader`]), from
//! [`clip::files::virtual_win`]; programs that take only paths do not take
//! those. Either way the data object answers `IDataObjectAsyncCapability`,
//! so Explorer ends the drag at the drop and copies in the background with
//! its own progress window; the drag thread then serves the data object,
//! if read, until it calls `EndOperation` (the streams are read on threads
//! of the multithreaded apartment) or lets go of it. Explorer on Windows 11
//! did not call `EndOperation` but let go once its copy was over; while it
//! asks whether to replace files of the same names, it holds the object
//! and reads nothing, for as long as the question stays open. The thread
//! lets go in any case [`KEPT_AFTER_DROP`] after the drop with the copy all
//! in ([`served`]), so that the copy does not stay for good; a copy
//! Explorer reads after that is not found. A drop nothing took has its
//! placeholders removed at once ([`clip::files::cloud_win::unwanted`]).

use std::time::Duration;

use crate::sink::KEPT_AFTER_DROP;

const MK_LBUTTON: u32 = 0x1;
const MK_RBUTTON: u32 = 0x2;
const MK_MBUTTON: u32 = 0x10;
const MK_BUTTONS: u32 = MK_LBUTTON | MK_RBUTTON | MK_MBUTTON;

/// How long the drag waits for Windows to report the injected button-down
/// before it gives up (cancels): the drop source must see a button held
/// before a release means "drop". The grip waits as long for the press.
const ARM_WAIT: Duration = Duration::from_secs(2);
/// Longest `begin` waits for the grip to be under the cursor: making it asks
/// OLE and the shell, which may hang on a program that does not answer.
#[cfg(windows)]
const BEGIN_WAIT: Duration = Duration::from_secs(5);
/// Width and height of the grip, in pixels, centred on the cursor, when the
/// monitor the cursor is on cannot be had.
const GRIP: i32 = 64;
/// The count badge of the drag image, `0xRRGGBB`: Windows' own blue.
const BADGE: u32 = 0x0078d7;

/// The thread of a drag that did not start in time: while it hangs, none
/// other is started, or they would add up with every drag tried.
#[cfg(any(windows, test))]
#[derive(Default)]
struct Hung(Option<std::thread::JoinHandle<()>>);

#[cfg(any(windows, test))]
impl Hung {
    fn still(&mut self) -> bool {
        self.0.take_if(|t| t.is_finished());
        self.0.is_some()
    }
}

/// The number on the drag image of `items` items; none for one.
fn count_text(items: usize) -> Option<String> {
    match items {
        0 | 1 => None,
        2..=999 => Some(items.to_string()),
        _ => Some("999+".into()),
    }
}

/// How much of pixel (`x`, `y`) a pill `w` by `h` at (0, 0) covers, 0 to
/// 255: a rectangle with half circles at its ends, smoothed over a pixel.
fn pill(x: i32, y: i32, w: i32, h: i32) -> u8 {
    let r = h as f32 / 2.0;
    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
    let cx = px.clamp(r, (w as f32 - r).max(r));
    let d = ((px - cx).powi(2) + (py - r).powi(2)).sqrt();
    ((r - d + 0.5).clamp(0.0, 1.0) * 255.0).round() as u8
}

/// The premultiplied BGRA pixel `under` with the badge over it where it
/// covers `shape` of the pixel (0 to 255), white where the number covers
/// `text` of it.
fn over(under: u32, shape: u8, text: u8) -> u32 {
    let (shape, text) = (u32::from(shape), u32::from(text));
    let mix = |fill: u32, at: u32| {
        let colour = (fill * (255 - text) + 255 * text) / 255;
        let below = (under >> at & 0xff) * (255 - shape) / 255;
        (colour * shape / 255 + below).min(255) << at
    };
    mix(BADGE & 0xff, 0) | mix(BADGE >> 8 & 0xff, 8) | mix(BADGE >> 16 & 0xff, 16) | mix(255, 24)
}

/// What the drop source answers `QueryContinueDrag` with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Continue,
    Drop,
    Cancel,
}

/// The buttons the drag is held with, learnt from the first answer that has
/// one down.
#[derive(Debug, Default)]
struct Hold {
    buttons: u32,
}

impl Hold {
    /// The answer to `QueryContinueDrag(escape, keys)`, `waited` after the
    /// drag started. Escape and `cancel` cancel; letting go of every button
    /// the drag is held with drops; a drag that never saw a button down is
    /// cancelled after [`ARM_WAIT`] rather than dropped.
    fn step(&mut self, escape: bool, cancelled: bool, keys: u32, waited: Duration) -> Step {
        if escape || cancelled {
            return Step::Cancel;
        }
        if self.buttons == 0 {
            self.buttons = keys & MK_BUTTONS;
            if self.buttons == 0 {
                return if waited >= ARM_WAIT {
                    Step::Cancel
                } else {
                    Step::Continue
                };
            }
        }
        if keys & self.buttons == 0 {
            Step::Drop
        } else {
            Step::Continue
        }
    }
}

/// Why the drag thread stops serving a data object its target reads in
/// the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Served {
    /// The target said it is done (`EndOperation`), or let go of it.
    Ended,
    /// The drop was over with the copy all in [`KEPT_AFTER_DROP`] ago.
    Late,
}

/// Whether to stop serving the data object of a drop: the target ended
/// its background read (`ended`) or holds the object no longer
/// (`!shared`), or the drop was over with the copy all in `in_for` ago
/// (`None` while it comes), [`KEPT_AFTER_DROP`] or longer.
fn served(ended: bool, shared: bool, in_for: Option<Duration>) -> Option<Served> {
    if ended || !shared {
        Some(Served::Ended)
    } else if in_for.is_some_and(|d| d >= KEPT_AFTER_DROP) {
        Some(Served::Late)
    } else {
        None
    }
}

#[cfg(windows)]
pub use imp::WinSink;

#[cfg(windows)]
mod imp {
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::path::PathBuf;
    use std::ptr::{null, null_mut};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    use clip::files::cloud_win::{self, Placed};
    use clip::files::virtual_win::{AddRef, Contents, Offered, QueryInterface, query};
    use windows_sys::Win32::Foundation::{
        DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HWND, LPARAM, LRESULT,
        POINT, S_OK, SIZE, WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS,
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, FW_BOLD, GdiFlush, GetMonitorInfoW,
        GetTextExtentPoint32W, HBITMAP, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
        OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT, TextOutW,
    };
    use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Ole::{
        CF_HDROP, DROPEFFECT_COPY, DoDragDrop, OleInitialize, OleUninitialize,
    };
    use windows_sys::Win32::UI::Shell::{
        CFSTR_FILEDESCRIPTORW, SHDRAGIMAGE, SHFILEINFOW, SHGFI_SYSICONINDEX,
        SHGFI_USEFILEATTRIBUTES, SHGetImageList, SHIL_JUMBO,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DI_NORMAL, DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW,
        DrawIconEx, GetCursorPos, GetMessageW, GetSystemMetrics, HICON, HWND_TOPMOST, IDC_ARROW,
        KillTimer, LWA_ALPHA, LoadCursorW, MA_NOACTIVATE, MSG, RegisterClassExW, SM_CXICON,
        SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetTimer,
        SetWindowPos, ShowWindow, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEACTIVATE, WM_RBUTTONDOWN,
        WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_POPUP,
    };
    use windows_sys::core::{BOOL, GUID, HRESULT};

    use super::{
        ARM_WAIT, BEGIN_WAIT, GRIP, Hold, Hung, Served, Step, count_text, over, pill, served,
    };
    use crate::Log;
    use crate::sink::{DragSink, KEPT_AFTER_DROP, Kept, Landing, Lease, Taking};
    use crate::stream::{Feed, State};

    const IID_IDROPSOURCE: GUID = GUID::from_u128(0x00000121_0000_0000_c000_000000000046);
    const CLSID_DRAGDROPHELPER: GUID = GUID::from_u128(0x4657278a_411b_11d2_839a_00c04fd918d0);
    const IID_IDRAGSOURCEHELPER: GUID = GUID::from_u128(0xde5bf786_477a_11d2_839d_00c04fd918d0);
    const IID_IIMAGELIST: GUID = GUID::from_u128(0x46eb5926_582e_4017_9fdf_e8998daa0950);
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const ILD_TRANSPARENT: u32 = 0x1;

    // In windows-sys only with a feature this crate does not ask for.
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetFileInfoW(
            path: *const u16,
            attributes: u32,
            info: *mut SHFILEINFOW,
            size: u32,
            flags: u32,
        ) -> usize;
    }
    /// How often the drag thread looks whether the target is done reading.
    const PUMP_EVERY: u32 = 100;

    /// What a drag offers.
    enum Offer {
        /// Paths, as `CF_HDROP`.
        Paths(Vec<String>),
        /// Placeholders filled while the files come: their top-level paths,
        /// kept while the drag's data object lives.
        Placed {
            paths: Vec<String>,
            placed: Placed,
            feed: Arc<Feed>,
        },
        /// Virtual files read while they come: the `FileGroupDescriptorW`
        /// of the feed's entries, and the feed.
        Streamed {
            descriptor: Vec<u8>,
            feed: Arc<Feed>,
            items: usize,
        },
    }

    /// The Windows [`DragSink`].
    pub struct WinSink {
        /// The drag going on: its cancel flag and thread.
        current: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
        hung: Hung,
        /// Where the thread of the drag begun last keeps its lease.
        kept: Option<Arc<Kept>>,
        /// What the target under the cursor said last of the drag begun
        /// last.
        taking: Option<Arc<Taking>>,
        /// Set once the drag begun next is called off
        /// ([`DragSink::watch`]).
        off: Arc<AtomicBool>,
        log: Log,
    }

    impl WinSink {
        pub fn new(log: Log) -> WinSink {
            WinSink {
                current: None,
                hung: Hung::default(),
                kept: None,
                taking: None,
                off: Arc::default(),
                log,
            }
        }
    }

    impl WinSink {
        fn start(&mut self, offer: Offer) -> Result<(), String> {
            if self.hung.still() {
                return Err("the drag before it still hangs as it starts".into());
            }
            if let Some((cancelled, thread)) = self.current.take() {
                // A drag before this one may still be finishing its drop (the
                // target copies before `DoDragDrop` returns); it ends alone.
                cancelled.store(true, Ordering::SeqCst);
                drop(thread);
            }
            let cancelled = Arc::new(AtomicBool::new(false));
            let (tx, rx) = mpsc::sync_channel(1);
            let flags = [cancelled.clone(), self.off.clone()];
            let log = self.log;
            let kept = Arc::new(Kept::default());
            let done = kept.clone();
            let taking = Arc::new(Taking::default());
            let said = taking.clone();
            let thread = thread::Builder::new()
                .name("drag-sink".into())
                .spawn(move || {
                    // `DoDragDrop` calls the drop targets in it, and returns
                    // only once its last one was told the drag is over.
                    drag_thread(offer, flags, said, tx, log, &done);
                    done.done();
                })
                .map_err(|e| format!("starting the drag thread: {e}"))?;
            match rx.recv_timeout(BEGIN_WAIT) {
                Ok(Ok(())) => {
                    self.current = Some((cancelled, thread));
                    self.kept = Some(kept);
                    self.taking = Some(taking);
                    Ok(())
                }
                Ok(Err(e)) => {
                    let _ = thread.join();
                    Err(e)
                }
                Err(RecvTimeoutError::Timeout) => {
                    // It ends alone, without the grip, once it gets on.
                    cancelled.store(true, Ordering::SeqCst);
                    self.hung = Hung(Some(thread));
                    Err(format!(
                        "the drag did not start in {} s",
                        BEGIN_WAIT.as_secs()
                    ))
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let _ = thread.join();
                    Err("the drag thread ended".into())
                }
            }
        }
    }

    impl DragSink for WinSink {
        fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
            if paths.is_empty() {
                return Err("no files to drag".into());
            }
            let names = paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            self.start(Offer::Paths(names))
        }

        fn streams(&self) -> bool {
            true
        }

        fn begin_streamed(&mut self, paths: Vec<PathBuf>, feed: Arc<Feed>) -> Result<(), String> {
            if paths.is_empty() || feed.entries().is_empty() {
                return Err("no files to drag".into());
            }
            match cloud_win::place(&feed) {
                Ok(placed) => {
                    let paths = placed
                        .paths()
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect();
                    return self.start(Offer::Placed {
                        paths,
                        placed,
                        feed,
                    });
                }
                Err(e) => (self.log)(format_args!(
                    "file drag: no placeholders ({e}); offering virtual files"
                )),
            }
            let descriptor = clip::files::virtual_win::descriptor(feed.entries())?;
            self.start(Offer::Streamed {
                descriptor,
                feed,
                items: paths.len(),
            })
        }

        fn cancel(&mut self) {
            if let Some((cancelled, _)) = &self.current {
                // Set before this returns: the button-up the core injects
                // next is answered with a cancel, not a drop.
                cancelled.store(true, Ordering::SeqCst);
            }
        }

        fn watch(&mut self, off: Arc<AtomicBool>) {
            self.off = off;
        }

        /// The press must land on the grip `begin` puts under the cursor.
        fn press_after_begin(&self) -> bool {
            true
        }

        fn taking(&self) -> Option<bool> {
            self.taking.as_ref()?.get()
        }

        fn landing(&mut self, landing: Landing) {
            match &self.kept {
                Some(k) => k.landing(landing),
                None => drop(landing),
            }
        }

        fn keep(&mut self, lease: Lease) {
            match self.kept.take() {
                Some(k) => k.keep(lease),
                None => drop(lease),
            }
        }
    }

    thread_local! {
        /// The grip of this drag thread was pressed.
        static PRESSED: Cell<bool> = const { Cell::new(false) };
    }

    unsafe extern "system" fn grip_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                PRESSED.with(|p| p.set(true));
                0
            }
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            // SAFETY: the arguments as the system passed them.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// Makes the grip, shown over the monitor the cursor is on.
    fn show_grip() -> Result<HWND, String> {
        let class = wide("FloeDragGrip");
        // SAFETY: GetModuleHandleW(null) is this program; the class name is
        // copied by RegisterClassExW and the window is this thread's.
        unsafe {
            let instance = GetModuleHandleW(null());
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(grip_proc),
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: class.as_ptr(),
                ..zeroed()
            };
            // Fails harmlessly when a drag before this one registered it.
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
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                return Err(format!(
                    "making the drag window: {}",
                    std::io::Error::last_os_error()
                ));
            }
            // Alpha 1, not 0: a fully transparent window lets the press through.
            SetLayeredWindowAttributes(hwnd, 0, 1, LWA_ALPHA);
            let mut at = POINT { x: 0, y: 0 };
            GetCursorPos(&mut at);
            let mut monitor = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..zeroed()
            };
            let (x, y, w, h) =
                if GetMonitorInfoW(MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST), &mut monitor)
                    != 0
                {
                    let r = monitor.rcMonitor;
                    (r.left, r.top, r.right - r.left, r.bottom - r.top)
                } else {
                    (at.x - GRIP / 2, at.y - GRIP / 2, GRIP, GRIP)
                };
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            Ok(hwnd)
        }
    }

    /// Runs this thread's messages until the grip is pressed (true), or
    /// `cancelled` or [`ARM_WAIT`] passed (false).
    fn wait_press(cancelled: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        // SAFETY: a thread timer, so the loop below wakes up to look at the
        // flag and the time; killed before returning.
        let timer = unsafe { SetTimer(null_mut(), 0, 20, None) };
        let mut msg: MSG = unsafe { zeroed() };
        let pressed = loop {
            if PRESSED.with(|p| p.get()) {
                break !cancelled();
            }
            if cancelled() || start.elapsed() >= ARM_WAIT {
                break false;
            }
            // SAFETY: an ordinary message loop on this thread.
            if unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } <= 0 {
                break false;
            }
            if !(msg.hwnd.is_null() && msg.message == WM_TIMER) {
                unsafe { DispatchMessageW(&msg) };
            }
        };
        if timer != 0 {
            unsafe { KillTimer(null_mut(), timer) };
        }
        pressed
    }

    /// Runs this thread's messages (the target's calls into the data object
    /// and its streams come through them) until `done`.
    fn pump_until(done: impl Fn() -> bool) {
        // SAFETY: a thread timer, so the loop below wakes up to look at
        // `done`; killed before returning.
        let timer = unsafe { SetTimer(null_mut(), 0, PUMP_EVERY, None) };
        let mut msg: MSG = unsafe { zeroed() };
        while !done() {
            // SAFETY: an ordinary message loop on this thread.
            if unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } <= 0 {
                break;
            }
            if !(msg.hwnd.is_null() && msg.message == WM_TIMER) {
                unsafe { DispatchMessageW(&msg) };
            }
        }
        if timer != 0 {
            unsafe { KillTimer(null_mut(), timer) };
        }
    }

    /// A clipboard format by name; an error when it cannot be had.
    fn format(name: *const u16) -> Result<u16, String> {
        // SAFETY: a NUL-terminated name.
        match unsafe { RegisterClipboardFormatW(name) } {
            0 => Err(format!(
                "registering a clipboard format: {}",
                io::Error::last_os_error()
            )),
            f => Ok(f as u16),
        }
    }

    fn drag_thread(
        offer: Offer,
        [cancelled, off]: [Arc<AtomicBool>; 2],
        taking: Arc<Taking>,
        ready: mpsc::SyncSender<Result<(), String>>,
        log: Log,
        landed: &Kept,
    ) {
        // SAFETY: once on this thread, undone at the end of it.
        let hr = unsafe { OleInitialize(null()) };
        if hr < 0 {
            let _ = ready.send(Err(format!("OleInitialize failed: {hr:#010x}")));
            return;
        }
        let picture = Picture::of(&offer);
        let placed = matches!(offer, Offer::Placed { .. });
        let made = (|| -> Result<_, String> {
            let preferred = format(wide("Preferred DropEffect").as_ptr())?;
            let copy = (preferred, DROPEFFECT_COPY.to_le_bytes().to_vec());
            Ok(match offer {
                Offer::Paths(paths) => {
                    let items = paths.len();
                    let formats = vec![(CF_HDROP, clip::files::hdrop::build(&paths)), copy];
                    (formats, None, items)
                }
                Offer::Placed {
                    paths,
                    placed,
                    feed,
                } => {
                    let items = paths.len();
                    let formats = vec![(CF_HDROP, clip::files::hdrop::build(&paths)), copy];
                    (
                        formats,
                        Some(Contents::paths(feed, Box::new(placed))),
                        items,
                    )
                }
                Offer::Streamed {
                    descriptor,
                    feed,
                    items,
                } => {
                    let formats = vec![(format(CFSTR_FILEDESCRIPTORW)?, descriptor), copy];
                    let contents = Contents::new(feed)?;
                    (formats, Some(contents), items)
                }
            })
        })();
        let (formats, contents, items) = match made {
            Ok(m) => m,
            Err(e) => {
                let _ = ready.send(Err(e));
                unsafe { OleUninitialize() };
                return;
            }
        };
        let called_off = {
            let cancelled = cancelled.clone();
            move || cancelled.load(Ordering::SeqCst) || off.load(Ordering::SeqCst)
        };
        if called_off() {
            unsafe { OleUninitialize() };
            return;
        }
        let grip = match show_grip() {
            Ok(g) => g,
            Err(e) => {
                let _ = ready.send(Err(e));
                unsafe { OleUninitialize() };
                return;
            }
        };
        let _ = ready.send(Ok(()));
        PRESSED.with(|p| p.set(false));
        let pressed = wait_press(&called_off);
        // Out of the way of the targets below; the press is ours already.
        unsafe { ShowWindow(grip, SW_HIDE) };
        if pressed {
            let feed = contents.as_ref().map(|c| c.feed().clone());
            let data = Offered::new(formats, contents, "file drag", log);
            give_image(data.as_raw(), &picture, log);
            let source = DropSource::create(cancelled, taking);
            let mut effect = 0u32;
            // SAFETY: both objects are live COM objects of this thread; OLE
            // takes its own references for the length of the call.
            let hr = unsafe {
                DoDragDrop(
                    data.as_raw(),
                    source as *mut c_void,
                    DROPEFFECT_COPY,
                    &mut effect,
                )
            };
            let taken = match hr {
                DRAGDROP_S_DROP if effect != 0 => {
                    log(format_args!("file drag: dropped {items} item(s)"));
                    landed.landed(true);
                    true
                }
                DRAGDROP_S_DROP => {
                    log(format_args!("file drag: let go where nothing takes files"));
                    landed.landed(false);
                    false
                }
                DRAGDROP_S_CANCEL => {
                    log(format_args!("file drag: cancelled"));
                    landed.landed(false);
                    false
                }
                _ => {
                    log(format_args!("file drag: DoDragDrop failed: {hr:#010x}"));
                    true
                }
            };
            if let Some(feed) = &feed {
                if placed && !taken {
                    cloud_win::unwanted(feed.id());
                }
                if data.started() {
                    serve_background(&data, feed, log);
                }
            }
            drop(feed);
            drop(data);
            // SAFETY: the reference `create` made.
            unsafe { DropSource::release(source as *mut c_void) };
        } else {
            if !called_off() {
                log(format_args!(
                    "file drag: the button-down never came; no drag"
                ));
            }
            landed.landed(false);
        }
        // SAFETY: what this thread made, taken down on it.
        unsafe {
            DestroyWindow(grip);
            OleUninitialize();
        }
    }

    /// Serves `data`, which its target reads in the background, until it
    /// is done with it ([`served`]): `feed` is the copy it reads.
    fn serve_background(data: &Offered, feed: &Feed, log: Log) {
        let id = feed.id();
        log(format_args!(
            "file drag: the target reads copy {id:016x} in the background"
        ));
        let in_since = Cell::new(None);
        let why = Cell::new(None);
        pump_until(|| {
            if in_since.get().is_none() && feed.state() != State::Coming {
                in_since.set(Some(Instant::now()));
            }
            let in_for = in_since.get().map(|t: Instant| t.elapsed());
            why.set(served(data.ended(), data.shared(), in_for));
            why.get().is_some()
        });
        if why.get() == Some(Served::Late) {
            log(format_args!(
                "file drag: the target still holds copy {id:016x} {} min after the drop with all \
                 of it in; letting go",
                KEPT_AFTER_DROP.as_secs() / 60
            ));
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    // --- Drag image -----------------------------------------------------------

    /// What the drag image shows: the icon of the type of the first item
    /// (`name`, a folder or not) and how many items there are.
    struct Picture {
        name: String,
        folder: bool,
        items: usize,
    }

    impl Picture {
        fn of(offer: &Offer) -> Picture {
            match offer {
                Offer::Paths(paths) => {
                    let first = paths.first().map(std::path::Path::new);
                    Picture {
                        name: first
                            .and_then(|p| p.file_name())
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        folder: first.is_some_and(|p| p.is_dir()),
                        items: paths.len(),
                    }
                }
                Offer::Placed { paths, feed, .. } => Picture::first(feed, paths.len()),
                Offer::Streamed { feed, items, .. } => Picture::first(feed, *items),
            }
        }

        /// The first entry of `feed` (a top-level one: folders come before
        /// what is in them), of `items` top-level ones.
        fn first(feed: &Feed, items: usize) -> Picture {
            let first = feed.entries().first();
            Picture {
                name: first.map(|e| e.name.clone()).unwrap_or_default(),
                folder: first.is_some_and(|e| e.dir),
                items,
            }
        }
    }

    /// Gives the data object `data` the image of `picture` with
    /// `IDragSourceHelper`, which stores it in the object (`SetData`) for
    /// `DoDragDrop` to show. Logs how it went; a drag without one goes on.
    fn give_image(data: *mut c_void, picture: &Picture, log: Log) {
        let image = match drag_image(picture) {
            Ok(i) => i,
            Err(e) => {
                log(format_args!("file drag: no drag image: {e}"));
                return;
            }
        };
        // SAFETY: a COM object of this thread (OLE is initialized on it),
        // called through its table as `IDragSourceHelper` lays it out; the
        // helper owns the bitmap once it took it.
        let hr = unsafe {
            let mut helper: *mut c_void = null_mut();
            let hr = CoCreateInstance(
                &CLSID_DRAGDROPHELPER,
                null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_IDRAGSOURCEHELPER,
                &mut helper,
            );
            if hr < 0 || helper.is_null() {
                hr
            } else {
                let vtable = *(helper as *const *const usize);
                // IDragSourceHelper::InitializeFromBitmap, fourth in the table.
                let init: unsafe extern "system" fn(
                    *mut c_void,
                    *const SHDRAGIMAGE,
                    *mut c_void,
                ) -> HRESULT = std::mem::transmute(*vtable.add(3));
                let hr = init(helper, &image, data);
                release(helper);
                hr
            }
        };
        if hr < 0 {
            // SAFETY: the bitmap `drag_image` made, not taken.
            unsafe { DeleteObject(image.hbmpDragImage) };
        }
        log(format_args!(
            "file drag: drag image of {} item(s): {hr:#010x}",
            picture.items
        ));
    }

    /// `IUnknown::Release` of the COM object `p`.
    unsafe fn release(p: *mut c_void) {
        // SAFETY: as the caller says, `p` is a live COM object.
        unsafe {
            let vtable = *(p as *const *const usize);
            let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*vtable.add(2));
            release(p);
        }
    }

    /// A 32-bit top-down bitmap `w` by `h`, all clear, and its pixels.
    fn bitmap(w: i32, h: i32) -> Result<(HBITMAP, *mut u32), String> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                // SAFETY: plain numbers.
                ..unsafe { zeroed() }
            },
            // SAFETY: plain numbers.
            ..unsafe { zeroed() }
        };
        let mut bits: *mut c_void = null_mut();
        // SAFETY: `info` describes the bitmap; Windows hands its pixels.
        let bitmap = unsafe {
            CreateDIBSection(null_mut(), &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0)
        };
        if bitmap.is_null() || bits.is_null() {
            return Err(format!("CreateDIBSection: {}", io::Error::last_os_error()));
        }
        Ok((bitmap, bits as *mut u32))
    }

    /// The icon the shell shows for `picture`'s type, from its largest
    /// image list (256 px), by name only: the item need not exist.
    fn type_icon(picture: &Picture) -> Result<HICON, String> {
        let name = wide(if picture.name.is_empty() {
            "file"
        } else {
            &picture.name
        });
        let attributes = if picture.folder {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_NORMAL
        };
        // SAFETY: a NUL-terminated name and a buffer of the size given; the
        // image list is a COM object called through its table as
        // `IImageList` lays it out, released after.
        unsafe {
            let mut info: SHFILEINFOW = zeroed();
            let list = SHGetFileInfoW(
                name.as_ptr(),
                attributes,
                &mut info,
                size_of::<SHFILEINFOW>() as u32,
                SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES,
            );
            if list == 0 {
                return Err("SHGetFileInfoW found no icon".into());
            }
            let mut images: *mut c_void = null_mut();
            let hr = SHGetImageList(SHIL_JUMBO as i32, &IID_IIMAGELIST, &mut images);
            if hr < 0 || images.is_null() {
                return Err(format!("SHGetImageList failed: {hr:#010x}"));
            }
            let vtable = *(images as *const *const usize);
            // IImageList::GetIcon, eleventh in the table.
            let get_icon: unsafe extern "system" fn(*mut c_void, i32, u32, *mut HICON) -> HRESULT =
                std::mem::transmute(*vtable.add(10));
            let mut icon: HICON = null_mut();
            let hr = get_icon(images, info.iIcon, ILD_TRANSPARENT, &mut icon);
            release(images);
            if hr < 0 || icon.is_null() {
                return Err(format!("IImageList::GetIcon failed: {hr:#010x}"));
            }
            Ok(icon)
        }
    }

    /// The drag image of `picture`: its icon twice the size of a large
    /// icon, the cursor in the middle, the count at the bottom right.
    fn drag_image(picture: &Picture) -> Result<SHDRAGIMAGE, String> {
        // SAFETY: a plain query.
        let side = 2 * unsafe { GetSystemMetrics(SM_CXICON) }.max(16);
        let icon = type_icon(picture)?;
        let made = bitmap(side, side);
        // SAFETY: the bitmap and the icon are this function's; the memory
        // device context draws into the bitmap and goes before it is handed
        // on.
        unsafe {
            let (image, pixels) = match made {
                Ok(m) => m,
                Err(e) => {
                    DestroyIcon(icon);
                    return Err(e);
                }
            };
            let dc = CreateCompatibleDC(null_mut());
            let old = SelectObject(dc, image);
            DrawIconEx(dc, 0, 0, icon, side, side, 0, null_mut(), DI_NORMAL);
            DestroyIcon(icon);
            GdiFlush();
            if let Some(text) = count_text(picture.items) {
                paint_count(dc, pixels, side, &text);
            }
            SelectObject(dc, old);
            DeleteDC(dc);
            Ok(SHDRAGIMAGE {
                sizeDragImage: SIZE { cx: side, cy: side },
                ptOffset: POINT {
                    x: side / 2,
                    y: side / 2,
                },
                hbmpDragImage: image,
                crColorKey: 0xffff_ffff,
            })
        }
    }

    /// Paints `text` on a badge at the bottom right of the `side` by `side`
    /// premultiplied pixels `image`. The number is drawn white on black
    /// into a bitmap of its own first, as GDI text leaves no alpha: its
    /// brightness is how much of each pixel it covers.
    ///
    /// # Safety
    /// `dc` is a memory device context of this thread; `image` holds
    /// `side * side` pixels.
    unsafe fn paint_count(dc: *mut c_void, image: *mut u32, side: i32, text: &str) {
        let h = side * 3 / 8;
        let face = wide("Segoe UI");
        let text: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: as the caller says; everything made here goes here.
        unsafe {
            let font = CreateFontW(
                -(h * 3 / 4),
                0,
                0,
                0,
                FW_BOLD as i32,
                0,
                0,
                0,
                u32::from(DEFAULT_CHARSET),
                u32::from(OUT_DEFAULT_PRECIS),
                u32::from(CLIP_DEFAULT_PRECIS),
                u32::from(ANTIALIASED_QUALITY),
                u32::from(DEFAULT_PITCH),
                face.as_ptr(),
            );
            let old_font = SelectObject(dc, font);
            let mut size = SIZE { cx: 0, cy: 0 };
            GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &mut size);
            let w = (size.cx + h / 2).max(h).min(side);
            if let Ok((badge, cover)) = bitmap(w, h) {
                let old = SelectObject(dc, badge);
                SetTextColor(dc, 0x00ff_ffff);
                SetBkMode(dc, TRANSPARENT as i32);
                TextOutW(
                    dc,
                    (w - size.cx) / 2,
                    (h - size.cy) / 2,
                    text.as_ptr(),
                    text.len() as i32,
                );
                GdiFlush();
                for y in 0..h {
                    for x in 0..w {
                        let lit = (*cover.add((y * w + x) as usize) >> 16 & 0xff) as u8;
                        let at = image.add(((side - h + y) * side + side - w + x) as usize);
                        *at = over(*at, pill(x, y, w, h), lit);
                    }
                }
                SelectObject(dc, old);
                DeleteObject(badge);
            }
            SelectObject(dc, old_font);
            DeleteObject(font);
        }
    }

    // --- IDropSource ----------------------------------------------------------

    #[repr(C)]
    struct DropSourceVtbl {
        query_interface: QueryInterface,
        add_ref: AddRef,
        release: AddRef,
        query_continue_drag: unsafe extern "system" fn(*mut c_void, BOOL, u32) -> HRESULT,
        give_feedback: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
    }

    static DROP_SOURCE_VTBL: DropSourceVtbl = DropSourceVtbl {
        query_interface: DropSource::query_interface,
        add_ref: DropSource::add_ref,
        release: DropSource::release,
        query_continue_drag: DropSource::query_continue_drag,
        give_feedback: DropSource::give_feedback,
    };

    /// Called by `DoDragDrop` on the drag thread only.
    #[repr(C)]
    struct DropSource {
        vtbl: *const DropSourceVtbl,
        refs: AtomicU32,
        cancelled: Arc<AtomicBool>,
        /// Told the effect the target under the cursor gives.
        taking: Arc<Taking>,
        hold: RefCell<Hold>,
        started: Instant,
    }

    impl DropSource {
        fn create(cancelled: Arc<AtomicBool>, taking: Arc<Taking>) -> *mut DropSource {
            Box::into_raw(Box::new(DropSource {
                vtbl: &DROP_SOURCE_VTBL,
                refs: AtomicU32::new(1),
                cancelled,
                taking,
                hold: RefCell::new(Hold::default()),
                started: Instant::now(),
            }))
        }

        unsafe fn this<'a>(p: *mut c_void) -> &'a DropSource {
            // SAFETY: the pointer `create` handed out, alive while referenced.
            unsafe { &*(p as *const DropSource) }
        }

        unsafe extern "system" fn query_interface(
            this: *mut c_void,
            riid: *const GUID,
            out: *mut *mut c_void,
        ) -> HRESULT {
            // SAFETY: as COM passes them.
            unsafe { query(this, riid, out, &IID_IDROPSOURCE, Self::add_ref) }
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
                    drop(Box::from_raw(this as *mut DropSource));
                }
                left
            }
        }

        unsafe extern "system" fn query_continue_drag(
            this: *mut c_void,
            escape: BOOL,
            keys: u32,
        ) -> HRESULT {
            // SAFETY: see `this`.
            let me = unsafe { Self::this(this) };
            let cancelled = me.cancelled.load(Ordering::SeqCst);
            let waited = me.started.elapsed();
            match me
                .hold
                .borrow_mut()
                .step(escape != 0, cancelled, keys, waited)
            {
                Step::Continue => S_OK,
                Step::Drop => DRAGDROP_S_DROP,
                Step::Cancel => DRAGDROP_S_CANCEL,
            }
        }

        /// After every move over the targets: `effect` is none where
        /// nothing takes the drop.
        unsafe extern "system" fn give_feedback(this: *mut c_void, effect: u32) -> HRESULT {
            // SAFETY: see `this`.
            unsafe { Self::this(this) }.taking.set(Some(effect != 0));
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Duration = Duration::ZERO;

    #[test]
    fn letting_go_of_the_held_button_drops() {
        let mut h = Hold::default();
        assert_eq!(h.step(false, false, MK_LBUTTON, NOW), Step::Continue);
        assert_eq!(h.step(false, false, MK_LBUTTON | 0x4, NOW), Step::Continue);
        assert_eq!(h.step(false, false, 0x4, NOW), Step::Drop, "shift alone");
    }

    #[test]
    fn a_right_button_drag_follows_the_right_button() {
        let mut h = Hold::default();
        assert_eq!(h.step(false, false, MK_RBUTTON, NOW), Step::Continue);
        assert_eq!(h.step(false, false, MK_LBUTTON, NOW), Step::Drop);
    }

    #[test]
    fn cancel_and_escape_win_over_a_release() {
        let mut h = Hold::default();
        assert_eq!(h.step(false, false, MK_LBUTTON, NOW), Step::Continue);
        assert_eq!(h.step(false, true, 0, NOW), Step::Cancel);
        let mut h = Hold::default();
        assert_eq!(h.step(true, false, MK_LBUTTON, NOW), Step::Cancel);
    }

    #[test]
    fn no_button_yet_waits_then_cancels_never_drops() {
        let mut h = Hold::default();
        assert_eq!(h.step(false, false, 0, NOW), Step::Continue);
        assert_eq!(h.step(false, false, 0, ARM_WAIT / 2), Step::Continue);
        assert_eq!(h.step(false, false, 0, ARM_WAIT), Step::Cancel);
        let mut h = Hold::default();
        assert_eq!(h.step(false, false, 0, NOW), Step::Continue);
        assert_eq!(h.step(false, false, MK_MBUTTON, NOW), Step::Continue);
        assert_eq!(h.step(false, false, 0, NOW), Step::Drop);
    }

    #[test]
    fn a_background_read_is_served_until_done_or_an_hour_after_the_drop_with_the_copy_in() {
        let hour = KEPT_AFTER_DROP;
        let minute = Duration::from_secs(60);
        assert_eq!(served(false, true, None), None, "still coming");
        assert_eq!(served(false, true, Some(NOW)), None, "just in");
        assert_eq!(served(false, true, Some(hour - minute)), None);
        assert_eq!(served(true, true, None), Some(Served::Ended));
        assert_eq!(served(false, false, None), Some(Served::Ended), "let go of");
        assert_eq!(served(false, true, Some(hour)), Some(Served::Late));
        assert_eq!(
            served(true, true, Some(hour)),
            Some(Served::Ended),
            "the target's word first"
        );
    }

    #[test]
    fn a_drag_thread_hangs_until_it_ends() {
        let mut hung = Hung::default();
        assert!(!hung.still());
        let (go, wait) = std::sync::mpsc::channel::<()>();
        hung.0 = Some(std::thread::spawn(move || wait.recv().unwrap_or(())));
        assert!(hung.still());
        assert!(hung.still(), "asked again");
        drop(go);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while hung.still() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!hung.still());
    }

    #[test]
    fn the_count_shows_from_two_items() {
        assert_eq!(count_text(0), None);
        assert_eq!(count_text(1), None);
        assert_eq!(count_text(2).as_deref(), Some("2"));
        assert_eq!(count_text(999).as_deref(), Some("999"));
        assert_eq!(count_text(1000).as_deref(), Some("999+"));
    }

    #[test]
    fn the_pill_covers_its_middle_and_not_its_corners() {
        let (w, h) = (40, 20);
        assert_eq!(pill(20, 10, w, h), 255);
        assert_eq!(pill(20, 0, w, h), 255, "the straight top edge");
        assert_eq!(pill(0, 0, w, h), 0);
        assert_eq!(pill(w - 1, h - 1, w, h), 0);
        assert_eq!(pill(1, 10, w, h), 255, "the left end, in the middle");
        let edge = pill(1, 4, w, h);
        assert!(edge > 0 && edge < 255, "smoothed: {edge}");
        assert_eq!(pill(10, 10, 12, 20), 255, "narrower than tall");
    }

    #[test]
    fn the_badge_goes_over_what_is_under_it() {
        let under = 0x8040_2010;
        assert_eq!(over(under, 0, 0), under);
        assert_eq!(over(under, 0, 255), under, "no badge, no number");
        assert_eq!(over(under, 255, 0), 0xff00_78d7);
        assert_eq!(over(0, 255, 255), 0xffff_ffff);
        assert_eq!(over(0, 51, 0), 0x3300_182b, "a fifth of the badge");
    }
}
