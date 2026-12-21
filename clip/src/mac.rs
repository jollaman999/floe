//! macOS: the general pasteboard (`NSPasteboard`), called through the
//! Objective-C runtime.
//!
//! Read and written: plain text (`public.utf8-plain-text`), HTML
//! (`public.html`) and PNG (`public.png`). Files the peer copied are put as
//! file URLs, for Finder to paste; files copied here are not read, nor an
//! image only on the pasteboard as TIFF. The pasteboard has no change
//! notification; a thread compares its change count four times a second.
//! Changes this side made are not reported. A change leaving no type is a
//! pasteboard emptied ([`Gate::emptied`]); one with a type of
//! [`mark::mac`] is not read ([`Gate::secret`]).

use std::ffi::{CStr, CString, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::convert::{normalize_html, normalize_text};
use crate::files::{self, MIME_FILES};
use crate::{ClipError, Clipboard, Formats, Gate, MIME_HTML, MIME_PNG, MIME_TEXT, OnChange, mark};

type Id = *mut c_void;
type Sel = *mut c_void;

#[cfg_attr(target_os = "macos", link(name = "objc"))]
unsafe extern "C" {
    fn objc_getClass(name: *const std::ffi::c_char) -> Id;
    fn sel_registerName(name: *const std::ffi::c_char) -> Sel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[cfg_attr(target_os = "macos", link(name = "AppKit", kind = "framework"))]
unsafe extern "C" {
    static NSPasteboardTypeString: Id;
    static NSPasteboardTypeHTML: Id;
    static NSPasteboardTypePNG: Id;
}

const POLL: Duration = Duration::from_millis(250);

/// `objc_msgSend` with the signature of the method called. The runtime
/// entry point has none of its own and must be called through the right one.
macro_rules! msg {
    ($ret:ty; $obj:expr, $sel:expr $(, $arg:expr => $t:ty)*) => {{
        let f: unsafe extern "C" fn(Id, Sel $(, $t)*) -> $ret =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        f($obj, sel($sel) $(, $arg)*)
    }};
}

/// # Safety
/// Calls into the Objective-C runtime.
unsafe fn sel(name: &CStr) -> Sel {
    unsafe { sel_registerName(name.as_ptr()) }
}

/// An autorelease pool for the calls made while it lives.
struct Pool(*mut c_void);

impl Pool {
    fn new() -> Pool {
        // SAFETY: popped on drop, on the same thread.
        Pool(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: pushed by `Pool::new`.
        unsafe { objc_autoreleasePoolPop(self.0) }
    }
}

/// # Safety
/// Calls into the Objective-C runtime; keep a [`Pool`] alive around it.
unsafe fn pasteboard() -> Result<Id, ClipError> {
    unsafe {
        let class = objc_getClass(c"NSPasteboard".as_ptr());
        if class.is_null() {
            return Err(ClipError::Os("no NSPasteboard class".into()));
        }
        let pb = msg!(Id; class, c"generalPasteboard");
        if pb.is_null() {
            return Err(ClipError::Os("no general pasteboard".into()));
        }
        Ok(pb)
    }
}

fn change_count() -> Result<isize, ClipError> {
    let _pool = Pool::new();
    // SAFETY: a method of the pasteboard with no arguments.
    unsafe {
        let pb = pasteboard()?;
        Ok(msg!(isize; pb, c"changeCount"))
    }
}

/// The three types, in the order of [`crate::usable`].
fn types() -> [(&'static str, Id); 3] {
    // SAFETY: constant NSString objects of AppKit.
    unsafe {
        [
            (MIME_TEXT, NSPasteboardTypeString),
            (MIME_HTML, NSPasteboardTypeHTML),
            (MIME_PNG, NSPasteboardTypePNG),
        ]
    }
}

/// What a change left on the pasteboard.
enum Read {
    Formats(Formats),
    /// No type at all.
    Empty,
    /// A copy with this mark, and its text for its digest only (see
    /// `Gate::secret`).
    Secret(&'static str, Vec<u8>),
}

/// The type names the pasteboard holds now.
///
/// # Safety
/// Calls into the Objective-C runtime; keep a [`Pool`] alive around it.
unsafe fn type_names(pb: Id) -> Vec<String> {
    unsafe {
        let list = msg!(Id; pb, c"types");
        if list.is_null() {
            return Vec::new();
        }
        let n = msg!(usize; list, c"count");
        (0..n)
            .filter_map(|i| {
                let s = msg!(Id; list, c"objectAtIndex:", i => usize);
                if s.is_null() {
                    return None;
                }
                let p = msg!(*const c_char; s, c"UTF8String");
                (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
            })
            .collect()
    }
}

/// What the pasteboard holds in the three types, and its change count.
fn read() -> Result<(Read, isize), ClipError> {
    let max = proto::MAX_FRAME_LEN;
    let _pool = Pool::new();
    let mut formats = Vec::new();
    // SAFETY: NSPasteboard, NSArray, NSString and NSData methods; the bytes
    // are copied while the pool keeps the objects alive.
    unsafe {
        let pb = pasteboard()?;
        let count = msg!(isize; pb, c"changeCount");
        let names = type_names(pb);
        if names.is_empty() {
            return Ok((Read::Empty, count));
        }
        let secret = mark::mac(&names);
        for (mime, ty) in types() {
            if secret.is_some() && mime != MIME_TEXT {
                continue;
            }
            let data = msg!(Id; pb, c"dataForType:", ty => Id);
            if data.is_null() {
                continue;
            }
            let len = msg!(usize; data, c"length");
            if len > max && secret.is_some() {
                continue;
            }
            if len > max {
                return Err(ClipError::TooLarge { len, max });
            }
            let bytes = msg!(*const u8; data, c"bytes");
            let raw = if bytes.is_null() || len == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(bytes, len).to_vec()
            };
            let value = match mime {
                MIME_TEXT => normalize_text(&raw),
                MIME_HTML => normalize_html(&raw),
                _ => raw,
            };
            if !value.is_empty() {
                formats.push((mime.to_owned(), value));
            }
        }
        if let Some(m) = secret {
            let text = formats.pop().map(|(_, t)| t).unwrap_or_default();
            return Ok((Read::Secret(m, text), count));
        }
        Ok((Read::Formats(formats), count))
    }
}

/// Empties the pasteboard if its change count is still `own`, what this
/// side wrote last; returns the change count after, or `None`.
fn clear_if(own: isize) -> Result<Option<isize>, ClipError> {
    let _pool = Pool::new();
    // SAFETY: NSPasteboard methods with no arguments.
    unsafe {
        let pb = pasteboard()?;
        if msg!(isize; pb, c"changeCount") != own {
            return Ok(None);
        }
        Ok(Some(msg!(isize; pb, c"clearContents")))
    }
}

/// Empties the pasteboard, puts `items` and returns the change count after.
fn write(items: &Formats) -> Result<isize, ClipError> {
    let _pool = Pool::new();
    // SAFETY: NSPasteboard and NSData methods; NSData copies the bytes.
    unsafe {
        let pb = pasteboard()?;
        let data_class = objc_getClass(c"NSData".as_ptr());
        if data_class.is_null() {
            return Err(ClipError::Os("no NSData class".into()));
        }
        msg!(isize; pb, c"clearContents");
        let mut put = 0;
        for (mime, bytes) in items {
            let Some((_, ty)) = types().into_iter().find(|(m, _)| m == mime) else {
                continue;
            };
            let data = msg!(Id; data_class, c"dataWithBytes:length:",
                bytes.as_ptr() as *const c_void => *const c_void, bytes.len() => usize);
            if data.is_null() {
                continue;
            }
            if msg!(u8; pb, c"setData:forType:", data => Id, ty => Id) != 0 {
                put += 1;
            }
        }
        let count = msg!(isize; pb, c"changeCount");
        if put == 0 {
            return Err(ClipError::Os(
                "the pasteboard took none of the types".into(),
            ));
        }
        Ok(count)
    }
}

/// Empties the pasteboard, puts `paths` as file URLs and returns the
/// change count after.
fn write_files(paths: &[PathBuf]) -> Result<isize, ClipError> {
    let names = paths
        .iter()
        .map(|p| CString::new(p.as_os_str().as_bytes()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| ClipError::Os("a path with a NUL".into()))?;
    let _pool = Pool::new();
    // SAFETY: NSString, NSURL, NSMutableArray and NSPasteboard methods; the
    // strings are copied, the objects autoreleased into the pool.
    unsafe {
        let pb = pasteboard()?;
        let [string, url, array] =
            [c"NSString", c"NSURL", c"NSMutableArray"].map(|c| objc_getClass(c.as_ptr()));
        if string.is_null() || url.is_null() || array.is_null() {
            return Err(ClipError::Os(
                "no NSString, NSURL or NSMutableArray class".into(),
            ));
        }
        let list = msg!(Id; array, c"array");
        if list.is_null() {
            return Err(ClipError::Os("no array".into()));
        }
        for name in &names {
            let path = msg!(Id; string, c"stringWithUTF8String:", name.as_ptr() => *const c_char);
            if path.is_null() {
                return Err(ClipError::Os(format!("not UTF-8: {name:?}")));
            }
            let u = msg!(Id; url, c"fileURLWithPath:", path => Id);
            if u.is_null() {
                return Err(ClipError::Os(format!("no URL for {name:?}")));
            }
            msg!((); list, c"addObject:", u => Id);
        }
        msg!(isize; pb, c"clearContents");
        if msg!(u8; pb, c"writeObjects:", list => Id) == 0 {
            return Err(ClipError::Os("the pasteboard took no files".into()));
        }
        Ok(msg!(isize; pb, c"changeCount"))
    }
}

struct Shared {
    gate: Gate,
    /// The change count after this side last wrote; a change with this count
    /// is not reported.
    own: AtomicIsize,
    stop: AtomicBool,
    /// Held while writing, so the watcher does not read half a change.
    writing: Mutex<()>,
}

/// The macOS pasteboard. Dropping it ends the watching thread.
pub struct MacClipboard {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl MacClipboard {
    pub fn new() -> Result<Self, ClipError> {
        let first = change_count()?;
        let shared = Arc::new(Shared {
            gate: Gate::new(),
            own: AtomicIsize::new(first),
            stop: AtomicBool::new(false),
            writing: Mutex::new(()),
        });
        let thread = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("clip-watch".into())
                .spawn(move || watch_loop(&shared, first))
                .map_err(|e| ClipError::Os(e.to_string()))?
        };
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }
}

impl Drop for MacClipboard {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn watch_loop(shared: &Shared, mut last: isize) {
    while !shared.stop.load(Ordering::Acquire) {
        thread::sleep(POLL);
        let count = match change_count() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("clip: pasteboard: {e}");
                continue;
            }
        };
        if count == last {
            continue;
        }
        let _writing = shared.writing.lock().unwrap_or_else(|e| e.into_inner());
        last = count;
        if count == shared.own.load(Ordering::Acquire) {
            continue;
        }
        let generation = shared.gate.begin_read();
        match read() {
            Ok((read, at)) => {
                last = at;
                match read {
                    Read::Formats(formats) => shared.gate.deliver(generation, formats),
                    Read::Empty => shared.gate.emptied(generation),
                    Read::Secret(m, text) => shared.gate.secret(generation, m, text),
                };
            }
            Err(e @ ClipError::TooLarge { .. }) => {
                eprintln!("clip: clipboard change {e}; not sent");
                shared.gate.deliver(generation, Vec::new());
            }
            Err(e) => {
                eprintln!("clip: reading the pasteboard: {e}");
                shared.gate.deliver(generation, Vec::new());
            }
        }
    }
}

impl Clipboard for MacClipboard {
    fn sharing(&self) -> Option<crate::Sharing> {
        Some(self.shared.gate.sharing())
    }

    fn watch(&mut self, on_change: OnChange) {
        self.shared.gate.watch(on_change);
    }

    fn set(&mut self, formats: Formats) -> Result<(), ClipError> {
        let paths = files::files_of(&formats);
        let items = match &paths {
            Some(p) => vec![(MIME_FILES.to_owned(), files::uri_list(p))],
            None => crate::usable(formats)?,
        };
        let _writing = self
            .shared
            .writing
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.shared.gate.peer_set(&items);
        let count = match &paths {
            Some(p) => write_files(p)?,
            None => write(&items)?,
        };
        self.shared.own.store(count, Ordering::Release);
        Ok(())
    }

    fn clear(&mut self, fp: u64) -> Result<bool, ClipError> {
        let _writing = self
            .shared
            .writing
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self.shared.gate.peer_clear(fp) {
            return Ok(false);
        }
        // Changed since by another program, whose change is yet to be read.
        let Some(count) = clear_if(self.shared.own.load(Ordering::Acquire))? else {
            return Ok(false);
        };
        self.shared.own.store(count, Ordering::Release);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use std::sync::Mutex;

    /// Empties the pasteboard and puts `items`, (type, bytes), as another
    /// program would.
    fn put_raw(items: &[(&str, &[u8])]) {
        let _pool = Pool::new();
        // SAFETY: NSString, NSData and NSPasteboard methods; the objects are
        // autoreleased into the pool.
        unsafe {
            let pb = pasteboard().unwrap();
            let string = objc_getClass(c"NSString".as_ptr());
            let data_class = objc_getClass(c"NSData".as_ptr());
            msg!(isize; pb, c"clearContents");
            for (ty, bytes) in items {
                let name = CString::new(*ty).unwrap();
                let t = msg!(Id; string, c"stringWithUTF8String:", name.as_ptr() => *const c_char);
                let d = msg!(Id; data_class, c"dataWithBytes:length:",
                    bytes.as_ptr() as *const c_void => *const c_void, bytes.len() => usize);
                assert_ne!(msg!(u8; pb, c"setData:forType:", d => Id, t => Id), 0);
            }
        }
    }

    /// Ignored: it takes the pasteboard of whoever runs it.
    #[test]
    #[ignore]
    fn marked_copies_are_not_read_and_emptying_is_told_and_done() {
        let got: Arc<Mutex<Vec<Formats>>> = Arc::default();
        let mut cb = MacClipboard::new().unwrap();
        let g = got.clone();
        cb.watch(Box::new(move |f| {
            g.lock().unwrap().push(f);
            true
        }));
        let wait = |n: usize| {
            for _ in 0..40 {
                if got.lock().unwrap().len() >= n {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            got.lock().unwrap().clone()
        };
        let text = |t: &str| vec![(MIME_TEXT.to_owned(), t.as_bytes().to_vec())];
        let plain = "public.utf8-plain-text";

        for mark in [mark::MAC_CONCEALED, mark::MAC_TRANSIENT] {
            put_raw(&[(plain, b"hunter2"), (mark, b"")]);
            thread::sleep(POLL * 4);
        }
        put_raw(&[(plain, b"plain")]);
        assert_eq!(wait(1), vec![text("plain")]);
        // Another program empties it: told with an empty list.
        clear_if(change_count().unwrap()).unwrap().unwrap();
        assert_eq!(wait(2)[1], Formats::new());

        // The peer's copy is emptied while it is there...
        let peer = text("from the peer");
        let fp = crate::fingerprint(&peer).unwrap();
        cb.set(peer.clone()).unwrap();
        assert_eq!(cb.clear(fp), Ok(true));
        assert!(matches!(read().unwrap().0, Read::Empty));
        // ...and not once the user copied something else.
        cb.set(peer).unwrap();
        put_raw(&[(plain, b"user")]);
        assert_eq!(wait(3)[2], text("user"));
        assert_eq!(cb.clear(fp), Ok(false));
        assert!(matches!(read().unwrap().0, Read::Formats(f) if f == text("user")));
        assert_eq!(got.lock().unwrap().len(), 3);
    }

    /// What is put right after the pasteboard was emptied stays, and
    /// emptying leaves what another program put since, its change not
    /// read yet. Ignored: it takes the pasteboard of whoever runs it. CI
    /// runs it.
    #[test]
    #[ignore]
    fn emptying_keeps_what_comes_after_and_what_another_program_put() {
        let got: Arc<Mutex<Vec<Formats>>> = Arc::default();
        let mut cb = MacClipboard::new().unwrap();
        let g = got.clone();
        cb.watch(Box::new(move |f| {
            g.lock().unwrap().push(f);
            true
        }));
        let text = |t: &str| vec![(MIME_TEXT.to_owned(), t.as_bytes().to_vec())];
        let first = text("first");
        cb.set(first.clone()).unwrap();
        assert_eq!(cb.clear(crate::fingerprint(&first).unwrap()), Ok(true));
        cb.set(text("second")).unwrap();
        thread::sleep(POLL * 4);
        assert!(matches!(read().unwrap().0, Read::Formats(f) if f == text("second")));
        assert!(got.lock().unwrap().is_empty(), "nothing reported");

        let mine = text("mine");
        cb.set(mine.clone()).unwrap();
        put_raw(&[("public.utf8-plain-text", b"theirs")]);
        assert_eq!(cb.clear(crate::fingerprint(&mine).unwrap()), Ok(false));
        assert!(matches!(read().unwrap().0, Read::Formats(f) if f == text("theirs")));
    }

    /// Ignored: it takes the pasteboard of whoever runs it. CI runs it.
    #[test]
    #[ignore]
    fn files_go_on_the_pasteboard_as_file_urls() {
        let dir = std::env::temp_dir().join(format!("floe-mac-clip-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a b.txt");
        fs::write(&a, b"x").unwrap();
        let mut cb = MacClipboard::new().unwrap();
        cb.set(vec![(MIME_FILES.to_owned(), files::uri_list(&[a.clone()]))])
            .unwrap();
        let out = Command::new("osascript")
            .args(["-e", "POSIX path of (the clipboard as «class furl»)"])
            .output()
            .unwrap();
        let got = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let same = fs::canonicalize(&got).ok() == fs::canonicalize(&a).ok();
        let _ = fs::remove_dir_all(&dir);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(same, "{got:?} for {}", a.display());

        cb.set(vec![(MIME_TEXT.to_owned(), b"after".to_vec())])
            .unwrap();
        let out = Command::new("osascript")
            .args(["-e", "the clipboard as text"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "after");
    }
}
