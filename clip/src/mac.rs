//! macOS: the general pasteboard (`NSPasteboard`), called through the
//! Objective-C runtime.
//!
//! Read and written: plain text (`public.utf8-plain-text`), HTML
//! (`public.html`) and PNG (`public.png`). An image on the pasteboard as TIFF
//! only (`public.tiff`, as Safari copies one) is read as PNG, unless file
//! URLs are there too (Finder puts the files' icons as TIFF). Files copied
//! here (file URLs, as Finder copies them) are read as [`MIME_FILES`]; files
//! the peer copied are put as file URLs, for Finder to paste. File URLs the
//! pasteboard takes and drops again, as it does those of files on a network
//! volume, are told as [`ClipError::Refused`] (see [`files_kept`]). The
//! pasteboard has no change
//! notification; a thread compares its change count four times a second.
//! Changes this side made are not reported. A change leaving no type is a
//! pasteboard emptied ([`Gate::emptied`]); one with a type of
//! [`mark::mac`] is not read ([`Gate::secret`]).

use std::ffi::{CStr, CString, OsStr, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::convert::{normalize_html, normalize_text};
use crate::files::{self, MIME_FILES};
use crate::{
    ClipError, Clipboard, Formats, Gate, MIME_HTML, MIME_PNG, MIME_TEXT, OnChange, bitmap, mark,
};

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
    static NSPasteboardTypeTIFF: Id;
    static NSPasteboardURLReadingFileURLsOnlyKey: Id;
}

// The Pasteboard Manager's view of a pasteboard: unlike `NSPasteboard`,
// which answers from what this process wrote, it asks the pasteboard
// server, so it sees what the server kept.
#[cfg_attr(
    target_os = "macos",
    link(name = "ApplicationServices", kind = "framework")
)]
unsafe extern "C" {
    fn PasteboardCreate(name: Id, out: *mut *mut c_void) -> i32;
    fn PasteboardSynchronize(pasteboard: *mut c_void) -> u32;
    fn PasteboardGetItemCount(pasteboard: *mut c_void, count: *mut usize) -> i32;
}

#[cfg_attr(target_os = "macos", link(name = "CoreFoundation", kind = "framework"))]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

const POLL: Duration = Duration::from_millis(250);
/// How long after putting file URLs the pasteboard is looked at once more,
/// for an entry it drops a little later.
const FILES_RECHECK: Duration = Duration::from_millis(50);

const TYPE_TIFF: &str = "public.tiff";
const TYPE_FILE_URL: &str = "public.file-url";
/// `NSBitmapImageFileTypePNG`.
const BITMAP_FILE_TYPE_PNG: usize = 4;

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
    /// What was read, and the types too large for it.
    Formats(Formats, Vec<&'static str>),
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

/// Whether the image is read from the TIFF: there is one, no PNG was read,
/// and no file URLs are there, whose icons the TIFF would be.
fn takes_tiff(names: &[String], formats: &Formats) -> bool {
    names.iter().any(|n| n == TYPE_TIFF)
        && !names.iter().any(|n| n == TYPE_FILE_URL)
        && !formats.iter().any(|(m, _)| m == MIME_PNG)
}

/// The first image of the pasteboard's TIFF as PNG, `None` without a TIFF.
/// One over [`bitmap::MAX_IMAGE_PIXELS`] is refused before it is encoded.
///
/// # Safety
/// Calls into the Objective-C runtime; keep a [`Pool`] alive around it.
unsafe fn tiff_png(pb: Id) -> Result<Option<Vec<u8>>, ClipError> {
    unsafe {
        let tiff = msg!(Id; pb, c"dataForType:", NSPasteboardTypeTIFF => Id);
        if tiff.is_null() {
            return Ok(None);
        }
        let [rep_class, dict_class] =
            [c"NSBitmapImageRep", c"NSDictionary"].map(|c| objc_getClass(c.as_ptr()));
        if rep_class.is_null() || dict_class.is_null() {
            return Err(ClipError::Os(
                "no NSBitmapImageRep or NSDictionary class".into(),
            ));
        }
        let rep = msg!(Id; rep_class, c"imageRepWithData:", tiff => Id);
        if rep.is_null() {
            return Err(ClipError::Image("the TIFF cannot be read".into()));
        }
        let width = msg!(isize; rep, c"pixelsWide");
        let height = msg!(isize; rep, c"pixelsHigh");
        if width <= 0
            || height <= 0
            || (width as u64).saturating_mul(height as u64) > bitmap::MAX_IMAGE_PIXELS
        {
            return Err(ClipError::Image(format!(
                "{width}x{height} is empty or too large"
            )));
        }
        let properties = msg!(Id; dict_class, c"dictionary");
        let png = msg!(Id; rep, c"representationUsingType:properties:",
            BITMAP_FILE_TYPE_PNG => usize, properties => Id);
        if png.is_null() {
            return Err(ClipError::Image("the TIFF cannot be made a PNG".into()));
        }
        let len = msg!(usize; png, c"length");
        let bytes = msg!(*const u8; png, c"bytes");
        if bytes.is_null() || len == 0 {
            return Ok(None);
        }
        Ok(Some(std::slice::from_raw_parts(bytes, len).to_vec()))
    }
}

/// The paths of the file URLs on the pasteboard, those of file references
/// (`file:///.file/id=...`) resolved; `None` without any, or when one is
/// not of a file there.
///
/// # Safety
/// Calls into the Objective-C runtime; keep a [`Pool`] alive around it.
unsafe fn file_paths(pb: Id) -> Option<Vec<PathBuf>> {
    unsafe {
        let [url, array, dict, number] =
            [c"NSURL", c"NSArray", c"NSDictionary", c"NSNumber"].map(|c| objc_getClass(c.as_ptr()));
        if [url, array, dict, number].iter().any(|c| c.is_null()) {
            return None;
        }
        let classes = msg!(Id; array, c"arrayWithObject:", url => Id);
        let yes = msg!(Id; number, c"numberWithBool:", 1 => u8);
        let options = msg!(Id; dict, c"dictionaryWithObject:forKey:",
            yes => Id, NSPasteboardURLReadingFileURLsOnlyKey => Id);
        if classes.is_null() || options.is_null() {
            return None;
        }
        let list = msg!(Id; pb, c"readObjectsForClasses:options:", classes => Id, options => Id);
        if list.is_null() {
            return None;
        }
        let n = msg!(usize; list, c"count");
        let mut paths = Vec::with_capacity(n);
        for i in 0..n {
            let u = msg!(Id; list, c"objectAtIndex:", i => usize);
            let file = if u.is_null() {
                u
            } else {
                msg!(Id; u, c"filePathURL")
            };
            if file.is_null() {
                return None;
            }
            let p = msg!(*const c_char; file, c"fileSystemRepresentation");
            if p.is_null() {
                return None;
            }
            paths.push(PathBuf::from(OsStr::from_bytes(
                CStr::from_ptr(p).to_bytes(),
            )));
        }
        (!paths.is_empty()).then_some(paths)
    }
}

/// What the pasteboard holds in the three types, and its change count. An
/// image only there as TIFF is read as PNG (see [`takes_tiff`]); the PNG,
/// not the TIFF, is held to the size limit.
fn read() -> Result<(Read, isize), ClipError> {
    let max = proto::MAX_FRAME_LEN;
    let _pool = Pool::new();
    let mut formats = Vec::new();
    let mut left = Vec::new();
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
        if secret.is_none() && names.iter().any(|n| n == TYPE_FILE_URL) {
            match file_paths(pb) {
                Some(paths) => formats.push((MIME_FILES.to_owned(), files::uri_list(&paths))),
                None => proto::logln!(
                    "clip: pasteboard file URLs not all of local files; not sent as files"
                ),
            }
        }
        for (mime, ty) in types() {
            if secret.is_some() && mime != MIME_TEXT {
                continue;
            }
            let data = msg!(Id; pb, c"dataForType:", ty => Id);
            if data.is_null() {
                continue;
            }
            let len = msg!(usize; data, c"length");
            if len > max {
                if secret.is_none() {
                    proto::logln!("clip: pasteboard {mime} of {len} bytes exceeds {max}; not sent");
                    left.push(mime);
                }
                continue;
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
        if !left.contains(&MIME_PNG) && takes_tiff(&names, &formats) {
            match tiff_png(pb) {
                Ok(Some(png)) if png.len() > max => {
                    proto::logln!(
                        "clip: pasteboard TIFF of {} bytes as PNG exceeds {max}; not sent",
                        png.len()
                    );
                    left.push(MIME_PNG);
                }
                Ok(Some(png)) => formats.push((MIME_PNG.to_owned(), png)),
                Ok(None) => {}
                Err(e) => proto::logln!("clip: pasteboard TIFF: {e}"),
            }
        }
        Ok((Read::Formats(formats, left), count))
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

/// How many items the pasteboard server holds, `None` when it cannot be
/// asked.
fn items_kept() -> Option<usize> {
    let _pool = Pool::new();
    // SAFETY: a Pasteboard Manager reference made, used and released here;
    // the name, an NSString, stands for the CFString it is bridged to.
    unsafe {
        let string = objc_getClass(c"NSString".as_ptr());
        if string.is_null() {
            return None;
        }
        let name = msg!(Id; string, c"stringWithUTF8String:",
            c"com.apple.pasteboard.clipboard".as_ptr() => *const c_char);
        if name.is_null() {
            return None;
        }
        let mut pb = std::ptr::null_mut();
        if PasteboardCreate(name, &mut pb) != 0 || pb.is_null() {
            return None;
        }
        PasteboardSynchronize(pb);
        let mut n = 0;
        let r = PasteboardGetItemCount(pb, &mut n);
        CFRelease(pb);
        (r == 0).then_some(n)
    }
}

/// Whether the pasteboard kept the `n` file URLs just put, by what the
/// server holds (see [`items_kept`]), at once and [`FILES_RECHECK`] later.
/// It takes them all and drops them again when it cannot let other programs
/// read them (a file on a network volume, as copies mounted while they come
/// in are, or in a folder this program may not open): `writeObjects:` says
/// yes, and `NSPasteboard` goes on answering from this process.
fn files_kept(n: usize) -> Result<(), ClipError> {
    for wait in [Duration::ZERO, FILES_RECHECK] {
        thread::sleep(wait);
        match items_kept() {
            Some(kept) if kept != n => {
                return Err(ClipError::Refused(format!(
                    "the pasteboard dropped the files it took ({kept} of {n} items kept)"
                )));
            }
            Some(_) => {}
            None => return Ok(()),
        }
    }
    Ok(())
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
    /// The change count looked at last ([`look`]).
    seen: AtomicIsize,
    stop: AtomicBool,
    /// Held while writing, so the watcher does not read half a change, and
    /// while reading.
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
            seen: AtomicIsize::new(first),
            stop: AtomicBool::new(false),
            writing: Mutex::new(()),
        });
        let thread = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("clip-watch".into())
                .spawn(move || watch_loop(&shared))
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

fn watch_loop(shared: &Shared) {
    while !shared.stop.load(Ordering::Acquire) {
        thread::sleep(POLL);
        let _writing = shared.writing.lock().unwrap_or_else(|e| e.into_inner());
        look(shared);
    }
}

/// Reports what another program put on the pasteboard since the last look.
/// Called with `writing` held.
fn look(shared: &Shared) {
    let count = match change_count() {
        Ok(c) => c,
        Err(e) => {
            proto::logln!("clip: pasteboard: {e}");
            return;
        }
    };
    if count == shared.seen.load(Ordering::Acquire) {
        return;
    }
    shared.seen.store(count, Ordering::Release);
    if count == shared.own.load(Ordering::Acquire) {
        return;
    }
    let generation = shared.gate.begin_read();
    match read() {
        Ok((read, at)) => {
            shared.seen.store(at, Ordering::Release);
            match read {
                Read::Formats(formats, left) => shared.gate.deliver_part(generation, formats, left),
                Read::Empty => shared.gate.emptied(generation),
                Read::Secret(m, text) => shared.gate.secret(generation, m, text),
            };
        }
        Err(e) => {
            proto::logln!("clip: reading the pasteboard: {e}");
            shared.gate.deliver(generation, Vec::new());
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

    fn put(
        &mut self,
        formats: Formats,
        fp: Option<u64>,
        wanted: &dyn Fn() -> bool,
    ) -> Result<bool, ClipError> {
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
        // A copy made since the last look is newer than these.
        look(&self.shared);
        if !self.shared.gate.peer_put(fp, wanted) {
            return Ok(false);
        }
        let put = || {
            let count = match &paths {
                Some(p) => write_files(p)?,
                None => write(&items)?,
            };
            self.shared.own.store(count, Ordering::Release);
            match &paths {
                Some(p) => files_kept(p.len()).map(|()| true),
                None => Ok(true),
            }
        };
        put().inspect_err(|_| self.shared.gate.put_failed(fp))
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
        let Some(count) = clear_if(self.shared.own.load(Ordering::Acquire))
            .inspect_err(|_| self.shared.gate.clear_failed(fp))?
        else {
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
        assert!(matches!(read().unwrap().0, Read::Formats(f, _) if f == text("user")));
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
        assert!(matches!(read().unwrap().0, Read::Formats(f, _) if f == text("second")));
        assert!(got.lock().unwrap().is_empty(), "nothing reported");

        let mine = text("mine");
        cb.set(mine.clone()).unwrap();
        put_raw(&[("public.utf8-plain-text", b"theirs")]);
        assert_eq!(cb.clear(crate::fingerprint(&mine).unwrap()), Ok(false));
        assert!(matches!(read().unwrap().0, Read::Formats(f, _) if f == text("theirs")));
    }

    #[test]
    fn the_tiff_is_taken_without_a_png_or_file_urls() {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let png = vec![(MIME_PNG.to_owned(), b"png".to_vec())];
        let text = vec![(MIME_TEXT.to_owned(), b"text".to_vec())];
        assert!(takes_tiff(&names(&[TYPE_TIFF]), &Formats::new()));
        assert!(takes_tiff(
            &names(&["public.utf8-plain-text", TYPE_TIFF]),
            &text
        ));
        assert!(!takes_tiff(&names(&[TYPE_TIFF, "public.png"]), &png));
        assert!(!takes_tiff(
            &names(&[TYPE_FILE_URL, TYPE_TIFF]),
            &Formats::new()
        ));
        assert!(!takes_tiff(&names(&["public.png"]), &Formats::new()));
    }

    /// `png` as a TIFF file, made by sips as another program would.
    fn tiff_of(png: &[u8], dir: &std::path::Path) -> Vec<u8> {
        let (a, b) = (dir.join("a.png"), dir.join("a.tiff"));
        fs::write(&a, png).unwrap();
        let out = Command::new("sips")
            .args(["-s", "format", "tiff"])
            .arg(&a)
            .arg("--out")
            .arg(&b)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        fs::read(&b).unwrap()
    }

    /// An image only on the pasteboard as TIFF is reported as PNG; one
    /// beside a PNG is read from the PNG, and one beside file URLs (their
    /// icons) is not read, the files are. Ignored: it takes the pasteboard of whoever runs
    /// it. CI runs it.
    #[test]
    #[ignore]
    fn an_image_only_there_as_tiff_is_read_as_png() {
        let dir = std::env::temp_dir().join(format!("floe-mac-tiff-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let png = crate::bitmap::tests::sample_png(6, 4, 255);
        let tiff = tiff_of(&png, &dir);
        let _ = fs::remove_dir_all(&dir);
        assert!(tiff.starts_with(b"MM\0*") || tiff.starts_with(b"II*\0"));

        let got: Arc<Mutex<Vec<Formats>>> = Arc::default();
        let mut cb = MacClipboard::new().unwrap();
        let g = got.clone();
        cb.watch(Box::new(move |f| {
            g.lock().unwrap().push(f);
            true
        }));
        put_raw(&[(TYPE_TIFF, &tiff)]);
        for _ in 0..40 {
            if !got.lock().unwrap().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let got = got.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].len(), 1);
        assert_eq!(got[0][0].0, MIME_PNG);
        assert_eq!(
            crate::bitmap::png_pixels(&got[0][0].1).unwrap(),
            crate::bitmap::png_pixels(&png).unwrap()
        );

        let other = crate::bitmap::tests::sample_png(3, 2, 255);
        put_raw(&[("public.png", &other), (TYPE_TIFF, &tiff)]);
        let png_only = vec![(MIME_PNG.to_owned(), other)];
        assert!(matches!(read().unwrap().0, Read::Formats(f, _) if f == png_only));

        put_raw(&[
            (TYPE_FILE_URL, b"file:///tmp/a.png"),
            ("public.utf8-plain-text", b"a.png"),
            (TYPE_TIFF, &tiff),
        ]);
        let listed = vec![
            (
                MIME_FILES.to_owned(),
                files::uri_list(&[PathBuf::from("/tmp/a.png")]),
            ),
            (MIME_TEXT.to_owned(), b"a.png".to_vec()),
        ];
        assert!(matches!(read().unwrap().0, Read::Formats(f, _) if f == listed));
    }

    /// Puts `paths` as Finder copies files: file reference URLs
    /// (`file:///.file/id=...`) and their names as text.
    fn put_as_finder(paths: &[PathBuf]) {
        let _pool = Pool::new();
        // SAFETY: NSString, NSURL, NSMutableArray and NSPasteboard methods;
        // the objects are autoreleased into the pool.
        unsafe {
            let pb = pasteboard().unwrap();
            let [string, url, array] =
                [c"NSString", c"NSURL", c"NSMutableArray"].map(|c| objc_getClass(c.as_ptr()));
            let list = msg!(Id; array, c"array");
            for p in paths {
                let name = CString::new(p.as_os_str().as_bytes()).unwrap();
                let path =
                    msg!(Id; string, c"stringWithUTF8String:", name.as_ptr() => *const c_char);
                let u = msg!(Id; url, c"fileURLWithPath:", path => Id);
                let r = msg!(Id; u, c"fileReferenceURL");
                assert!(!r.is_null(), "no file reference for {}", p.display());
                msg!((); list, c"addObject:", r => Id);
            }
            msg!(isize; pb, c"clearContents");
            assert_ne!(msg!(u8; pb, c"writeObjects:", list => Id), 0);
            let names: Vec<_> = paths
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect();
            let text = CString::new(names.join("\n")).unwrap();
            let t = msg!(Id; string, c"stringWithUTF8String:", text.as_ptr() => *const c_char);
            assert_ne!(
                msg!(u8; pb, c"setString:forType:", t => Id, NSPasteboardTypeString => Id),
                0
            );
        }
    }

    /// Files copied in Finder are reported as a file list of their paths,
    /// beside their names; the peer's files this side put are not.
    /// Ignored: it takes the pasteboard of whoever runs it. CI runs it.
    #[test]
    #[ignore]
    fn files_copied_here_are_read_as_a_file_list() {
        let dir = std::env::temp_dir().join(format!("floe-mac-copied-{}", std::process::id()));
        fs::create_dir_all(dir.join("folder")).unwrap();
        let dir = fs::canonicalize(&dir).unwrap();
        let (a, b) = (dir.join("a b.txt"), dir.join("folder"));
        fs::write(&a, b"x").unwrap();

        let got: Arc<Mutex<Vec<Formats>>> = Arc::default();
        let mut cb = MacClipboard::new().unwrap();
        let g = got.clone();
        cb.watch(Box::new(move |f| {
            g.lock().unwrap().push(f);
            true
        }));
        put_as_finder(&[a.clone(), b.clone()]);
        for _ in 0..40 {
            if !got.lock().unwrap().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let first = got.lock().unwrap().clone();
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(files::files_of(&first[0]), Some(vec![a.clone(), b.clone()]));
        assert_eq!(first[0][0].0, MIME_FILES);
        assert!(
            first[0]
                .iter()
                .any(|(m, t)| m == MIME_TEXT && t == b"a b.txt\nfolder"),
            "{first:?}"
        );

        cb.set(vec![(MIME_FILES.to_owned(), files::uri_list(&[b.clone()]))])
            .unwrap();
        thread::sleep(POLL * 4);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(got.lock().unwrap().len(), 1, "its own not reported");
    }

    /// The pasteboard server is asked what it kept: the file URLs put are
    /// one item each, and fewer than were put are told as refused.
    /// Ignored: it takes the pasteboard of whoever runs it. CI runs it.
    #[test]
    #[ignore]
    fn file_urls_the_pasteboard_did_not_keep_are_refused() {
        let dir = std::env::temp_dir().join(format!("floe-mac-kept-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"b").unwrap();

        write_files(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(items_kept(), Some(2));
        assert_eq!(files_kept(2), Ok(()));
        assert!(
            matches!(files_kept(3), Err(ClipError::Refused(e)) if e.contains("2 of 3")),
            "{:?}",
            files_kept(3)
        );
        clear_if(change_count().unwrap()).unwrap().unwrap();
        assert_eq!(items_kept(), Some(0));
        assert!(matches!(files_kept(1), Err(ClipError::Refused(_))));
        let _ = fs::remove_dir_all(&dir);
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
