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
//! `begin` puts a small, almost transparent topmost window (the "grip") under
//! the cursor, the core injects the button-down onto it, and the drag starts
//! from that press. Pressed on another program's window instead, the press
//! gives that window the mouse capture (a selection rectangle on the desktop,
//! say) and `DoDragDrop` on this thread never follows the mouse: tried on
//! Windows 11, no drop and no end. Then the core moves the cursor as usual
//! and injects the button-up once the files are complete, which drops them
//! where the cursor is.
//!
//! The files do not exist yet when the drag starts; programs read the paths
//! when they are dropped on.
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
//! its own progress window; the drag thread then serves its reads, if any,
//! until it calls `EndOperation`.

use std::time::Duration;

const MK_LBUTTON: u32 = 0x1;
const MK_RBUTTON: u32 = 0x2;
const MK_MBUTTON: u32 = 0x10;
const MK_BUTTONS: u32 = MK_LBUTTON | MK_RBUTTON | MK_MBUTTON;

/// How long the drag waits for Windows to report the injected button-down
/// before it gives up (cancels): the drop source must see a button held
/// before a release means "drop". The grip waits as long for the press.
const ARM_WAIT: Duration = Duration::from_secs(2);
/// Width and height of the grip, in pixels, centred on the cursor.
const GRIP: i32 = 64;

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
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    use clip::files::cloud_win::{self, Placed};
    use clip::files::virtual_win::{AddRef, Contents, Offered, QueryInterface, query};
    use windows_sys::Win32::Foundation::{
        DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HWND, LPARAM, LRESULT,
        POINT, S_OK, WPARAM,
    };
    use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Ole::{
        CF_HDROP, DROPEFFECT_COPY, DoDragDrop, OleInitialize, OleUninitialize,
    };
    use windows_sys::Win32::UI::Shell::CFSTR_FILEDESCRIPTORW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
        GetMessageW, HWND_TOPMOST, IDC_ARROW, KillTimer, LWA_ALPHA, LoadCursorW, MA_NOACTIVATE,
        MSG, RegisterClassExW, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetLayeredWindowAttributes,
        SetTimer, SetWindowPos, ShowWindow, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEACTIVATE,
        WM_RBUTTONDOWN, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
    };
    use windows_sys::core::{BOOL, GUID, HRESULT};

    use super::{ARM_WAIT, GRIP, Hold, Step};
    use crate::Log;
    use crate::sink::DragSink;
    use crate::stream::Feed;

    const IID_IDROPSOURCE: GUID = GUID::from_u128(0x00000121_0000_0000_c000_000000000046);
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
        log: Log,
    }

    impl WinSink {
        pub fn new(log: Log) -> WinSink {
            WinSink { current: None, log }
        }
    }

    impl WinSink {
        fn start(&mut self, offer: Offer) -> Result<(), String> {
            if let Some((cancelled, thread)) = self.current.take() {
                // A drag before this one may still be finishing its drop (the
                // target copies before `DoDragDrop` returns); it ends alone.
                cancelled.store(true, Ordering::SeqCst);
                drop(thread);
            }
            let cancelled = Arc::new(AtomicBool::new(false));
            let (tx, rx) = mpsc::sync_channel(1);
            let flag = cancelled.clone();
            let log = self.log;
            let thread = thread::Builder::new()
                .name("drag-sink".into())
                .spawn(move || drag_thread(offer, flag, tx, log))
                .map_err(|e| format!("starting the drag thread: {e}"))?;
            match rx.recv() {
                Ok(Ok(())) => {
                    self.current = Some((cancelled, thread));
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

        /// The press must land on the grip `begin` puts under the cursor.
        fn press_after_begin(&self) -> bool {
            true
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

    /// Makes the grip, shown under the cursor.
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
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                at.x - GRIP / 2,
                at.y - GRIP / 2,
                GRIP,
                GRIP,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            Ok(hwnd)
        }
    }

    /// Runs this thread's messages until the grip is pressed (true), or
    /// `cancelled` or [`ARM_WAIT`] passed (false).
    fn wait_press(cancelled: &AtomicBool) -> bool {
        let start = Instant::now();
        // SAFETY: a thread timer, so the loop below wakes up to look at the
        // flag and the time; killed before returning.
        let timer = unsafe { SetTimer(null_mut(), 0, 20, None) };
        let mut msg: MSG = unsafe { zeroed() };
        let pressed = loop {
            if PRESSED.with(|p| p.get()) {
                break true;
            }
            if cancelled.load(Ordering::SeqCst) || start.elapsed() >= ARM_WAIT {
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
        cancelled: Arc<AtomicBool>,
        ready: mpsc::SyncSender<Result<(), String>>,
        log: Log,
    ) {
        // SAFETY: once on this thread, undone at the end of it.
        let hr = unsafe { OleInitialize(null()) };
        if hr < 0 {
            let _ = ready.send(Err(format!("OleInitialize failed: {hr:#010x}")));
            return;
        }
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
        let pressed = wait_press(&cancelled);
        // Out of the way of the targets below; the press is ours already.
        unsafe { ShowWindow(grip, SW_HIDE) };
        if pressed {
            let streamed = contents.as_ref().map(|c| c.feed().id());
            let data = Offered::new(formats, contents, "file drag", log);
            let source = DropSource::create(cancelled);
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
            match hr {
                DRAGDROP_S_DROP if effect != 0 => {
                    log(format_args!("file drag: dropped {items} item(s)"))
                }
                DRAGDROP_S_DROP => log(format_args!("file drag: let go where nothing takes files")),
                DRAGDROP_S_CANCEL => log(format_args!("file drag: cancelled")),
                _ => log(format_args!("file drag: DoDragDrop failed: {hr:#010x}")),
            }
            if let Some(id) = streamed
                && data.started()
            {
                log(format_args!(
                    "file drag: the target reads copy {id:016x} in the background"
                ));
                pump_until(|| data.ended() || !data.shared());
            }
            drop(data);
            // SAFETY: the reference `create` made.
            unsafe { DropSource::release(source as *mut c_void) };
        } else if !cancelled.load(Ordering::SeqCst) {
            log(format_args!(
                "file drag: the button-down never came; no drag"
            ));
        }
        // SAFETY: what this thread made, taken down on it.
        unsafe {
            DestroyWindow(grip);
            OleUninitialize();
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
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
        hold: RefCell<Hold>,
        started: Instant,
    }

    impl DropSource {
        fn create(cancelled: Arc<AtomicBool>) -> *mut DropSource {
            Box::into_raw(Box::new(DropSource {
                vtbl: &DROP_SOURCE_VTBL,
                refs: AtomicU32::new(1),
                cancelled,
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

        unsafe extern "system" fn give_feedback(_this: *mut c_void, _effect: u32) -> HRESULT {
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
}
