//! Windows: the clipboard through a hidden message-only window on a thread of
//! its own, which `AddClipboardFormatListener` tells of every change.
//!
//! Read: `CF_UNICODETEXT`, `HTML Format` (CF_HTML) and an image, from the
//! registered `PNG` format when a program offers it, else `CF_DIBV5` or
//! `CF_DIB` converted to PNG. Written: `CF_UNICODETEXT`, `HTML Format`, and an
//! image as both `PNG` and `CF_DIB` (Windows makes the other bitmap formats
//! from that). Copied files are read from `CF_HDROP`, and put as `CF_HDROP`
//! with `Preferred DropEffect` set to copy. Changes this window made are not
//! reported.

use std::cell::RefCell;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows_sys::Win32::Foundation::{GlobalFree, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardOwner, GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW,
    RemoveClipboardFormatListener, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    MSG, PostMessageW, PostQuitMessage, RegisterClassW, WM_CLIPBOARDUPDATE, WM_CLOSE, WM_DESTROY,
    WNDCLASSW,
};

use crate::convert::{from_cf_html, text_to_utf16, to_cf_html, utf16_to_text};
use crate::files::{self, MIME_FILES, hdrop};
use crate::{
    ClipError, Clipboard, Formats, Gate, MIME_HTML, MIME_PNG, MIME_TEXT, OnChange, bitmap,
};

/// Tries to open the clipboard, which another program may hold for a moment.
const OPEN_TRIES: u32 = 20;
const OPEN_PAUSE: Duration = Duration::from_millis(10);
/// Largest DIB read: an 8K image at 32 bits, with room for any header.
const DIB_MAX: usize = bitmap::MAX_IMAGE_PIXELS as usize * 4 + 4096;
/// Largest `CF_HDROP` read.
const HDROP_MAX: usize = 16 << 20;
/// `DROPEFFECT_COPY`, for `Preferred DropEffect`.
const DROPEFFECT_COPY: u32 = 1;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn os_err(what: &str) -> ClipError {
    ClipError::Os(format!("{what}: {}", io::Error::last_os_error()))
}

struct Shared {
    gate: Gate,
    html: u32,
    png: u32,
    drop_effect: u32,
}

/// The window's state, on its thread.
struct Window {
    shared: Arc<Shared>,
    hwnd: HWND,
    last_seq: u32,
}

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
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
        let (html, png, drop_effect) = unsafe {
            (
                RegisterClipboardFormatW(wide("HTML Format").as_ptr()),
                RegisterClipboardFormatW(wide("PNG").as_ptr()),
                RegisterClipboardFormatW(wide("Preferred DropEffect").as_ptr()),
            )
        };
        if html == 0 || png == 0 || drop_effect == 0 {
            return Err(os_err("RegisterClipboardFormatW"));
        }
        let shared = Arc::new(Shared {
            gate: Gate::new(),
            html,
            png,
            drop_effect,
        });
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
        WINDOW.with(|w| {
            *w.borrow_mut() = Some(Window {
                shared,
                hwnd,
                last_seq: GetClipboardSequenceNumber(),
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
            WINDOW.with(|w| {
                if let Some(w) = w.borrow_mut().as_mut() {
                    w.changed();
                }
            });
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
struct Open;

impl Open {
    fn new(hwnd: HWND) -> Result<Open, ClipError> {
        for i in 0..OPEN_TRIES {
            // SAFETY: plain call; a window of this process.
            if unsafe { OpenClipboard(hwnd) } != 0 {
                return Ok(Open);
            }
            if i + 1 < OPEN_TRIES {
                thread::sleep(OPEN_PAUSE);
            }
        }
        Err(os_err("OpenClipboard"))
    }

    /// The bytes of `format`, if there and at most `max` long.
    fn get(&self, format: u32, max: usize) -> Result<Option<Vec<u8>>, ClipError> {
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

impl Window {
    fn changed(&mut self) {
        // SAFETY: plain calls.
        let (seq, owner) = unsafe { (GetClipboardSequenceNumber(), GetClipboardOwner()) };
        if seq == self.last_seq {
            return;
        }
        self.last_seq = seq;
        if owner == self.hwnd {
            return;
        }
        let generation = self.shared.gate.begin_read();
        let raw = match self.read() {
            Ok(raw) => raw,
            Err(e @ ClipError::TooLarge { .. }) => {
                eprintln!("clip: clipboard change {e}; not sent");
                return;
            }
            Err(e) => {
                eprintln!("clip: reading the clipboard: {e}");
                return;
            }
        };
        let formats = convert(raw);
        self.shared.gate.deliver(generation, formats);
    }

    fn read(&self) -> Result<Raw, ClipError> {
        let max = proto::MAX_FRAME_LEN;
        let open = Open::new(self.hwnd)?;
        let mut raw = Raw {
            hdrop: open.get(CF_HDROP as u32, HDROP_MAX)?,
            text: open.get(CF_UNICODETEXT as u32, max)?,
            html: open.get(self.shared.html, max)?,
            png: open.get(self.shared.png, max)?,
            ..Raw::default()
        };
        if raw.png.is_none() {
            raw.dibv5 = open.get(CF_DIBV5 as u32, DIB_MAX)?;
            raw.dib = open.get(CF_DIB as u32, DIB_MAX)?;
        }
        Ok(raw)
    }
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
                        eprintln!("clip: clipboard bitmap: {e}");
                        None
                    }
                }),
        };
    if let Some(p) = png {
        formats.push((MIME_PNG.to_owned(), p));
    }
    formats
}

impl Clipboard for WinClipboard {
    fn watch(&mut self, on_change: OnChange) {
        self.shared.gate.watch(on_change);
    }

    fn set(&mut self, formats: Formats) -> Result<(), ClipError> {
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
            self.shared
                .gate
                .peer_set(&[(MIME_FILES.to_owned(), files::uri_list(&paths))]);
            return self.put_all(&out);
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
                        Err(e) => eprintln!("clip: image to bitmap: {e}"),
                    }
                    out.push((self.shared.png, data.clone()));
                }
            }
        }
        self.shared.gate.peer_set(&items);
        self.put_all(&out)
    }
}

impl WinClipboard {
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
                eprintln!("clip: setting the clipboard: {e}");
                Ok(())
            }
            None => Ok(()),
        }
    }
}
