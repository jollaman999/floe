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
//! once the core knows what its copy holds) is offered as virtual files
//! instead: `FileGroupDescriptorW` (names with
//! their sub-folders, sizes, folders) and `FileContents`, an `IStream` per
//! file that reads it while it comes ([`crate::stream::Reader`]). The data
//! object answers `IDataObjectAsyncCapability`, so Explorer ends the drag at
//! the drop and copies in the background with its own progress window; the
//! drag thread then serves its reads until it calls `EndOperation`. Programs
//! that take only paths do not take such a drag.

use std::time::Duration;

use clip::files::Entry;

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

/// Size of a packed `FILEDESCRIPTORW`, and where its fields are.
const DESCRIPTOR: usize = 592;
const AT_ATTRIBUTES: usize = 36;
const AT_SIZE_HIGH: usize = 64;
const AT_SIZE_LOW: usize = 68;
const AT_NAME: usize = 72;
/// UTF-16 units in `cFileName`, the closing NUL included.
const NAME_MAX: usize = 260;
const FD_ATTRIBUTES: u32 = 0x4;
const FD_FILESIZE: u32 = 0x40;
const FD_PROGRESSUI: u32 = 0x4000;
const FD_UNICODE: u32 = 0x8000_0000;
const ATTRIBUTE_DIRECTORY: u32 = 0x10;
const ATTRIBUTE_NORMAL: u32 = 0x80;

/// The `FileGroupDescriptorW` of `entries`: each with its path under the
/// drop folder (`\` between parts), its 64-bit size, and folders marked
/// as such. An error when a path does not fit `cFileName`.
fn descriptor(entries: &[Entry]) -> Result<Vec<u8>, String> {
    let count = u32::try_from(entries.len()).map_err(|_| "too many entries".to_string())?;
    let mut out = Vec::with_capacity(4 + entries.len() * DESCRIPTOR);
    out.extend_from_slice(&count.to_le_bytes());
    for e in entries {
        let mut d = [0u8; DESCRIPTOR];
        let (flags, attributes) = if e.dir {
            (FD_ATTRIBUTES | FD_UNICODE, ATTRIBUTE_DIRECTORY)
        } else {
            (
                FD_ATTRIBUTES | FD_FILESIZE | FD_PROGRESSUI | FD_UNICODE,
                ATTRIBUTE_NORMAL,
            )
        };
        d[..4].copy_from_slice(&flags.to_le_bytes());
        d[AT_ATTRIBUTES..AT_ATTRIBUTES + 4].copy_from_slice(&attributes.to_le_bytes());
        d[AT_SIZE_HIGH..AT_SIZE_HIGH + 4].copy_from_slice(&((e.size >> 32) as u32).to_le_bytes());
        d[AT_SIZE_LOW..AT_SIZE_LOW + 4].copy_from_slice(&(e.size as u32).to_le_bytes());
        let name: Vec<u16> = e.name.replace('/', "\\").encode_utf16().collect();
        if name.len() >= NAME_MAX {
            return Err(format!(
                "{:?} is longer than the {} characters a virtual file may have",
                e.name,
                NAME_MAX - 1
            ));
        }
        for (i, u) in name.iter().enumerate() {
            let at = AT_NAME + i * 2;
            d[at..at + 2].copy_from_slice(&u.to_le_bytes());
        }
        out.extend_from_slice(&d);
    }
    Ok(out)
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

#[cfg(windows)]
pub use imp::WinSink;

#[cfg(windows)]
mod imp {
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::io::{self, Read, Seek, SeekFrom};
    use std::mem::{offset_of, size_of, zeroed};
    use std::path::PathBuf;
    use std::ptr::{null, null_mut};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    use windows_sys::Win32::Foundation::{
        DATA_S_SAMEFORMATETC, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS,
        DV_E_FORMATETC, DV_E_LINDEX, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY,
        E_POINTER, GlobalFree, HWND, LPARAM, LRESULT, OLE_E_ADVISENOTSUPPORTED, POINT, S_FALSE,
        S_OK, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION, STG_E_INVALIDPOINTER, STG_E_READFAULT,
        WPARAM,
    };
    use windows_sys::Win32::System::Com::{
        CoTaskMemAlloc, DATADIR_GET, DVASPECT_CONTENT, FORMATETC, STATFLAG_NONAME, STATSTG,
        STGM_READ, STGMEDIUM, STGTY_STREAM, STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET,
        TYMED_HGLOBAL, TYMED_ISTREAM,
    };
    use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows_sys::Win32::System::Ole::{
        CF_HDROP, DROPEFFECT_COPY, DoDragDrop, OleInitialize, OleUninitialize, ReleaseStgMedium,
    };
    use windows_sys::Win32::UI::Shell::{
        CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI,
        FD_UNICODE, FILEDESCRIPTORW, SHCreateStdEnumFmtEtc,
    };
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
    use crate::stream::{Feed, Reader};

    const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
    const IID_IDATAOBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);
    const IID_IDROPSOURCE: GUID = GUID::from_u128(0x00000121_0000_0000_c000_000000000046);
    const IID_IDATAOBJECTASYNC: GUID = GUID::from_u128(0x3d8b0590_f691_11d2_8ea9_006097df5bd4);
    const IID_ISEQUENTIALSTREAM: GUID = GUID::from_u128(0x0c733a30_2a1c_11ce_ade5_00aa0044773d);
    const IID_ISTREAM: GUID = GUID::from_u128(0x0000000c_0000_0000_c000_000000000046);
    /// Largest format another program may store with `SetData`.
    const SET_DATA_MAX: usize = 16 << 20;
    const VARIANT_TRUE: BOOL = -1;
    /// `HRESULT_FROM_WIN32(ERROR_TIMEOUT)`.
    const E_TIMEOUT: HRESULT = 0x8007_05b4_u32 as HRESULT;
    /// How often the drag thread looks whether the target is done reading.
    const PUMP_EVERY: u32 = 100;

    // The layout `super::descriptor` writes by hand.
    const _: () = {
        assert!(size_of::<FILEDESCRIPTORW>() == super::DESCRIPTOR);
        assert!(offset_of!(FILEDESCRIPTORW, dwFileAttributes) == super::AT_ATTRIBUTES);
        assert!(offset_of!(FILEDESCRIPTORW, nFileSizeHigh) == super::AT_SIZE_HIGH);
        assert!(offset_of!(FILEDESCRIPTORW, nFileSizeLow) == super::AT_SIZE_LOW);
        assert!(offset_of!(FILEDESCRIPTORW, cFileName) == super::AT_NAME);
        assert!(FD_ATTRIBUTES as u32 == super::FD_ATTRIBUTES);
        assert!(FD_FILESIZE as u32 == super::FD_FILESIZE);
        assert!(FD_PROGRESSUI as u32 == super::FD_PROGRESSUI);
        assert!(FD_UNICODE as u32 == super::FD_UNICODE);
    };

    /// What a drag offers.
    enum Offer {
        /// Paths, as `CF_HDROP`.
        Paths(Vec<String>),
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
            let descriptor = super::descriptor(feed.entries())?;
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
                Offer::Streamed {
                    descriptor,
                    feed,
                    items,
                } => {
                    let formats = vec![(format(CFSTR_FILEDESCRIPTORW)?, descriptor), copy];
                    let contents = Contents {
                        format: format(CFSTR_FILECONTENTS)?,
                        feed,
                    };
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
            let streamed = contents.as_ref().map(|c| c.feed.id());
            let data = DataObject::create(formats, contents, log);
            let source = DropSource::create(cancelled);
            let mut effect = 0u32;
            // SAFETY: both objects are live COM objects of this thread; OLE
            // takes its own references for the length of the call.
            let hr = unsafe {
                DoDragDrop(
                    data as *mut c_void,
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
            // SAFETY: `data` is alive until the release below.
            let me = unsafe { DataObject::this(data as *mut c_void) };
            if let Some(id) = streamed
                && me.started.load(Ordering::SeqCst)
            {
                log(format_args!(
                    "file drag: the target reads copy {id:016x} in the background"
                ));
                pump_until(|| {
                    me.ended.load(Ordering::SeqCst) || me.refs.load(Ordering::SeqCst) <= 1
                });
            }
            // SAFETY: the references `create` made.
            unsafe {
                DataObject::release(data as *mut c_void);
                DropSource::release(source as *mut c_void);
            }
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

    fn same_guid(a: &GUID, b: &GUID) -> bool {
        a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
    }

    type QueryInterface =
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
    type AddRef = unsafe extern "system" fn(*mut c_void) -> u32;

    /// `out` = `this` with a reference added, when `riid` is IUnknown or `iid`.
    unsafe fn query(
        this: *mut c_void,
        riid: *const GUID,
        out: *mut *mut c_void,
        iid: &GUID,
        add_ref: AddRef,
    ) -> HRESULT {
        if out.is_null() || riid.is_null() {
            return E_POINTER;
        }
        // SAFETY: checked for null; COM passes valid pointers.
        unsafe {
            if same_guid(&*riid, &IID_IUNKNOWN) || same_guid(&*riid, iid) {
                add_ref(this);
                *out = this;
                S_OK
            } else {
                *out = null_mut();
                E_NOINTERFACE
            }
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

    // --- IDataObject ----------------------------------------------------------

    #[repr(C)]
    struct DataObjectVtbl {
        query_interface: QueryInterface,
        add_ref: AddRef,
        release: AddRef,
        get_data:
            unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> HRESULT,
        get_data_here:
            unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> HRESULT,
        query_get_data: unsafe extern "system" fn(*mut c_void, *const FORMATETC) -> HRESULT,
        get_canonical_format_etc:
            unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut FORMATETC) -> HRESULT,
        set_data: unsafe extern "system" fn(
            *mut c_void,
            *const FORMATETC,
            *const STGMEDIUM,
            BOOL,
        ) -> HRESULT,
        enum_format_etc: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT,
        d_advise: unsafe extern "system" fn(
            *mut c_void,
            *const FORMATETC,
            u32,
            *mut c_void,
            *mut u32,
        ) -> HRESULT,
        d_unadvise: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
        enum_d_advise: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    }

    static DATA_OBJECT_VTBL: DataObjectVtbl = DataObjectVtbl {
        query_interface: DataObject::query_interface,
        add_ref: DataObject::add_ref,
        release: DataObject::release,
        get_data: DataObject::get_data,
        get_data_here: DataObject::get_data_here,
        query_get_data: DataObject::query_get_data,
        get_canonical_format_etc: DataObject::get_canonical_format_etc,
        set_data: DataObject::set_data,
        enum_format_etc: DataObject::enum_format_etc,
        d_advise: DataObject::d_advise,
        d_unadvise: DataObject::d_unadvise,
        enum_d_advise: DataObject::enum_d_advise,
    };

    /// `FileContents` of a streamed drag: an `IStream` per file of `feed`,
    /// by its index in the `FileGroupDescriptorW`.
    struct Contents {
        format: u16,
        feed: Arc<Feed>,
    }

    /// The dragged files, as memory formats, and as streams when
    /// `contents`. Other programs' calls reach it on the drag thread only
    /// (COM marshals them there).
    #[repr(C)]
    struct DataObject {
        vtbl: *const DataObjectVtbl,
        /// `IDataObjectAsyncCapability`, answered when `contents`.
        async_vtbl: *const AsyncVtbl,
        refs: AtomicU32,
        /// What is offered (and listed by `EnumFormatEtc`).
        offered: Vec<(u16, Vec<u8>)>,
        /// What the drop target or the shell's drag helpers stored with
        /// `SetData` (drop descriptions, drag images and the like), given
        /// back by `GetData` but not listed.
        stored: RefCell<Vec<(u16, Vec<u8>)>>,
        contents: Option<Contents>,
        /// The target may read in the background (`SetAsyncMode`).
        async_mode: AtomicBool,
        /// The target started reading in the background (`StartOperation`).
        started: AtomicBool,
        /// ... and is done (`EndOperation`).
        ended: AtomicBool,
        log: Log,
    }

    impl DataObject {
        fn create(
            offered: Vec<(u16, Vec<u8>)>,
            contents: Option<Contents>,
            log: Log,
        ) -> *mut DataObject {
            Box::into_raw(Box::new(DataObject {
                vtbl: &DATA_OBJECT_VTBL,
                async_vtbl: &ASYNC_VTBL,
                refs: AtomicU32::new(1),
                offered,
                stored: RefCell::new(Vec::new()),
                contents,
                async_mode: AtomicBool::new(true),
                started: AtomicBool::new(false),
                ended: AtomicBool::new(false),
                log,
            }))
        }

        /// The `FileContents` format `format` asks for, if it does.
        fn contents_of(&self, format: &FORMATETC) -> Option<&Contents> {
            self.contents.as_ref().filter(|c| {
                format.cfFormat == c.format
                    && format.tymed & TYMED_ISTREAM as u32 != 0
                    && format.dwAspect == DVASPECT_CONTENT
            })
        }

        /// The stream of file `index` of `c`, with a reference for the
        /// caller.
        fn stream(&self, c: &Contents, index: i32) -> Option<*mut c_void> {
            let index = usize::try_from(index).ok()?;
            let reader = c.feed.reader(index).ok()?;
            let name = c.feed.entries()[index]
                .name
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_owned();
            Some(Stream::create(reader, name, self.log) as *mut c_void)
        }

        unsafe fn this<'a>(p: *mut c_void) -> &'a DataObject {
            // SAFETY: the pointer `create` handed out, alive while referenced.
            unsafe { &*(p as *const DataObject) }
        }

        /// The bytes for `format`, if it asks for memory of a format here.
        fn find(&self, format: &FORMATETC) -> Option<Vec<u8>> {
            if format.tymed & TYMED_HGLOBAL as u32 == 0 {
                return None;
            }
            if let Some((_, b)) = self.offered.iter().find(|(cf, _)| *cf == format.cfFormat) {
                if format.dwAspect != DVASPECT_CONTENT {
                    return None;
                }
                return Some(b.clone());
            }
            self.stored
                .borrow()
                .iter()
                .find(|(cf, _)| *cf == format.cfFormat)
                .map(|(_, b)| b.clone())
        }

        unsafe extern "system" fn query_interface(
            this: *mut c_void,
            riid: *const GUID,
            out: *mut *mut c_void,
        ) -> HRESULT {
            // SAFETY: as COM passes them; the async interface is the
            // `async_vtbl` field of the same object.
            unsafe {
                if !out.is_null()
                    && !riid.is_null()
                    && same_guid(&*riid, &IID_IDATAOBJECTASYNC)
                    && Self::this(this).contents.is_some()
                {
                    Self::add_ref(this);
                    *out = (this as *mut u8).add(offset_of!(DataObject, async_vtbl)) as *mut c_void;
                    return S_OK;
                }
                query(this, riid, out, &IID_IDATAOBJECT, Self::add_ref)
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
                    drop(Box::from_raw(this as *mut DataObject));
                }
                left
            }
        }

        unsafe extern "system" fn get_data(
            this: *mut c_void,
            format: *const FORMATETC,
            medium: *mut STGMEDIUM,
        ) -> HRESULT {
            if format.is_null() || medium.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: checked for null; COM passes valid pointers. The new
            // memory or stream belongs to the caller (no pUnkForRelease).
            unsafe {
                let me = Self::this(this);
                if let Some(c) = me.contents_of(&*format) {
                    let Some(stream) = me.stream(c, (*format).lindex) else {
                        return DV_E_LINDEX;
                    };
                    let m = &mut *medium;
                    *m = zeroed();
                    m.tymed = TYMED_ISTREAM as u32;
                    m.u.pstm = stream;
                    return S_OK;
                }
                let Some(bytes) = me.find(&*format) else {
                    return DV_E_FORMATETC;
                };
                let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1));
                if h.is_null() {
                    return E_OUTOFMEMORY;
                }
                let p = GlobalLock(h);
                if p.is_null() {
                    GlobalFree(h);
                    return E_OUTOFMEMORY;
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
                GlobalUnlock(h);
                let m = &mut *medium;
                *m = zeroed();
                m.tymed = TYMED_HGLOBAL as u32;
                m.u.hGlobal = h;
                S_OK
            }
        }

        unsafe extern "system" fn get_data_here(
            _this: *mut c_void,
            _format: *const FORMATETC,
            _medium: *mut STGMEDIUM,
        ) -> HRESULT {
            E_NOTIMPL
        }

        unsafe extern "system" fn query_get_data(
            this: *mut c_void,
            format: *const FORMATETC,
        ) -> HRESULT {
            if format.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: checked for null.
            let (me, format) = unsafe { (Self::this(this), &*format) };
            if me.contents_of(format).is_some() || me.find(format).is_some() {
                S_OK
            } else {
                DV_E_FORMATETC
            }
        }

        unsafe extern "system" fn get_canonical_format_etc(
            _this: *mut c_void,
            format_in: *const FORMATETC,
            format_out: *mut FORMATETC,
        ) -> HRESULT {
            if format_in.is_null() || format_out.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: checked for null.
            unsafe {
                *format_out = *format_in;
                (*format_out).ptd = null_mut();
            }
            DATA_S_SAMEFORMATETC
        }

        unsafe extern "system" fn set_data(
            this: *mut c_void,
            format: *const FORMATETC,
            medium: *const STGMEDIUM,
            release: BOOL,
        ) -> HRESULT {
            if format.is_null() || medium.is_null() {
                return E_INVALIDARG;
            }
            // SAFETY: checked for null; the medium is read between lock and
            // unlock, and released here when the caller gave it away.
            unsafe {
                let f = &*format;
                let m = &*medium;
                if f.tymed & TYMED_HGLOBAL as u32 == 0 || m.tymed != TYMED_HGLOBAL as u32 {
                    return E_NOTIMPL;
                }
                let h = m.u.hGlobal;
                let size = GlobalSize(h);
                let mut bytes = None;
                if size <= SET_DATA_MAX {
                    let p = GlobalLock(h);
                    if !p.is_null() {
                        bytes = Some(std::slice::from_raw_parts(p as *const u8, size).to_vec());
                        GlobalUnlock(h);
                    }
                }
                if release != 0 {
                    ReleaseStgMedium(medium as *mut STGMEDIUM);
                }
                let Some(bytes) = bytes else {
                    return E_OUTOFMEMORY;
                };
                let me = Self::this(this);
                if me.offered.iter().any(|(cf, _)| *cf == f.cfFormat) {
                    // The files and their effect stay as they are.
                    return S_OK;
                }
                let mut stored = me.stored.borrow_mut();
                stored.retain(|(cf, _)| *cf != f.cfFormat);
                stored.push((f.cfFormat, bytes));
                S_OK
            }
        }

        unsafe extern "system" fn enum_format_etc(
            this: *mut c_void,
            direction: u32,
            out: *mut *mut c_void,
        ) -> HRESULT {
            if out.is_null() {
                return E_POINTER;
            }
            if direction != DATADIR_GET as u32 {
                // SAFETY: checked for null.
                unsafe { *out = null_mut() };
                return E_NOTIMPL;
            }
            // SAFETY: see `this`; the shell copies the list.
            unsafe {
                let me = Self::this(this);
                let list: Vec<FORMATETC> = me
                    .offered
                    .iter()
                    .map(|(cf, _)| (*cf, TYMED_HGLOBAL))
                    .chain(me.contents.as_ref().map(|c| (c.format, TYMED_ISTREAM)))
                    .map(|(cf, tymed)| FORMATETC {
                        cfFormat: cf,
                        ptd: null_mut(),
                        dwAspect: DVASPECT_CONTENT,
                        lindex: -1,
                        tymed: tymed as u32,
                    })
                    .collect();
                SHCreateStdEnumFmtEtc(list.len() as u32, list.as_ptr(), out)
            }
        }

        unsafe extern "system" fn d_advise(
            _this: *mut c_void,
            _format: *const FORMATETC,
            _advf: u32,
            _sink: *mut c_void,
            _connection: *mut u32,
        ) -> HRESULT {
            OLE_E_ADVISENOTSUPPORTED
        }

        unsafe extern "system" fn d_unadvise(_this: *mut c_void, _connection: u32) -> HRESULT {
            OLE_E_ADVISENOTSUPPORTED
        }

        unsafe extern "system" fn enum_d_advise(
            _this: *mut c_void,
            _out: *mut *mut c_void,
        ) -> HRESULT {
            OLE_E_ADVISENOTSUPPORTED
        }
    }

    // --- IDataObjectAsyncCapability ------------------------------------------

    #[repr(C)]
    struct AsyncVtbl {
        query_interface: QueryInterface,
        add_ref: AddRef,
        release: AddRef,
        set_async_mode: unsafe extern "system" fn(*mut c_void, BOOL) -> HRESULT,
        get_async_mode: unsafe extern "system" fn(*mut c_void, *mut BOOL) -> HRESULT,
        start_operation: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
        in_operation: unsafe extern "system" fn(*mut c_void, *mut BOOL) -> HRESULT,
        end_operation: unsafe extern "system" fn(*mut c_void, HRESULT, *mut c_void, u32) -> HRESULT,
    }

    static ASYNC_VTBL: AsyncVtbl = AsyncVtbl {
        query_interface: Async::query_interface,
        add_ref: Async::add_ref,
        release: Async::release,
        set_async_mode: Async::set_async_mode,
        get_async_mode: Async::get_async_mode,
        start_operation: Async::start_operation,
        in_operation: Async::in_operation,
        end_operation: Async::end_operation,
    };

    /// The `IDataObjectAsyncCapability` of a [`DataObject`]: its calls get
    /// the `async_vtbl` field and go on to the object.
    struct Async;

    impl Async {
        fn outer(p: *mut c_void) -> *mut c_void {
            (p as *mut u8).wrapping_sub(offset_of!(DataObject, async_vtbl)) as *mut c_void
        }

        unsafe fn this<'a>(p: *mut c_void) -> &'a DataObject {
            // SAFETY: `p` is the `async_vtbl` field of a live object.
            unsafe { DataObject::this(Self::outer(p)) }
        }

        unsafe extern "system" fn query_interface(
            this: *mut c_void,
            riid: *const GUID,
            out: *mut *mut c_void,
        ) -> HRESULT {
            // SAFETY: as COM passes them.
            unsafe { DataObject::query_interface(Self::outer(this), riid, out) }
        }

        unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
            // SAFETY: see `this`.
            unsafe { DataObject::add_ref(Self::outer(this)) }
        }

        unsafe extern "system" fn release(this: *mut c_void) -> u32 {
            // SAFETY: see `this`.
            unsafe { DataObject::release(Self::outer(this)) }
        }

        unsafe extern "system" fn set_async_mode(this: *mut c_void, on: BOOL) -> HRESULT {
            // SAFETY: see `this`.
            unsafe { Self::this(this) }
                .async_mode
                .store(on != 0, Ordering::SeqCst);
            S_OK
        }

        unsafe extern "system" fn get_async_mode(this: *mut c_void, on: *mut BOOL) -> HRESULT {
            if on.is_null() {
                return E_POINTER;
            }
            // SAFETY: see `this`; checked for null.
            unsafe {
                *on = if Self::this(this).async_mode.load(Ordering::SeqCst) {
                    VARIANT_TRUE
                } else {
                    0
                };
            }
            S_OK
        }

        unsafe extern "system" fn start_operation(
            this: *mut c_void,
            _bind: *mut c_void,
        ) -> HRESULT {
            // SAFETY: see `this`.
            unsafe { Self::this(this) }
                .started
                .store(true, Ordering::SeqCst);
            S_OK
        }

        unsafe extern "system" fn in_operation(this: *mut c_void, on: *mut BOOL) -> HRESULT {
            if on.is_null() {
                return E_POINTER;
            }
            // SAFETY: see `this`; checked for null.
            unsafe {
                let me = Self::this(this);
                let going = me.started.load(Ordering::SeqCst) && !me.ended.load(Ordering::SeqCst);
                *on = if going { VARIANT_TRUE } else { 0 };
            }
            S_OK
        }

        unsafe extern "system" fn end_operation(
            this: *mut c_void,
            result: HRESULT,
            _bind: *mut c_void,
            _effects: u32,
        ) -> HRESULT {
            // SAFETY: see `this`.
            let me = unsafe { Self::this(this) };
            if !me.ended.swap(true, Ordering::SeqCst) {
                if result >= 0 {
                    (me.log)(format_args!(
                        "file drag: the target read the files to the end"
                    ));
                } else {
                    (me.log)(format_args!(
                        "file drag: the target stopped reading the files: {result:#010x}"
                    ));
                }
            }
            S_OK
        }
    }

    // --- IStream ---------------------------------------------------------------

    #[repr(C)]
    struct StreamVtbl {
        query_interface: QueryInterface,
        add_ref: AddRef,
        release: AddRef,
        read: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut u32) -> HRESULT,
        write: unsafe extern "system" fn(*mut c_void, *const c_void, u32, *mut u32) -> HRESULT,
        seek: unsafe extern "system" fn(*mut c_void, i64, u32, *mut u64) -> HRESULT,
        set_size: unsafe extern "system" fn(*mut c_void, u64) -> HRESULT,
        copy_to:
            unsafe extern "system" fn(*mut c_void, *mut c_void, u64, *mut u64, *mut u64) -> HRESULT,
        commit: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
        revert: unsafe extern "system" fn(*mut c_void) -> HRESULT,
        lock_region: unsafe extern "system" fn(*mut c_void, u64, u64, u32) -> HRESULT,
        unlock_region: unsafe extern "system" fn(*mut c_void, u64, u64, u32) -> HRESULT,
        stat: unsafe extern "system" fn(*mut c_void, *mut STATSTG, u32) -> HRESULT,
        clone: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    }

    static STREAM_VTBL: StreamVtbl = StreamVtbl {
        query_interface: Stream::query_interface,
        add_ref: Stream::add_ref,
        release: Stream::release,
        read: Stream::read,
        write: Stream::write,
        seek: Stream::seek,
        set_size: Stream::set_size,
        copy_to: Stream::copy_to,
        commit: Stream::commit,
        revert: Stream::revert,
        lock_region: Stream::lock_region,
        unlock_region: Stream::unlock_region,
        stat: Stream::stat,
        clone: Stream::clone,
    };

    /// One file of a streamed drag, read while it comes. Its calls reach it
    /// on the drag thread only, like the data object's.
    #[repr(C)]
    struct Stream {
        vtbl: *const StreamVtbl,
        refs: AtomicU32,
        reader: RefCell<Reader>,
        /// The file's own name, for `Stat`.
        name: String,
        log: Log,
        /// A failed read was logged.
        told: Cell<bool>,
    }

    impl Stream {
        fn create(reader: Reader, name: String, log: Log) -> *mut Stream {
            Box::into_raw(Box::new(Stream {
                vtbl: &STREAM_VTBL,
                refs: AtomicU32::new(1),
                reader: RefCell::new(reader),
                name,
                log,
                told: Cell::new(false),
            }))
        }

        unsafe fn this<'a>(p: *mut c_void) -> &'a Stream {
            // SAFETY: the pointer `create` handed out, alive while referenced.
            unsafe { &*(p as *const Stream) }
        }

        unsafe extern "system" fn query_interface(
            this: *mut c_void,
            riid: *const GUID,
            out: *mut *mut c_void,
        ) -> HRESULT {
            // SAFETY: as COM passes them.
            unsafe {
                if !riid.is_null() && same_guid(&*riid, &IID_ISEQUENTIALSTREAM) {
                    return query(this, &IID_ISTREAM, out, &IID_ISTREAM, Self::add_ref);
                }
                query(this, riid, out, &IID_ISTREAM, Self::add_ref)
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
                    drop(Box::from_raw(this as *mut Stream));
                }
                left
            }
        }

        /// Fills `buf` as far as the file goes, waiting for bytes still to
        /// come: a short read is the end of the file.
        unsafe extern "system" fn read(
            this: *mut c_void,
            buf: *mut c_void,
            len: u32,
            done: *mut u32,
        ) -> HRESULT {
            if buf.is_null() && len > 0 {
                return STG_E_INVALIDPOINTER;
            }
            // SAFETY: see `this`; `buf` holds `len` bytes as COM passes it.
            let (me, buf) = unsafe {
                let buf: &mut [u8] = if len == 0 {
                    &mut []
                } else {
                    std::slice::from_raw_parts_mut(buf as *mut u8, len as usize)
                };
                (Self::this(this), buf)
            };
            let mut n = 0;
            let mut failed = None;
            {
                let mut r = me.reader.borrow_mut();
                while n < buf.len() {
                    match r.read(&mut buf[n..]) {
                        Ok(0) => break,
                        Ok(k) => n += k,
                        Err(e) => {
                            failed = Some(e);
                            break;
                        }
                    }
                }
            }
            if !done.is_null() {
                // SAFETY: checked for null.
                unsafe { *done = n as u32 };
            }
            match failed {
                // What came before the error goes out; the next read fails.
                Some(_) if n > 0 => S_OK,
                Some(e) => {
                    if !me.told.replace(true) {
                        (me.log)(format_args!(
                            "file drag: reading {}: {e}",
                            me.reader.borrow().path().display()
                        ));
                    }
                    if e.kind() == io::ErrorKind::TimedOut {
                        E_TIMEOUT
                    } else {
                        STG_E_READFAULT
                    }
                }
                None if n < buf.len() => S_FALSE,
                None => S_OK,
            }
        }

        unsafe extern "system" fn write(
            _this: *mut c_void,
            _buf: *const c_void,
            _len: u32,
            _done: *mut u32,
        ) -> HRESULT {
            STG_E_ACCESSDENIED
        }

        unsafe extern "system" fn seek(
            this: *mut c_void,
            by: i64,
            origin: u32,
            at: *mut u64,
        ) -> HRESULT {
            let to = match origin {
                STREAM_SEEK_SET => match u64::try_from(by) {
                    Ok(n) => SeekFrom::Start(n),
                    Err(_) => return STG_E_INVALIDFUNCTION,
                },
                STREAM_SEEK_CUR => SeekFrom::Current(by),
                STREAM_SEEK_END => SeekFrom::End(by),
                _ => return STG_E_INVALIDFUNCTION,
            };
            // SAFETY: see `this`.
            match unsafe { Self::this(this) }.reader.borrow_mut().seek(to) {
                Ok(pos) => {
                    if !at.is_null() {
                        // SAFETY: checked for null.
                        unsafe { *at = pos };
                    }
                    S_OK
                }
                Err(_) => STG_E_INVALIDFUNCTION,
            }
        }

        unsafe extern "system" fn set_size(_this: *mut c_void, _size: u64) -> HRESULT {
            STG_E_ACCESSDENIED
        }

        unsafe extern "system" fn copy_to(
            _this: *mut c_void,
            _to: *mut c_void,
            _len: u64,
            _read: *mut u64,
            _written: *mut u64,
        ) -> HRESULT {
            E_NOTIMPL
        }

        unsafe extern "system" fn commit(_this: *mut c_void, _flags: u32) -> HRESULT {
            S_OK
        }

        unsafe extern "system" fn revert(_this: *mut c_void) -> HRESULT {
            S_OK
        }

        unsafe extern "system" fn lock_region(
            _this: *mut c_void,
            _at: u64,
            _len: u64,
            _kind: u32,
        ) -> HRESULT {
            STG_E_INVALIDFUNCTION
        }

        unsafe extern "system" fn unlock_region(
            _this: *mut c_void,
            _at: u64,
            _len: u64,
            _kind: u32,
        ) -> HRESULT {
            STG_E_INVALIDFUNCTION
        }

        unsafe extern "system" fn stat(
            this: *mut c_void,
            out: *mut STATSTG,
            flags: u32,
        ) -> HRESULT {
            if out.is_null() {
                return STG_E_INVALIDPOINTER;
            }
            // SAFETY: see `this`; checked for null. The name is the
            // caller's to free with `CoTaskMemFree`.
            unsafe {
                let me = Self::this(this);
                let st = &mut *out;
                *st = zeroed();
                st.r#type = STGTY_STREAM as u32;
                st.cbSize = me.reader.borrow().size();
                st.grfMode = STGM_READ;
                if flags & STATFLAG_NONAME as u32 == 0 {
                    let name = wide(&me.name);
                    let p = CoTaskMemAlloc(name.len() * 2) as *mut u16;
                    if p.is_null() {
                        return E_OUTOFMEMORY;
                    }
                    std::ptr::copy_nonoverlapping(name.as_ptr(), p, name.len());
                    st.pwcsName = p;
                }
            }
            S_OK
        }

        unsafe extern "system" fn clone(_this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
            if !out.is_null() {
                // SAFETY: checked for null.
                unsafe { *out = null_mut() };
            }
            E_NOTIMPL
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Duration = Duration::ZERO;

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    fn name_at(d: &[u8]) -> String {
        let units: Vec<u16> = d[AT_NAME..DESCRIPTOR]
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        String::from_utf16(&units).unwrap()
    }

    #[test]
    fn the_descriptor_lists_files_with_64_bit_sizes_and_folders_with_their_paths() {
        use crate::stream::tests::{file, folder};
        let big = (8u64 << 30) + 123;
        let entries = vec![folder("d"), file("d/sub/\u{d55c}.bin", big), file("a", 0)];
        let b = descriptor(&entries).unwrap();
        assert_eq!(b.len(), 4 + 3 * DESCRIPTOR);
        assert_eq!(u32_at(&b, 0), 3);
        let d: Vec<&[u8]> = b[4..].chunks(DESCRIPTOR).collect();

        assert_eq!(name_at(d[0]), "d");
        assert_eq!(u32_at(d[0], AT_ATTRIBUTES), ATTRIBUTE_DIRECTORY);
        assert_eq!(u32_at(d[0], 0) & FD_FILESIZE, 0);

        assert_eq!(name_at(d[1]), "d\\sub\\\u{d55c}.bin");
        assert_eq!(u32_at(d[1], AT_ATTRIBUTES), ATTRIBUTE_NORMAL);
        let flags = u32_at(d[1], 0);
        assert_eq!(
            flags,
            FD_ATTRIBUTES | FD_FILESIZE | FD_PROGRESSUI | FD_UNICODE
        );
        let size =
            u64::from(u32_at(d[1], AT_SIZE_HIGH)) << 32 | u64::from(u32_at(d[1], AT_SIZE_LOW));
        assert_eq!(size, big);

        assert_eq!(name_at(d[2]), "a");
        assert_eq!(u32_at(d[2], AT_SIZE_LOW), 0);
    }

    #[test]
    fn a_path_too_long_for_a_descriptor_is_refused() {
        use crate::stream::tests::file;
        let fits = "x".repeat(NAME_MAX - 1);
        assert!(descriptor(&[file(&fits, 1)]).is_ok());
        let long = "x".repeat(NAME_MAX);
        assert!(descriptor(&[file(&long, 1)]).is_err());
    }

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
