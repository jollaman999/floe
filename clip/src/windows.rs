//! Windows: the clipboard through a hidden message-only window on a thread of
//! its own, which `AddClipboardFormatListener` tells of every change.
//!
//! Read: `CF_UNICODETEXT`, `HTML Format` (CF_HTML) and an image, from the
//! registered `PNG` format when a program offers it, else `CF_DIBV5` or
//! `CF_DIB` converted to PNG. Written: `CF_UNICODETEXT`, `HTML Format`, and an
//! image as both `PNG` and `CF_DIB` (Windows makes the other bitmap formats
//! from that). Copied files are read from `CF_HDROP`, and put as `CF_HDROP`
//! with `Preferred DropEffect` set to copy. Changes this window made are not
//! reported, nor those of the OLE clipboard window of its thread. A change
//! leaving no format, or only the ones OLE leaves when it empties the
//! clipboard ([`OLE_LEFT`]), is a clipboard emptied ([`Gate::emptied`]);
//! one with a mark of [`mark::WINDOWS`] is not read ([`Gate::secret`]).
//!
//! A received copy goes on the clipboard as it starts coming in ([`Paste`],
//! see [`files::paste`]): the thread is an OLE single-threaded apartment,
//! and puts with `OleSetClipboard` the paths of placeholders of its files
//! (`CF_HDROP` and `Preferred DropEffect` copy, see [`files::cloud_win`]),
//! which Windows fills as they come; or, when there can be none, virtual
//! files (`FileGroupDescriptorW`, `FileContents` and `Preferred DropEffect`
//! copy), which pasting reads through this thread while they come. The
//! clipboard holds them until something else goes there, and
//! `OleFlushClipboard` is never called, as that would read every file whole
//! first.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_WINDOW_HANDLE, GetLastError, GlobalFree, HANDLE, HWND,
    LPARAM, LRESULT, S_OK, SetLastError, WPARAM,
};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, CountClipboardFormats, EmptyClipboard,
    EnumClipboardFormats, GetClipboardData, GetClipboardOwner, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
    RemoveClipboardFormatListener, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Ole::{
    CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT, OleInitialize, OleIsCurrentClipboard,
    OleSetClipboard, OleUninitialize,
};
use windows_sys::Win32::UI::Shell::CFSTR_FILEDESCRIPTORW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClassNameW, GetMessageW,
    GetWindowThreadProcessId, HWND_MESSAGE, KillTimer, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, SetTimer, WM_APP,
    WM_CLIPBOARDUPDATE, WM_CLOSE, WM_DESTROY, WM_NULL, WM_TIMER, WNDCLASSW,
};

use crate::convert::{from_cf_html, text_to_utf16, to_cf_html, utf16_to_text};
use crate::files::stream::Feed;
use crate::files::virtual_win::{Contents, Offered, descriptor};
use crate::files::{self, Answer, MIME_FILES, Paste, cloud_win, hdrop};
use crate::{
    ClipError, Clipboard, Formats, Gate, MIME_HTML, MIME_PNG, MIME_TEXT, OnChange, bitmap, mark,
};

/// Tries to open the clipboard, which another program may hold for a moment.
const OPEN_TRIES: u32 = 20;
const OPEN_PAUSE: Duration = Duration::from_millis(10);
/// How long a copy put there through OLE is left alone before it is read.
/// Its data is made only when asked for, by the program that copied, and
/// many programs open the clipboard again right after the copy to leave the
/// data itself there (`OleFlushClipboard`; every .NET program that copies
/// text does). Read in between, this side has the clipboard open and waits
/// for that program's data while it waits for the clipboard: it gives up
/// after a second, and tells its user that the copy failed.
const SETTLE: Duration = Duration::from_millis(100);
/// A clipboard that keeps changing is read after this long all the same.
const SETTLE_MAX: Duration = Duration::from_millis(500);
/// The window's timer for [`SETTLE`].
const SETTLE_TIMER: usize = 1;
/// A change that could not be read, another program having the clipboard
/// open all the while ([`OPEN_TRIES`]), is read again after each of these
/// waits: in all no longer than what the peer sends meanwhile waits for it
/// ([`Gate::peer_put`]).
const READ_AGAIN: [Duration; 4] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(1500),
];
/// The window's timer for [`READ_AGAIN`].
const READ_TIMER: usize = 2;
/// How long the program that copied has to answer before it is asked to make
/// its data (see [`Open::get`]). Asked while it does not, it would keep this
/// side waiting with the clipboard open, for up to 30 s: when it waits for
/// the clipboard itself, as one that copies over and over does, for as long
/// as that takes, and each of its copies fails.
const ANSWER: Duration = Duration::from_millis(50);
/// How long the clipboard is kept open the first time for data a program
/// makes as it is asked for: it may be waiting for the clipboard while it
/// answers, to leave the data itself there. It then has until the change is
/// read again, for as long as it takes.
const FIRST_OPEN: Duration = Duration::from_millis(100);
/// How often one that does not answer is tried again after [`READ_AGAIN`],
/// each time after the longest wait there: for some 30 s.
const BUSY_AGAIN: usize = 18;
/// The class of the window OLE owns the clipboard with.
const OLE_CLASS: &str = "CLIPBRDWNDCLASS";
/// Largest DIB read: an 8K image at 32 bits, with room for any header.
const DIB_MAX: usize = bitmap::MAX_IMAGE_PIXELS as usize * 4 + 4096;
/// Largest `CF_UNICODETEXT` read: UTF-8 takes no less than half of it, and
/// the closing NUL does not go.
const TEXT_MAX: usize = proto::MAX_FRAME_LEN * 2 + 2;
/// Largest `CF_HDROP` read.
const HDROP_MAX: usize = 16 << 20;
/// Largest mark read: a DWORD, or a little more.
const MARK_MAX: usize = 64;
/// `DROPEFFECT_COPY`, for `Preferred DropEffect`.
const DROPEFFECT_COPY: u32 = 1;
/// Tells the window that [`Shared::asks`] holds something.
const WM_ASK: u32 = WM_APP + 1;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn os_err(what: &str) -> ClipError {
    ClipError::Os(format!("{what}: {}", io::Error::last_os_error()))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn log(args: fmt::Arguments<'_>) {
    proto::logln!("clip: {args}");
}

/// What another thread asks of the window's.
enum Ask {
    /// Put the files of the copy on the clipboard, as virtual files.
    Offer(Arc<Feed>, Answer),
    /// Take copy `id` off the clipboard, if it holds it.
    Withdraw(u64),
}

struct Shared {
    gate: Gate,
    html: u32,
    png: u32,
    drop_effect: u32,
    /// `FileGroupDescriptorW`.
    group: u32,
    /// The formats of [`mark::WINDOWS`], in that order.
    marks: [u32; 4],
    /// The formats of [`OLE_LEFT`].
    ole_left: [u32; 2],
    /// The window, 0 while there is none.
    window: AtomicUsize,
    /// The window's thread is an OLE apartment.
    ole: AtomicBool,
    /// In order; the window takes them on [`WM_ASK`].
    asks: Mutex<VecDeque<Ask>>,
}

impl Shared {
    /// Hands `ask` to the window's thread; false when it cannot be.
    fn ask(&self, ask: Ask) -> bool {
        let hwnd = self.window.load(Ordering::SeqCst);
        if hwnd == 0 {
            return false;
        }
        lock(&self.asks).push_back(ask);
        // SAFETY: plain call; a window of this process, or one gone (the
        // call then fails).
        unsafe { PostMessageW(hwnd as HWND, WM_ASK, 0, 0) != 0 }
    }
}

/// The clipboard as a [`Paste`]: asks go to the window's thread.
struct WinPaste(Arc<Shared>);

impl Paste for WinPaste {
    fn offer(&self, feed: Arc<Feed>) -> Answer {
        let answer = Answer::new();
        if self.0.ask(Ask::Offer(feed, answer.clone())) {
            answer
        } else {
            Answer::given(Err("the clipboard window is gone".into()))
        }
    }

    fn withdraw(&self, id: u64) {
        self.0.ask(Ask::Withdraw(id));
    }
}

/// The window's state, on its thread.
struct Window {
    shared: Arc<Shared>,
    hwnd: HWND,
    last_seq: u32,
    /// When it became that.
    changed_at: Instant,
    /// The read to begin once the copy has settled ([`SETTLE`]): what
    /// `Gate::begin_read` gave, and when the first change waited for came.
    settling: Option<(u64, Instant)>,
    /// The change to read again ([`READ_AGAIN`]): what `Gate::begin_read`
    /// gave, and how many tries failed.
    unread: Option<(u64, usize)>,
}

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
    /// The shared state, for the asks.
    static SHARED: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
    /// The copy put on the clipboard last, while it may hold it. Borrowed
    /// only for a moment, never across an OLE call.
    static OFFERED: RefCell<Option<(u64, Offered)>> = const { RefCell::new(None) };
}

/// The Windows clipboard. Dropping it closes the window and ends its thread.
pub struct WinClipboard {
    shared: Arc<Shared>,
    /// The window, as an integer so the value can cross threads.
    hwnd: usize,
    thread: Option<JoinHandle<()>>,
}

impl WinClipboard {
    pub fn new() -> Result<Self, ClipError> {
        // SAFETY: NUL-terminated names.
        let (html, png, drop_effect, group) = unsafe {
            (
                RegisterClipboardFormatW(wide("HTML Format").as_ptr()),
                RegisterClipboardFormatW(wide("PNG").as_ptr()),
                RegisterClipboardFormatW(wide("Preferred DropEffect").as_ptr()),
                RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW),
            )
        };
        // SAFETY: NUL-terminated names.
        let marks = mark::WINDOWS.map(|m| unsafe { RegisterClipboardFormatW(wide(m).as_ptr()) });
        // SAFETY: NUL-terminated names.
        let ole_left = OLE_LEFT.map(|m| unsafe { RegisterClipboardFormatW(wide(m).as_ptr()) });
        if html == 0
            || png == 0
            || drop_effect == 0
            || group == 0
            || marks.contains(&0)
            || ole_left.contains(&0)
        {
            return Err(os_err("RegisterClipboardFormatW"));
        }
        let shared = Arc::new(Shared {
            gate: Gate::new(),
            html,
            png,
            drop_effect,
            group,
            marks,
            ole_left,
            window: AtomicUsize::new(0),
            ole: AtomicBool::new(false),
            asks: Mutex::new(VecDeque::new()),
        });
        let unused = crate::used::by(crate::used::windows_idle);
        shared.gate.sharing().used_as(unused);
        // Placeholders an earlier run left.
        let _ = thread::Builder::new()
            .name("clip-clean".into())
            .spawn(cloud_win::clean_left);
        let (tx, rx) = mpsc::channel();
        let s = shared.clone();
        let thread = thread::Builder::new()
            .name("clip-window".into())
            .spawn(move || window_thread(s, tx))
            .map_err(|e| ClipError::Os(e.to_string()))?;
        match rx.recv() {
            Ok(Ok(hwnd)) => Ok(Self {
                shared,
                hwnd,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(ClipError::Os("the clipboard thread ended".into())),
        }
    }

    fn hwnd(&self) -> HWND {
        self.hwnd as HWND
    }
}

impl Drop for WinClipboard {
    fn drop(&mut self) {
        // SAFETY: the window belongs to this value; WM_CLOSE destroys it.
        unsafe { PostMessageW(self.hwnd(), WM_CLOSE, 0, 0) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn window_thread(shared: Arc<Shared>, tx: mpsc::Sender<Result<usize, ClipError>>) {
    // SAFETY: once on this thread, undone when it ends.
    let hr = unsafe { OleInitialize(null()) };
    let ole = hr >= 0;
    if !ole {
        log(format_args!(
            "OleInitialize failed: {hr:#010x}; received files go on the clipboard once in"
        ));
    }
    shared.ole.store(ole, Ordering::SeqCst);
    SHARED.with(|s| *s.borrow_mut() = Some(shared.clone()));
    run_window(shared.clone(), tx);
    shared.window.store(0, Ordering::SeqCst);
    let left: Vec<Ask> = lock(&shared.asks).drain(..).collect();
    for ask in left {
        if let Ask::Offer(_, answer) = ask {
            answer.give(Err("the clipboard window closed".into()));
        }
    }
    if ole {
        let ours = OFFERED.with(|o| o.borrow_mut().take());
        if let Some((_, offered)) = ours {
            take_off(&offered);
        }
        // SAFETY: the OleInitialize above went through.
        unsafe { OleUninitialize() };
    }
    SHARED.with(|s| s.borrow_mut().take());
}

fn run_window(shared: Arc<Shared>, tx: mpsc::Sender<Result<usize, ClipError>>) {
    let class = wide("ClipboardListener");
    // SAFETY: the class and window live on this thread until it ends; every
    // pointer passed is valid for the call.
    unsafe {
        let instance = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
        };
        // Fails harmlessly when another WinClipboard registered it already.
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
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
            instance,
            null(),
        );
        if hwnd.is_null() {
            let _ = tx.send(Err(os_err("CreateWindowExW")));
            return;
        }
        shared.window.store(hwnd as usize, Ordering::SeqCst);
        WINDOW.with(|w| {
            *w.borrow_mut() = Some(Window {
                shared,
                hwnd,
                last_seq: GetClipboardSequenceNumber(),
                changed_at: Instant::now(),
                settling: None,
                unread: None,
            })
        });
        if AddClipboardFormatListener(hwnd) == 0 {
            let _ = tx.send(Err(os_err("AddClipboardFormatListener")));
            DestroyWindow(hwnd);
            return;
        }
        let _ = tx.send(Ok(hwnd as usize));
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
        WINDOW.with(|w| w.borrow_mut().take());
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            let_go_when_off();
            WINDOW.with(|w| {
                if let Some(w) = w.borrow_mut().as_mut() {
                    w.changed();
                }
            });
            0
        }
        WM_TIMER if wparam == SETTLE_TIMER => {
            WINDOW.with(|w| {
                if let Some(w) = w.borrow_mut().as_mut() {
                    w.settled();
                }
            });
            0
        }
        WM_TIMER if wparam == READ_TIMER => {
            WINDOW.with(|w| {
                if let Some(w) = w.borrow_mut().as_mut() {
                    w.read_again();
                }
            });
            0
        }
        WM_ASK => {
            serve_asks();
            0
        }
        WM_DESTROY => {
            // SAFETY: this thread's window, on this thread.
            unsafe {
                RemoveClipboardFormatListener(hwnd);
                PostQuitMessage(0);
            }
            0
        }
        // SAFETY: the arguments as the system passed them.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// The clipboard while open; closed on drop.
struct Open {
    /// The window of the program that makes the data once it is asked for;
    /// null when the data itself is there.
    maker: Cell<HWND>,
    /// That program did not answer, or not by `until`: nothing more is
    /// asked for.
    busy: Cell<bool>,
    until: Cell<Option<Instant>>,
}

impl Open {
    fn new(hwnd: HWND) -> Result<Open, ClipError> {
        for i in 0..OPEN_TRIES {
            // SAFETY: plain call; a window of this process.
            if unsafe { OpenClipboard(hwnd) } != 0 {
                return Ok(Open {
                    maker: Cell::new(null_mut()),
                    busy: Cell::new(false),
                    until: Cell::new(None),
                });
            }
            if i + 1 < OPEN_TRIES {
                thread::sleep(OPEN_PAUSE);
            }
        }
        Err(os_err("OpenClipboard"))
    }

    /// The bytes of `format`, if there and at most `max` long. None, and
    /// `busy` set, when the program that is to make them does not answer or
    /// took too long for those before.
    fn get(&self, format: u32, max: usize) -> Result<Option<Vec<u8>>, ClipError> {
        let maker = self.maker.get();
        if !maker.is_null() {
            // SAFETY: a plain call.
            if self.busy.get() || unsafe { IsClipboardFormatAvailable(format) } == 0 {
                return Ok(None);
            }
            let late = self.until.get().is_some_and(|t| Instant::now() >= t);
            if late || !answers(maker) {
                self.busy.set(true);
                return Ok(None);
            }
        }
        // SAFETY: the clipboard is open; the handle stays valid until it is
        // closed, and is only read between lock and unlock.
        unsafe {
            let h = GetClipboardData(format);
            if h.is_null() {
                return Ok(None);
            }
            let size = GlobalSize(h);
            if size > max {
                return Err(ClipError::TooLarge { len: size, max });
            }
            let p = GlobalLock(h);
            if p.is_null() {
                return Ok(None);
            }
            let v = std::slice::from_raw_parts(p as *const u8, size).to_vec();
            GlobalUnlock(h);
            Ok(Some(v))
        }
    }

    /// Puts `data` as `format`; the system owns the memory after this.
    fn put(&self, format: u32, data: &[u8]) -> Result<(), ClipError> {
        // SAFETY: the clipboard is open and emptied by this window; the copy
        // stays within the block allocated for it.
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, data.len().max(1));
            if h.is_null() {
                return Err(os_err("GlobalAlloc"));
            }
            let p = GlobalLock(h);
            if p.is_null() {
                GlobalFree(h);
                return Err(os_err("GlobalLock"));
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), p as *mut u8, data.len());
            GlobalUnlock(h);
            if SetClipboardData(format, h as HANDLE).is_null() {
                let e = os_err("SetClipboardData");
                GlobalFree(h);
                return Err(e);
            }
            Ok(())
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: opened by `Open::new`.
        unsafe { CloseClipboard() };
    }
}

/// What a change left on the clipboard.
enum Read {
    /// What was read, and the types too large for it.
    Raw(Raw, Vec<&'static str>),
    /// No format at all.
    Empty,
    /// A copy with this mark, and its `CF_UNICODETEXT` for its digest
    /// only (see `Gate::secret`).
    Secret(&'static str, Option<Vec<u8>>),
    /// Data the program that copied is yet to make, and it is busy.
    Busy,
}

/// What was read, before conversion (done with the clipboard closed).
#[derive(Default)]
struct Raw {
    hdrop: Option<Vec<u8>>,
    text: Option<Vec<u8>>,
    html: Option<Vec<u8>>,
    png: Option<Vec<u8>>,
    dibv5: Option<Vec<u8>>,
    dib: Option<Vec<u8>>,
}

/// Whether `owner` is a program's OLE clipboard window.
fn ole_owned(owner: HWND) -> bool {
    let mut name = [0u16; 32];
    // SAFETY: the buffer and its length; a window gone gives 0.
    let n = unsafe { GetClassNameW(owner, name.as_mut_ptr(), name.len() as i32) };
    n > 0
        && name[..n as usize]
            .iter()
            .copied()
            .eq(OLE_CLASS.encode_utf16())
}

/// Whether the program of window `hwnd` handles its messages now.
fn answers(hwnd: HWND) -> bool {
    let mut result = 0;
    // SAFETY: plain calls; a window gone fails. No message is handled here
    // while it waits.
    unsafe {
        SetLastError(0);
        SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            0,
            0,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            ANSWER.as_millis() as u32,
            &mut result,
        ) != 0
            || matches!(
                GetLastError(),
                ERROR_ACCESS_DENIED | ERROR_INVALID_WINDOW_HANDLE
            )
    }
}

/// Whether the `DataObject` format holds a window: OLE leaves there the one
/// of the program that is to make the data, and zero once the data itself is
/// on the clipboard.
fn made_on_demand(object: &[u8]) -> bool {
    object.iter().any(|&b| b != 0)
}

impl Window {
    /// Whether `owner` is this window, or another of its thread (the OLE
    /// clipboard window, owning what `OleSetClipboard` put).
    fn own(&self, owner: HWND) -> bool {
        if owner == self.hwnd {
            return true;
        }
        // SAFETY: plain calls; a window gone gives 0.
        !owner.is_null()
            && unsafe {
                GetWindowThreadProcessId(owner, null_mut())
                    == GetWindowThreadProcessId(self.hwnd, null_mut())
            }
    }

    fn changed(&mut self) {
        // SAFETY: plain calls.
        let (seq, owner) = unsafe { (GetClipboardSequenceNumber(), GetClipboardOwner()) };
        if seq == self.last_seq {
            return;
        }
        self.last_seq = seq;
        self.changed_at = Instant::now();
        let waited = self.stop_settling();
        let unread = self.stop_reading_again();
        if self.own(owner) {
            // What was waited for is gone.
            let gone = waited.map(|(g, _)| g).or(unread.map(|(g, _)| g));
            if let Some(generation) = gone {
                self.shared.gate.deliver(generation, Vec::new());
            }
            return;
        }
        // Begun before the wait: what the peer sends meanwhile is older.
        let generation = self.shared.gate.begin_read();
        let since = waited.map_or_else(Instant::now, |(_, since)| since);
        if ole_owned(owner)
            && since.elapsed() < SETTLE_MAX
            // SAFETY: this thread's window; no callback.
            && unsafe { SetTimer(self.hwnd, SETTLE_TIMER, SETTLE.as_millis() as u32, None) } != 0
        {
            self.settling = Some((generation, since));
            return;
        }
        self.take(generation, 0);
    }

    /// Nothing changed the clipboard for [`SETTLE`].
    fn settled(&mut self) {
        if let Some((generation, _)) = self.stop_settling() {
            self.take(generation, 0);
        }
    }

    /// Nothing changed the clipboard since it could not be read.
    fn read_again(&mut self) {
        if let Some((generation, failed)) = self.stop_reading_again() {
            self.take(generation, failed);
        }
    }

    fn stop_reading_again(&mut self) -> Option<(u64, usize)> {
        let unread = self.unread.take();
        if unread.is_some() {
            // SAFETY: this thread's window.
            unsafe { KillTimer(self.hwnd, READ_TIMER) };
        }
        unread
    }

    /// Reads the change of `generation`, `failed` tries of which failed
    /// already, again a little later; false when it is given up on. One of a
    /// `busy` program is waited for longer ([`BUSY_AGAIN`]).
    fn later(&mut self, generation: u64, failed: usize, busy: bool) -> bool {
        let last = READ_AGAIN.len() - 1;
        if failed > last && !(busy && failed <= last + BUSY_AGAIN) {
            return false;
        }
        let wait = READ_AGAIN[failed.min(last)];
        // SAFETY: this thread's window; no callback.
        if unsafe { SetTimer(self.hwnd, READ_TIMER, wait.as_millis() as u32, None) } == 0 {
            return false;
        }
        self.unread = Some((generation, failed + 1));
        true
    }

    fn stop_settling(&mut self) -> Option<(u64, Instant)> {
        let waited = self.settling.take();
        if waited.is_some() {
            // SAFETY: this thread's window.
            unsafe { KillTimer(self.hwnd, SETTLE_TIMER) };
        }
        waited
    }

    /// Reads the clipboard, and tells the gate as the read `generation`.
    /// One that cannot be opened is read again ([`READ_AGAIN`]), `failed`
    /// times so far.
    fn take(&mut self, generation: u64, failed: usize) {
        let shared = self.shared.clone();
        let gate = &shared.gate;
        let (raw, left) = match self.read(failed == 0) {
            Ok(Read::Raw(raw, left)) => (raw, left),
            Ok(Read::Empty) => {
                gate.emptied(generation);
                return;
            }
            Ok(Read::Secret(m, text)) => {
                let text = convert(Raw {
                    text,
                    ..Raw::default()
                })
                .pop()
                .map(|(_, t)| t)
                .unwrap_or_default();
                gate.secret(generation, m, text);
                return;
            }
            Ok(Read::Busy) if self.later(generation, failed, true) => {
                if failed == 0 {
                    proto::logln!("clip: the program that copied is busy; read once it is not");
                }
                return;
            }
            Ok(Read::Busy) => {
                proto::logln!("clip: the program that copied does not answer; not sent");
                gate.deliver(generation, Vec::new());
                return;
            }
            Err(e) if self.later(generation, failed, false) => {
                proto::logln!("clip: reading the clipboard: {e}; trying again");
                return;
            }
            Err(e) => {
                proto::logln!("clip: reading the clipboard: {e}; not sent");
                gate.deliver(generation, Vec::new());
                return;
            }
        };
        let formats = convert(raw);
        gate.deliver_part(generation, formats, left);
    }

    /// Reads what the clipboard holds, the `first` time or again.
    fn read(&self, first: bool) -> Result<Read, ClipError> {
        let max = proto::MAX_FRAME_LEN;
        let mut open = Open::new(self.hwnd)?;
        // SAFETY: plain calls, with the clipboard open.
        if unsafe { CountClipboardFormats() } == 0
            || only_these(&present_formats(), &self.shared.ole_left)
        {
            return Ok(Read::Empty);
        }
        // SAFETY: plain calls, with the clipboard open.
        let (owner, seq) = unsafe { (GetClipboardOwner(), GetClipboardSequenceNumber()) };
        if ole_owned(owner)
            && let Some(object) = open.get(self.shared.ole_left[0], MARK_MAX).ok().flatten()
            && made_on_demand(&object)
        {
            // It is about to leave the data itself there (see [`SETTLE`]).
            if seq != self.last_seq || self.changed_at.elapsed() < SETTLE / 2 {
                return Ok(Read::Busy);
            }
            // Asked with the clipboard closed: its next copy, or another
            // program's, does not wait for the answer.
            drop(open);
            if !answers(owner) {
                return Ok(Read::Busy);
            }
            open = Open::new(self.hwnd)?;
            // SAFETY: a plain call.
            if unsafe { GetClipboardSequenceNumber() } != seq {
                return Ok(Read::Busy);
            }
            open.maker.set(owner);
            open.until.set(first.then(|| Instant::now() + FIRST_OPEN));
        }
        let mut present = Vec::new();
        for (name, format) in mark::WINDOWS.into_iter().zip(self.shared.marks) {
            // SAFETY: as above.
            if unsafe { IsClipboardFormatAvailable(format) } != 0 {
                present.push((name, open.get(format, MARK_MAX).ok().flatten()));
            }
        }
        if let Some(m) = mark::windows(&present) {
            let text = open.get(CF_UNICODETEXT as u32, TEXT_MAX).ok().flatten();
            if open.busy.get() {
                return Ok(Read::Busy);
            }
            return Ok(Read::Secret(m, text));
        }
        let mut left = Vec::new();
        // One too large leaves the others to be read.
        let mut get = |mime, format, max| {
            open.get(format, max).unwrap_or_else(|e| {
                proto::logln!("clip: clipboard {mime}: {e}; not sent");
                left.push(mime);
                None
            })
        };
        let mut raw = Raw {
            hdrop: get(MIME_FILES, CF_HDROP as u32, HDROP_MAX),
            text: get(MIME_TEXT, CF_UNICODETEXT as u32, TEXT_MAX),
            html: get(MIME_HTML, self.shared.html, max),
            png: get(MIME_PNG, self.shared.png, max),
            ..Raw::default()
        };
        if open.busy.get() {
            return Ok(Read::Busy);
        }
        // A PNG too large is the image the bitmaps would give again.
        if raw.png.is_none() && !left.contains(&MIME_PNG) {
            let get = |format| open.get(format, DIB_MAX);
            match (get(CF_DIBV5 as u32), get(CF_DIB as u32)) {
                (Err(e), Ok(None) | Err(_)) | (Ok(None), Err(e)) => {
                    proto::logln!("clip: clipboard bitmap: {e}; not sent");
                    left.push(MIME_PNG);
                }
                (v5, dib) => {
                    raw.dibv5 = v5.ok().flatten();
                    raw.dib = dib.ok().flatten();
                }
            }
        }
        if open.busy.get() {
            return Ok(Read::Busy);
        }
        if left.contains(&MIME_FILES) {
            left.retain(|m| *m != MIME_FILES);
            files::report(&files::Notice::NotSent {
                why: files::Reason::Failed(files::Fault::Listing(format!(
                    "the list of files is longer than {HDROP_MAX} bytes"
                ))),
            });
        }
        Ok(Read::Raw(raw, left))
    }
}

/// The formats OLE leaves on a clipboard it empties (`OleSetClipboard`
/// with no data, as .NET's `Clipboard.Clear` does): nothing to paste.
const OLE_LEFT: [&str; 2] = ["DataObject", "Ole Private Data"];

/// The formats on the clipboard, which must be open.
fn present_formats() -> Vec<u32> {
    let mut out = Vec::new();
    let mut f = 0;
    loop {
        // SAFETY: a plain call; the caller has the clipboard open.
        f = unsafe { EnumClipboardFormats(f) };
        if f == 0 {
            return out;
        }
        out.push(f);
    }
}

/// Whether every format of `present` is one of `these`.
fn only_these(present: &[u32], these: &[u32]) -> bool {
    present.iter().all(|f| these.contains(f))
}

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

fn convert(raw: Raw) -> Formats {
    let mut formats = Vec::new();
    if let Some(paths) = raw.hdrop.as_deref().and_then(hdrop::parse) {
        let paths: Vec<std::path::PathBuf> = paths.into_iter().map(Into::into).collect();
        formats.push((MIME_FILES.to_owned(), files::uri_list(&paths)));
    }
    if let Some(t) = raw.text {
        let units: Vec<u16> = t
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        formats.push((MIME_TEXT.to_owned(), utf16_to_text(&units)));
    }
    if let Some(h) = raw.html.as_deref().and_then(from_cf_html) {
        formats.push((MIME_HTML.to_owned(), h));
    }
    let png =
        match raw.png {
            Some(p) if p.starts_with(PNG_SIGNATURE) => Some(p),
            _ => [raw.dibv5, raw.dib]
                .into_iter()
                .flatten()
                .find_map(|d| match bitmap::dib_to_png(&d) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        proto::logln!("clip: clipboard bitmap: {e}");
                        None
                    }
                }),
        };
    if let Some(p) = png {
        formats.push((MIME_PNG.to_owned(), p));
    }
    formats
}

/// Carries out what other threads asked, in order, on the window's thread.
fn serve_asks() {
    let Some(shared) = SHARED.with(|s| s.borrow().clone()) else {
        return;
    };
    loop {
        let ask = lock(&shared.asks).pop_front();
        match ask {
            None => return,
            Some(Ask::Offer(feed, answer)) => {
                if !answer.wanted() {
                    continue;
                }
                let id = feed.id();
                match put_files(&shared, feed) {
                    Ok(offered) if answer.give(Ok(())) => {
                        let before = OFFERED.with(|o| o.borrow_mut().replace((id, offered)));
                        drop(before);
                    }
                    // Given up on meanwhile.
                    Ok(offered) => take_off(&offered),
                    Err(e) => {
                        answer.give(Err(e));
                    }
                }
            }
            Some(Ask::Withdraw(id)) => withdraw(id),
        }
    }
}

/// Puts the files of `feed` on the clipboard as virtual files read while
/// they come.
fn put_files(shared: &Shared, feed: Arc<Feed>) -> Result<Offered, String> {
    if !shared.ole.load(Ordering::SeqCst) {
        return Err("no OLE on the clipboard thread".into());
    }
    let effect = (
        shared.drop_effect as u16,
        DROPEFFECT_COPY.to_le_bytes().to_vec(),
    );
    let (formats, contents, paths) = match cloud_win::place(&feed) {
        Ok(placed) => {
            let paths = placed.paths().to_vec();
            let names: Vec<String> = paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let formats = vec![(CF_HDROP, hdrop::build(&names)), effect];
            (formats, Contents::paths(feed, Box::new(placed)), paths)
        }
        Err(e) => {
            log(format_args!(
                "copy {:016x}: no placeholders ({e}); offering virtual files",
                feed.id()
            ));
            let group = descriptor(feed.entries())?;
            let paths: Vec<std::path::PathBuf> = files::list::top_level(feed.entries())
                .into_iter()
                .map(|n| feed.dir().join(n))
                .collect();
            let formats = vec![(shared.group as u16, group), effect];
            (formats, Contents::new(feed)?, paths)
        }
    };
    let offered = Offered::new(formats, Some(contents), "clipboard", log);
    // SAFETY: a live data object of this thread; OLE takes a reference.
    let hr = unsafe { OleSetClipboard(offered.as_raw()) };
    if hr < 0 {
        return Err(format!("OleSetClipboard failed: {hr:#010x}"));
    }
    shared
        .gate
        .peer_set(&[(MIME_FILES.to_owned(), files::uri_list(&paths))]);
    Ok(offered)
}

/// Empties the clipboard if it holds `offered`.
fn take_off(offered: &Offered) {
    // SAFETY: a live data object; emptying lets OLE give up its reference.
    unsafe {
        if OleIsCurrentClipboard(offered.as_raw()) == S_OK {
            let hr = OleSetClipboard(null_mut());
            if hr < 0 {
                log(format_args!(
                    "taking files off the clipboard: OleSetClipboard failed: {hr:#010x}"
                ));
            }
        }
    }
}

/// Takes copy `id` off the clipboard, if it holds it, and lets go of it.
fn withdraw(id: u64) {
    let ours = OFFERED.with(|o| {
        let mut o = o.borrow_mut();
        if o.as_ref().is_some_and(|(i, _)| *i == id) {
            o.take()
        } else {
            None
        }
    });
    if let Some((_, offered)) = ours {
        take_off(&offered);
    }
}

/// Lets go of the copy put last once the clipboard no longer holds it: its
/// folder may go when no paste reads it either.
fn let_go_when_off() {
    let raw = OFFERED.with(|o| o.borrow().as_ref().map(|(_, o)| o.as_raw()));
    let Some(raw) = raw else {
        return;
    };
    // SAFETY: alive while `OFFERED` holds it, which nothing changes before
    // the call returns.
    if unsafe { OleIsCurrentClipboard(raw) } == S_OK {
        return;
    }
    let gone = OFFERED.with(|o| o.borrow_mut().take());
    drop(gone);
}

impl Clipboard for WinClipboard {
    fn sharing(&self) -> Option<crate::Sharing> {
        Some(self.shared.gate.sharing())
    }

    fn watch(&mut self, on_change: OnChange) {
        self.shared.gate.watch(on_change);
    }

    fn paste(&self) -> Option<Arc<dyn Paste>> {
        self.shared
            .ole
            .load(Ordering::SeqCst)
            .then(|| Arc::new(WinPaste(self.shared.clone())) as Arc<dyn Paste>)
    }

    fn put(
        &mut self,
        formats: Formats,
        fp: Option<u64>,
        wanted: &dyn Fn() -> bool,
    ) -> Result<bool, ClipError> {
        if let Some(paths) = files::files_of(&formats) {
            let names: Vec<String> = paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let out = vec![
                (CF_HDROP as u32, hdrop::build(&names)),
                (
                    self.shared.drop_effect,
                    DROPEFFECT_COPY.to_le_bytes().to_vec(),
                ),
            ];
            return self.put_wanted(&out, fp, wanted);
        }
        let items = crate::usable(formats)?;
        let mut out: Vec<(u32, Vec<u8>)> = Vec::new();
        for (mime, data) in &items {
            match mime.as_str() {
                MIME_TEXT => {
                    let units = text_to_utf16(data);
                    out.push((
                        CF_UNICODETEXT as u32,
                        units.iter().flat_map(|u| u.to_le_bytes()).collect(),
                    ));
                }
                MIME_HTML => out.push((self.shared.html, to_cf_html(data))),
                _ => {
                    match bitmap::png_to_dib(data, DIB_MAX) {
                        Ok(dib) => out.push((CF_DIB as u32, dib)),
                        Err(e) => proto::logln!("clip: image to bitmap: {e}"),
                    }
                    out.push((self.shared.png, data.clone()));
                }
            }
        }
        self.put_wanted(&out, fp, wanted)
    }

    fn clear(&mut self, fp: u64) -> Result<bool, ClipError> {
        if !self.shared.gate.peer_clear(fp) {
            return Ok(false);
        }
        let gate = &self.shared.gate;
        let _open = Open::new(self.hwnd()).inspect_err(|_| gate.clear_failed(fp))?;
        // SAFETY: plain calls, with the clipboard open. Owned by another
        // window, another program put something there since, whose change
        // is yet to come.
        unsafe {
            if GetClipboardOwner() != self.hwnd() {
                return Ok(false);
            }
            if EmptyClipboard() == 0 {
                let e = os_err("EmptyClipboard");
                gate.clear_failed(fp);
                return Err(e);
            }
        }
        Ok(true)
    }
}

impl WinClipboard {
    /// [`WinClipboard::put_all`] of what has fingerprint `fp`, if it is
    /// still `wanted`; returns whether it was put.
    fn put_wanted(
        &self,
        out: &[(u32, Vec<u8>)],
        fp: Option<u64>,
        wanted: &dyn Fn() -> bool,
    ) -> Result<bool, ClipError> {
        if !self.shared.gate.peer_put(fp, wanted) {
            return Ok(false);
        }
        self.put_all(out)
            .map(|()| true)
            .inspect_err(|_| self.shared.gate.put_failed(fp))
    }

    /// Empties the clipboard and puts each (format, bytes) pair.
    fn put_all(&self, out: &[(u32, Vec<u8>)]) -> Result<(), ClipError> {
        let open = Open::new(self.hwnd())?;
        // SAFETY: the clipboard is open; emptying makes this window its owner.
        if unsafe { EmptyClipboard() } == 0 {
            return Err(os_err("EmptyClipboard"));
        }
        let mut first_err = None;
        let mut put = 0;
        for (format, data) in out {
            match open.put(*format, data) {
                Ok(()) => put += 1,
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        drop(open);
        match first_err {
            Some(e) if put == 0 => Err(e),
            Some(e) => {
                proto::logln!("clip: setting the clipboard: {e}");
                Ok(())
            }
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::DataExchange::GetOpenClipboardWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowThreadProcessId, PM_REMOVE, PeekMessageW,
    };

    #[test]
    fn a_change_is_read_again_no_longer_than_the_peers_copy_waits_for_it() {
        let open = OPEN_PAUSE * OPEN_TRIES * (READ_AGAIN.len() as u32 + 1);
        let all = SETTLE_MAX + READ_AGAIN.iter().sum::<Duration>() + open;
        assert!(all <= crate::gate::READ_MAX, "{all:?}");
    }

    #[test]
    fn only_a_window_there_is_a_copy_yet_to_be_made() {
        assert!(made_on_demand(&0x1040au64.to_le_bytes()));
        assert!(!made_on_demand(&0u64.to_le_bytes()));
        assert!(!made_on_demand(&[]));
    }

    /// A program that copied and does not handle its messages, as one that
    /// waits for the clipboard to copy again, is not waited for with the
    /// clipboard open: it could not open it for up to 22 s. Nor is its answer
    /// ([`ANSWER`]). Its copy is read once it handles them. Changes the
    /// clipboard.
    #[test]
    fn a_program_that_is_busy_after_a_copy_can_open_the_clipboard() {
        let mut clip = WinClipboard::new().unwrap();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        clip.watch(Box::new(move |formats| {
            let _ = lock(&tx).send(formats);
            true
        }));
        let busy = Duration::from_millis(1500);
        let copier = thread::spawn(move || {
            // SAFETY: undone below, on this thread.
            assert!(unsafe { OleInitialize(null()) } >= 0);
            let units: Vec<u8> = (wide("made on demand").iter())
                .flat_map(|u| u.to_le_bytes())
                .collect();
            let copy = Offered::new(vec![(CF_UNICODETEXT, units)], None, "test", log);
            // SAFETY: a live data object of this thread.
            assert!(unsafe { OleSetClipboard(copy.as_raw()) } >= 0);
            let start = Instant::now();
            let (mut shut, mut longest) = (None, Duration::ZERO);
            let (mut ours, mut longest_ours) = (None, Duration::ZERO);
            while start.elapsed() < busy {
                // SAFETY: plain calls, closed right after it was opened.
                let opened = unsafe { OpenClipboard(null_mut()) != 0 && CloseClipboard() != 0 };
                if opened {
                    (shut, ours) = (None, None);
                } else {
                    longest = longest.max(shut.get_or_insert_with(Instant::now).elapsed());
                    let mut pid = 0;
                    // SAFETY: plain calls; none has it open any more is no
                    // window, which has no process.
                    unsafe { GetWindowThreadProcessId(GetOpenClipboardWindow(), &mut pid) };
                    if pid == std::process::id() {
                        let since = ours.get_or_insert_with(Instant::now);
                        longest_ours = longest_ours.max(since.elapsed());
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
            let end = Instant::now() + Duration::from_secs(3);
            while Instant::now() < end {
                // SAFETY: messages of this thread; a valid MSG.
                unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                        DispatchMessageW(&msg);
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
            take_off(&copy);
            // SAFETY: the OleInitialize above went through.
            unsafe { OleUninitialize() };
            (longest, longest_ours)
        });
        let got = rx.recv_timeout(busy + Duration::from_secs(3));
        let (longest, ours) = copier.join().unwrap();
        println!("kept from it for {longest:?}, by this process {ours:?}");
        assert!(ours < ANSWER * 4 / 5, "open here for {ours:?}");
        assert!(
            longest < Duration::from_millis(400),
            "the clipboard was kept from it for {longest:?}"
        );
        assert_eq!(
            got.expect("its copy, once it is not busy"),
            [(MIME_TEXT.to_owned(), b"made on demand".to_vec())]
        );
    }

    #[test]
    fn a_clipboard_left_with_ole_formats_only_is_empty() {
        let ole = [0xc009, 0xc013];
        assert!(only_these(&[], &ole));
        assert!(only_these(&[0xc013, 0xc009], &ole));
        assert!(!only_these(&[0xc009, 0xc013, 13], &ole));
        assert!(!only_these(&[1], &ole));
    }
}
