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
//! notification; a thread compares its change count and types four times a
//! second. The count goes up as a program empties the pasteboard, before it
//! puts anything there, and not again: what is there then may be nothing, a
//! part of the copy, or a password whose mark is yet to come. So a change is
//! read once the types stay the same for a moment ([`settled`]), and again
//! should more come after all. Changes this side made are not reported. A
//! change that leaves no type is a pasteboard emptied ([`Gate::emptied`]);
//! one with a type of [`mark::mac`] is not read ([`Gate::secret`]).

use std::ffi::{CStr, CString, OsStr, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::convert::{normalize_html, normalize_text};
use crate::files::{self, MIME_FILES};
use crate::{
    ClipError, Clipboard, Delivery, Formats, Gate, MIME_HTML, MIME_PNG, MIME_TEXT, OnChange,
    bitmap, mark,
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
/// How often the types of a change are looked at until they stay the same,
/// how many times in a row they are to be, and how many looks it takes at
/// most: programs put the types one by one, each some milliseconds after the
/// one before.
const SETTLE: Duration = Duration::from_millis(10);
const SETTLED: u32 = 5;
const SETTLE_LOOKS: u32 = 30;
/// How long what the peer sends waits for that at most, however long a look
/// takes: less than it waits for a change here to be read, half a second.
const SETTLE_MOST: Duration = Duration::from_millis(300);
/// For how many looks ([`POLL`]) after a change the content of a type that
/// was named without any is waited for, the time it takes to ask for it
/// counted in ([`looks`]).
const WAITS: u32 = 8;
/// For how many looks ([`POLL`]), the one that sent it the first, a text may
/// be that of a password whose mark is yet to come. The mark is seen at any
/// look after it came; but a password copied over before the next one never
/// showed it, and marked as what covers it is, the peer empties it. Of
/// something else copied within these two seconds before a password, the
/// peer loses that too.
const MARK_LOOKS: u32 = 8;
/// How long after putting file URLs the pasteboard is looked at once more,
/// for an entry it drops a little later.
const FILES_RECHECK: Duration = Duration::from_millis(50);

const TYPE_TEXT: &str = "public.utf8-plain-text";
const TYPE_HTML: &str = "public.html";
const TYPE_PNG: &str = "public.png";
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

/// The pasteboard is used by one thread at a time: AppKit keeps what it holds
/// in one object for the whole program, and crashes when two ask it at once.
static USED: Mutex<()> = Mutex::new(());

/// Around each use of the pasteboard, never two of them on one thread: no
/// other thread uses it meanwhile, and what the calls leave is let go.
struct Pool {
    pool: *mut c_void,
    /// Dropped after the pool is let go.
    _used: MutexGuard<'static, ()>,
}

impl Pool {
    fn new() -> Pool {
        let used = USED.lock().unwrap_or_else(|e| e.into_inner());
        Pool {
            // SAFETY: popped on drop, on the same thread.
            pool: unsafe { objc_autoreleasePoolPush() },
            _used: used,
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: pushed by `Pool::new`.
        unsafe { objc_autoreleasePoolPop(self.pool) }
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

/// What the pasteboard says it holds, its content not read.
#[derive(Debug, Default, Clone, PartialEq)]
struct Sight {
    count: isize,
    names: Vec<String>,
}

impl Sight {
    fn now() -> Result<Sight, ClipError> {
        let _pool = Pool::new();
        // SAFETY: methods of the pasteboard, the pool around them.
        unsafe {
            let pb = pasteboard()?;
            Ok(Sight {
                count: msg!(isize; pb, c"changeCount"),
                names: type_names(pb),
            })
        }
    }

    /// Whether reading gives the same as at `other`: the same change, with
    /// the same of the types that are read or say what is.
    fn reads_as(&self, other: &Sight) -> bool {
        let has = |s: &Sight, ty: &str| s.names.iter().any(|n| n == ty);
        self.count == other.count
            && self.names.is_empty() == other.names.is_empty()
            && mark::mac(&self.names) == mark::mac(&other.names)
            && [TYPE_TEXT, TYPE_HTML, TYPE_PNG, TYPE_TIFF, TYPE_FILE_URL]
                .iter()
                .all(|ty| has(self, ty) == has(other, ty))
    }
}

/// What the pasteboard holds once that stays the same for [`SETTLED`] looks,
/// or once none of `looks` is left or it is `late`.
fn settled<E>(
    mut see: impl FnMut() -> Result<Sight, E>,
    mut sleep: impl FnMut(Duration),
    looks: &mut u32,
    late: impl Fn() -> bool,
) -> Result<Sight, E> {
    let mut last = see()?;
    let mut same = 0;
    while same < SETTLED && *looks > 0 && !late() {
        *looks -= 1;
        sleep(SETTLE);
        let now = see()?;
        same = if now == last { same + 1 } else { 0 };
        last = now;
    }
    Ok(last)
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

/// The name of the type of `mime`, one of [`types`].
fn type_of(mime: &str) -> &'static str {
    match mime {
        MIME_TEXT => TYPE_TEXT,
        MIME_HTML => TYPE_HTML,
        _ => TYPE_PNG,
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

/// Those of `types` the pasteboard has no content of.
///
/// # Safety
/// Calls into the Objective-C runtime; keep a [`Pool`] alive around it.
unsafe fn without_content(pb: Id, types: &[&'static str]) -> Vec<&'static str> {
    let empty = |ty: &&str| {
        let Ok(name) = CString::new(*ty) else {
            return false;
        };
        // SAFETY: an NSString made of the name, and a method taking one.
        unsafe {
            let string = objc_getClass(c"NSString".as_ptr());
            let ty = msg!(Id; string, c"stringWithUTF8String:", name.as_ptr() => *const c_char);
            !ty.is_null() && msg!(Id; pb, c"dataForType:", ty => Id).is_null()
        }
    };
    types.iter().copied().filter(empty).collect()
}

/// Whether the pasteboard has content by now of one of `types`.
fn content_came(types: &[&'static str]) -> bool {
    let _pool = Pool::new();
    // SAFETY: the pool is alive.
    unsafe { pasteboard().is_ok_and(|pb| without_content(pb, types).len() < types.len()) }
}

/// For how many looks the pasteboard was `asked`, [`WAITS`] at most: a slow
/// Mac takes longer than one at times, a program that does not answer much
/// longer.
fn looks(asked: Duration) -> u32 {
    let n = asked.as_millis() / POLL.as_millis();
    u32::try_from(n).unwrap_or(WAITS).min(WAITS)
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

/// What the pasteboard holds in the three types, what it said it did, and
/// the types it named without content: a program that declares them all puts
/// that after. An image only there as TIFF is read as PNG (see
/// [`takes_tiff`]); the PNG, not the TIFF, is held to the size limit.
fn read() -> Result<(Read, Sight, Vec<&'static str>), ClipError> {
    let max = proto::MAX_FRAME_LEN;
    let _pool = Pool::new();
    let mut formats = Vec::new();
    let mut left = Vec::new();
    // SAFETY: NSPasteboard, NSArray, NSString and NSData methods; the bytes
    // are copied while the pool keeps the objects alive.
    unsafe {
        let pb = pasteboard()?;
        let at = Sight {
            count: msg!(isize; pb, c"changeCount"),
            names: type_names(pb),
        };
        let names = &at.names;
        if names.is_empty() {
            return Ok((Read::Empty, at, Vec::new()));
        }
        let secret = mark::mac(names);
        let named = |ty: &str| names.iter().any(|n| n == ty);
        let mut missing = Vec::new();
        if secret.is_none() && named(TYPE_FILE_URL) {
            match file_paths(pb) {
                Some(paths) => formats.push((MIME_FILES.to_owned(), files::uri_list(&paths))),
                None if without_content(pb, &[TYPE_FILE_URL]).is_empty() => proto::logln!(
                    "clip: pasteboard file URLs not all of local files; not sent as files"
                ),
                None => missing.push(TYPE_FILE_URL),
            }
        }
        for (mime, ty) in types() {
            if secret.is_some() && mime != MIME_TEXT {
                continue;
            }
            let data = msg!(Id; pb, c"dataForType:", ty => Id);
            if data.is_null() {
                missing.extend([type_of(mime)].into_iter().filter(|ty| named(ty)));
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
            return Ok((Read::Secret(m, text), at, missing));
        }
        if !left.contains(&MIME_PNG) && takes_tiff(names, &formats) {
            match tiff_png(pb) {
                Ok(Some(png)) if png.len() > max => {
                    proto::logln!(
                        "clip: pasteboard TIFF of {} bytes as PNG exceeds {max}; not sent",
                        png.len()
                    );
                    left.push(MIME_PNG);
                }
                Ok(Some(png)) => formats.push((MIME_PNG.to_owned(), png)),
                Ok(None) => missing.push(TYPE_TIFF),
                Err(e) => proto::logln!("clip: pasteboard TIFF: {e}"),
            }
        }
        Ok((Read::Formats(formats, left), at, missing))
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
    stop: AtomicBool,
    /// What was looked at last ([`look`]). Locked while writing, so the
    /// watcher does not read half a change, and while reading.
    last: Mutex<Last>,
}

impl Shared {
    fn last(&self) -> MutexGuard<'_, Last> {
        self.last.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The change looked at last, and what became of it.
#[derive(Default)]
struct Last {
    sight: Sight,
    /// Nothing was there: told should it be so at the next look still.
    emptied: bool,
    /// Its types named without content ([`WAITS`]).
    missing: Vec<&'static str>,
    waited: u32,
    /// The peer holds it: it went, or had gone right before.
    sent: bool,
    /// For how many looks more what the peer holds of this side, this change
    /// or one before, may have had a mark no look saw ([`MARK_LOOKS`]).
    fresh: u32,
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
            last: Mutex::default(),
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
    let on = || !shared.stop.load(Ordering::Acquire);
    while on() {
        thread::sleep(POLL);
        look(shared, false, &on);
    }
}

/// Reports what another program put on the pasteboard since the last look,
/// or more of what it did, and returns what it holds, locked: nothing came
/// since but what comes this moment. One only emptied is told at the next
/// look: the copy may be on its way. Before this side writes (`over`), it is
/// told now. While the types still change nothing is locked, for this side's
/// writing not to wait, and that waits no longer than [`SETTLE_MOST`]; `None`
/// once it is not `wanted` any more.
fn look<'a>(
    shared: &'a Shared,
    over: bool,
    wanted: &dyn Fn() -> bool,
) -> Option<MutexGuard<'a, Last>> {
    let begun = Instant::now();
    let late = || over && begun.elapsed() >= SETTLE_MOST;
    if !over {
        let mut last = shared.last();
        last.fresh = last.fresh.saturating_sub(1);
    }
    let mut looks = SETTLE_LOOKS;
    let mut calm = None;
    loop {
        let mut last = shared.last();
        let waits = looks > 0 && !late();
        #[cfg(test)]
        tests::UNSETTLED.store(!waits, Ordering::Release);
        match try_look(shared, &mut last, over, calm.as_ref(), waits) {
            Ok(true) => return Some(last),
            Ok(false) => {}
            Err(e) => {
                proto::logln!("clip: pasteboard: {e}");
                return Some(last);
            }
        }
        drop(last);
        let see = || match wanted() {
            true => Sight::now().map_err(Some),
            false => Err(None),
        };
        match settled(see, thread::sleep, &mut looks, late) {
            Ok(sight) => calm = Some(sight),
            Err(None) => return None,
            // Told of by the look that comes now.
            Err(Some(_)) => looks = 0,
        }
    }
}

/// One look, of [`look`]: false when the pasteboard is first to stay the
/// same for a moment, as it did when `calm`, if it is to be waited for
/// (`waits`).
fn try_look(
    shared: &Shared,
    last: &mut Last,
    over: bool,
    calm: Option<&Sight>,
    waits: bool,
) -> Result<bool, ClipError> {
    let now = Sight::now()?;
    if now.count == shared.own.load(Ordering::Acquire) {
        if now.count != last.sight.count {
            *last = Last {
                sight: now,
                ..Last::default()
            };
        }
        return Ok(true);
    }
    #[cfg(test)]
    if mark::mac(&now.names).is_some() {
        tests::MARKED.fetch_add(1, Ordering::AcqRel);
    }
    let went = last.fresh > 0 || (last.sent && now.count == last.sight.count);
    if went && mark::mac(&now.names).is_some() {
        // Its text went before the mark came, or that of one copied right
        // before it, as marked as this: the peer empties it, whatever is
        // there once the types stay the same.
        shared.gate.emptied(shared.gate.begin_read());
        (last.sent, last.fresh) = (false, 0);
    }
    if now.reads_as(&last.sight) {
        if last.emptied {
            (last.emptied, last.fresh) = (false, 0);
            shared.gate.emptied(shared.gate.begin_read());
            return Ok(true);
        }
        if last.missing.is_empty() {
            return Ok(true);
        }
        let asked = Instant::now();
        if !content_came(&last.missing) {
            last.waited += 1 + looks(asked.elapsed());
            if last.waited >= WAITS {
                last.missing.clear();
            }
            return Ok(true);
        }
    } else if waits && calm != Some(&now) {
        return Ok(false);
    }
    let mut generation = shared.gate.begin_read();
    let asked = Instant::now();
    let (read, at, mut missing) = match read() {
        Ok(got) => got,
        Err(e) if now.count == last.sight.count => {
            // More of what went, if any did: a mark is looked for still.
            shared.gate.read_done(generation);
            last.sight = now;
            return Err(e);
        }
        Err(e) => {
            shared.gate.deliver(generation, Vec::new());
            *last = Last {
                sight: now,
                ..Last::default()
            };
            return Err(e);
        }
    };
    // Changed while it was read, it may be of two copies, or without the mark
    // of a secret that came since: it is to stay the same again first.
    if !Sight::now().is_ok_and(|after| after.reads_as(&at)) {
        shared.gate.read_done(generation);
        return Ok(!waits);
    }
    let (waited, sent) = if at.count == last.sight.count {
        (last.waited, last.sent)
    } else {
        (0, false)
    };
    let waited = waited + looks(asked.elapsed());
    if waited >= WAITS {
        missing.clear();
    }
    let mut fresh = last.fresh;
    let mut emptied = false;
    let delivery = match read {
        Read::Formats(formats, left) => shared.gate.deliver_part(generation, formats, left),
        Read::Empty if !over => {
            shared.gate.read_done(generation);
            emptied = true;
            Delivery::Empty
        }
        Read::Empty => {
            fresh = 0;
            shared.gate.emptied(generation)
        }
        Read::Secret(m, text) => {
            if sent || fresh > 0 {
                // The mark came as it was read.
                shared.gate.emptied(generation);
                generation = shared.gate.begin_read();
                fresh = 0;
            }
            shared.gate.secret(generation, m, text)
        }
    };
    let sent = matches!(delivery, Delivery::Sent | Delivery::Echo);
    *last = Last {
        sight: at,
        emptied,
        missing,
        waited,
        sent,
        fresh: if sent { MARK_LOOKS } else { fresh },
    };
    Ok(true)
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
        // A copy made since the last look is newer than these.
        let Some(_last) = look(&self.shared, true, wanted) else {
            return Ok(false);
        };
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
        let _last = self.shared.last();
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

    fn sight(count: isize, names: &[&str]) -> Sight {
        Sight {
            count,
            names: names.iter().map(|n| (*n).to_owned()).collect(),
        }
    }

    /// What [`settled`] finds of a program that has put `steps`, (when in
    /// ms, what is there from then on), looked at first at `from`, each look
    /// taking `takes` ms, and `most` ms at most; and when.
    fn found(steps: &[(u64, Sight)], from: u64, takes: u64, most: u64) -> (Sight, u64) {
        let at = std::cell::Cell::new(from);
        let see = || {
            at.set(at.get() + takes);
            let there = steps.iter().rev().find(|(t, _)| *t <= at.get());
            Ok::<_, ()>(there.map(|(_, s)| s.clone()).unwrap_or_default())
        };
        let sleep = |d: Duration| at.set(at.get() + d.as_millis() as u64);
        let late = || at.get() - from >= most;
        let s = settled(see, sleep, &mut { SETTLE_LOOKS }, late).unwrap();
        (s, at.get())
    }

    #[test]
    fn a_copy_is_read_once_its_types_stay_the_same() {
        let whole = sight(2, &[TYPE_TEXT, TYPE_HTML, mark::MAC_CONCEALED]);
        for gap in [1, 5, 20, 40] {
            let steps = [
                (0, sight(2, &[])),
                (gap, sight(2, &[TYPE_TEXT])),
                (2 * gap, sight(2, &[TYPE_TEXT, TYPE_HTML])),
                (3 * gap, whole.clone()),
            ];
            for from in 0..=3 * gap {
                let (s, at) = found(&steps, from, 0, u64::MAX);
                assert_eq!(s, whole, "{gap} ms, looked at {from}");
                assert!(at <= 3 * gap + 60, "{at} ms for {gap}");
            }
        }
        // All there from the first: no longer than it takes to know.
        let at_once = [(0, whole.clone())];
        assert_eq!(found(&at_once, 0, 0, u64::MAX), (whole.clone(), 50));
        // One that never stays the same is read all the same.
        let steps: Vec<_> = (0..500).map(|n| (n * 10, sight(n as isize, &[]))).collect();
        assert_eq!(found(&steps, 0, 0, u64::MAX).1, 300);
        // On a slow Mac too what the peer sends waits no longer than it may,
        // but for the look begun last; and what stays the same is found.
        let most = SETTLE_MOST.as_millis() as u64;
        for takes in [1, 20, 50, 100] {
            let (_, at) = found(&steps, 0, takes, most);
            assert!(at < most + takes + 10, "{at} ms, {takes} a look");
        }
        assert_eq!(found(&at_once, 0, 40, most), (whole, 290));
    }

    #[test]
    fn a_slow_answer_counts_as_the_looks_it_takes() {
        assert_eq!(looks(Duration::ZERO), 0);
        assert_eq!(looks(POLL - Duration::from_millis(1)), 0);
        // A slow Mac: not given up at the first.
        assert_eq!(looks(POLL * 2), 2);
        // A program that does not answer: not asked again.
        assert_eq!(looks(POLL * WAITS), WAITS);
        assert_eq!(looks(Duration::MAX), WAITS);
    }

    #[test]
    fn a_change_is_read_again_for_the_types_that_are_read_and_the_marks() {
        let a = sight(3, &[TYPE_TEXT, "NSStringPboardType"]);
        assert!(a.reads_as(&a));
        assert!(a.reads_as(&sight(3, &[TYPE_TEXT, "com.example.own"])));
        assert!(!a.reads_as(&sight(4, &[TYPE_TEXT])));
        for more in [
            TYPE_HTML,
            TYPE_PNG,
            TYPE_TIFF,
            TYPE_FILE_URL,
            mark::MAC_CONCEALED,
            mark::MAC_TRANSIENT,
        ] {
            assert!(!a.reads_as(&sight(3, &[TYPE_TEXT, more])), "{more}");
        }
        assert!(!sight(3, &[]).reads_as(&sight(3, &["com.example.own"])));
    }

    /// Waits until `there`, 20 s at most: a busy Mac takes its time.
    fn until(there: impl Fn() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(20);
        while !there() {
            if Instant::now() > end {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// A program that copies "`name` 1", "`name` 2"... every 40 ms until told
    /// to end. Dropped, as when a test fails, it has ended: the tests after
    /// find the pasteboard left alone.
    struct Copying {
        copied: Arc<AtomicIsize>,
        end: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Copying {
        fn begin(name: &'static str) -> Copying {
            let copied = Arc::new(AtomicIsize::new(0));
            let end = Arc::new(AtomicBool::new(false));
            let (n, ends) = (copied.clone(), end.clone());
            let thread = thread::spawn(move || {
                while !ends.load(Ordering::Acquire) {
                    let n = n.fetch_add(1, Ordering::AcqRel) + 1;
                    put_raw(&[(TYPE_TEXT, format!("{name} {n}").as_bytes())]);
                    thread::sleep(Duration::from_millis(40));
                }
            });
            Copying {
                copied,
                end,
                thread: Some(thread),
            }
        }

        /// Ends it once it has copied something more, all of it after this
        /// began: how often it copied.
        fn end(mut self) -> isize {
            let now = self.copied.load(Ordering::Acquire);
            until(|| self.copied.load(Ordering::Acquire) > now + 1);
            self.end.store(true, Ordering::Release);
            self.thread.take().unwrap().join().unwrap();
            self.copied.load(Ordering::Acquire)
        }
    }

    impl Drop for Copying {
        fn drop(&mut self) {
            self.end.store(true, Ordering::Release);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// Empties the pasteboard, or `declares` the types to come.
    fn begin(declares: &[&str]) {
        let _pool = Pool::new();
        // SAFETY: the pool is alive; NSPasteboard and NSMutableArray methods.
        unsafe {
            let pb = pasteboard().unwrap();
            if declares.is_empty() {
                msg!(isize; pb, c"clearContents");
                return;
            }
            let types = msg!(Id; objc_getClass(c"NSMutableArray".as_ptr()), c"array");
            for ty in declares {
                msg!((); types, c"addObject:", ns_string(ty) => Id);
            }
            msg!(isize; pb, c"declareTypes:owner:", types => Id, std::ptr::null_mut() => Id);
        }
    }

    /// Puts `bytes` beside what is there, as one more type of the same copy.
    fn add(ty: &str, bytes: &[u8]) {
        let _pool = Pool::new();
        // SAFETY: as in `put_raw`.
        unsafe {
            let pb = pasteboard().unwrap();
            let d = msg!(Id; objc_getClass(c"NSData".as_ptr()), c"dataWithBytes:length:",
                bytes.as_ptr() as *const c_void => *const c_void, bytes.len() => usize);
            assert_ne!(
                msg!(u8; pb, c"setData:forType:", d => Id, ns_string(ty) => Id),
                0
            );
        }
    }

    /// # Safety
    /// A [`Pool`] is alive.
    unsafe fn ns_string(s: &str) -> Id {
        let s = CString::new(s).unwrap();
        // SAFETY: said above.
        unsafe {
            let class = objc_getClass(c"NSString".as_ptr());
            msg!(Id; class, c"stringWithUTF8String:", s.as_ptr() => *const c_char)
        }
    }

    /// Empties the pasteboard, or `declares` the types of `items`, and puts
    /// them one by one, each `gap` after what was before.
    fn put_in_steps(items: &[(&str, &[u8])], gap: Duration, declares: bool) {
        let types: Vec<&str> = items.iter().map(|(ty, _)| *ty).collect();
        begin(if declares { &types } else { &[] });
        for (ty, bytes) in items {
            thread::sleep(gap);
            add(ty, bytes);
        }
    }

    /// What is told of a copy looked at between its steps, the looks made
    /// here: nothing of the copy is lost, one emptied is told at the look
    /// after, and the text of a password that went before its mark came is
    /// taken back. Ignored: it takes the pasteboard of whoever runs it. CI
    /// runs it.
    #[test]
    #[ignore]
    fn a_copy_looked_at_between_its_steps_is_told_as_it_grows() {
        let got: Arc<Mutex<Vec<Formats>>> = Arc::default();
        let shared = Shared {
            gate: Gate::new(),
            own: AtomicIsize::new(change_count().unwrap()),
            stop: AtomicBool::new(false),
            last: Mutex::default(),
        };
        let g = got.clone();
        shared.gate.watch(Box::new(move |f| {
            g.lock().unwrap().push(f);
            true
        }));
        let told_now = || std::mem::take(&mut *got.lock().unwrap());
        let told = || {
            drop(look(&shared, false, &|| true));
            told_now()
        };
        let text = |s: &str| (MIME_TEXT.to_owned(), s.as_bytes().to_vec());
        let html = |s: &str| (MIME_HTML.to_owned(), s.as_bytes().to_vec());
        let nothing: [Formats; 0] = [];
        let emptied = [Formats::new()];
        assert_eq!(told(), nothing, "there from before");

        begin(&[]);
        add(TYPE_TEXT, b"waited for");
        let asked = std::cell::Cell::new(0);
        let free = || {
            asked.set(asked.get() + 1);
            shared.last.try_lock().is_ok()
        };
        let looked = look(&shared, false, &free).is_some();
        assert!(looked && asked.get() > SETTLED, "locked while it waited");
        assert_eq!(told_now(), [vec![text("waited for")]]);
        // What the peer sent waits so long, however slow each look is.
        let asked = std::cell::Cell::new(0);
        let slow = || {
            asked.set(asked.get() + 1);
            put_raw(&[(TYPE_TEXT, format!("copy {}", asked.get()).as_bytes())]);
            thread::sleep(SETTLE_MOST / 5);
            true
        };
        put_raw(&[(TYPE_TEXT, b"copy 0")]);
        assert!(look(&shared, true, &slow).is_some());
        assert!(
            (1..=6).contains(&asked.get()),
            "looked {} times",
            asked.get()
        );
        assert_eq!(told_now(), [vec![text(&format!("copy {}", asked.get()))]]);

        begin(&[]);
        assert_eq!(told(), nothing, "a copy may be on its way");
        add(TYPE_TEXT, b"one");
        assert_eq!(told(), [vec![text("one")]]);
        assert_eq!(told(), nothing);
        add(TYPE_HTML, b"<b>one</b>");
        assert_eq!(told(), [vec![text("one"), html("<b>one</b>")]]);
        assert_eq!(told(), nothing);

        begin(&[]);
        assert_eq!(told(), nothing);
        assert_eq!(told(), emptied);
        assert_eq!(told(), nothing);

        begin(&[TYPE_TEXT, TYPE_HTML]);
        assert_eq!(told(), nothing, "named alone");
        add(TYPE_TEXT, b"two");
        assert_eq!(told(), [vec![text("two")]]);
        add(TYPE_HTML, b"<b>two</b>");
        assert_eq!(told(), [vec![text("two"), html("<b>two</b>")]]);

        begin(&[]);
        add(TYPE_TEXT, b"hunter2");
        assert_eq!(told(), [vec![text("hunter2")]]);
        add(mark::MAC_CONCEALED, b"");
        assert_eq!(told(), emptied, "taken back");
        begin(&[]);
        add(TYPE_TEXT, b"hunter2");
        assert_eq!(told(), nothing, "put back without the mark");

        // Another password copied before the mark of the one before is told
        // of: seen while the types are waited for, or not at all.
        let secret = |s: &str| put_raw(&[(TYPE_TEXT, s.as_bytes()), (mark::MAC_CONCEALED, b"")]);
        begin(&[]);
        add(TYPE_TEXT, b"hunter3");
        assert_eq!(told(), [vec![text("hunter3")]]);
        assert_eq!(told(), nothing, "looked at again");
        add(mark::MAC_CONCEALED, b"");
        let asked = std::cell::Cell::new(false);
        let next = || {
            if !asked.replace(true) {
                secret("hunter4");
            }
            true
        };
        drop(look(&shared, false, &next));
        assert_eq!(told_now(), emptied, "gone as it was waited for");
        begin(&[]);
        add(TYPE_TEXT, b"hunter4b");
        assert_eq!(told(), [vec![text("hunter4b")]]);
        assert_eq!(told(), nothing, "looked at again");
        add(mark::MAC_CONCEALED, b"");
        secret("hunter4c");
        assert_eq!(told(), emptied, "marked and gone between two looks");
        begin(&[]);
        add(TYPE_TEXT, b"hunter4e");
        assert_eq!(told(), [vec![text("hunter4e")]]);
        secret("hunter 0");
        let seen = std::cell::Cell::new(0);
        let changing = || {
            seen.set(seen.get() + 1);
            secret(&format!("hunter {}", seen.get()));
            seen.get() < 3
        };
        assert!(look(&shared, false, &changing).is_none());
        assert_eq!(told_now(), emptied, "not once the types stay the same");
        begin(&[]);
        add(TYPE_TEXT, b"hunter4d");
        assert_eq!(told(), [vec![text("hunter4d")]]);
        assert_eq!(told(), nothing, "looked at again");
        begin(&[]);
        add(TYPE_TEXT, b"hunter4d");
        // Told of again if this Mac took long to come here.
        let again = told();
        assert!(again == nothing || again == [vec![text("hunter4d")]]);
        add(mark::MAC_CONCEALED, b"");
        assert_eq!(told(), emptied, "copied twice, marked the second time");
        begin(&[]);
        add(TYPE_TEXT, b"hunter5");
        assert_eq!(told(), [vec![text("hunter5")]]);
        secret("hunter6");
        assert_eq!(told(), emptied, "gone before the next look");
        begin(&[]);
        add(TYPE_TEXT, b"hunter7");
        assert_eq!(told(), [vec![text("hunter7")]]);
        begin(&[]);
        assert_eq!(told(), nothing, "a copy may be on its way");
        add(TYPE_TEXT, b"hunter8");
        add(mark::MAC_CONCEALED, b"");
        assert_eq!(told(), emptied, "gone with nothing there meanwhile");
        // What stayed without a mark is no secret.
        begin(&[]);
        add(TYPE_TEXT, b"kept");
        assert_eq!(told(), [vec![text("kept")]]);
        for _ in 0..MARK_LOOKS {
            assert_eq!(told(), nothing);
        }
        secret("hunter9");
        assert_eq!(told(), nothing, "the peer keeps it");

        // Named, and never there: asked for no more after a while.
        begin(&[TYPE_TEXT, TYPE_HTML]);
        add(TYPE_TEXT, b"three");
        assert_eq!(told(), [vec![text("three")]]);
        for _ in 0..WAITS {
            assert_eq!(told(), nothing);
        }
        assert!(shared.last().missing.is_empty());
    }

    /// A program that takes longer than a look between emptying the
    /// pasteboard and each type it puts, all of one change count: nothing of
    /// it is lost, and the text of a password that went before its mark came
    /// is taken back. Ignored: it takes the pasteboard of whoever runs it.
    /// CI runs it.
    #[test]
    #[ignore]
    fn a_copy_put_in_steps_is_read_to_its_end() {
        let got: Arc<Mutex<Vec<Formats>>> = Arc::default();
        let mut cb = MacClipboard::new().unwrap();
        let g = got.clone();
        cb.watch(Box::new(move |f| {
            g.lock().unwrap().push(f);
            true
        }));
        let told = || {
            thread::sleep(POLL * 4);
            std::mem::take(&mut *got.lock().unwrap())
        };
        let gap = POLL * 2;
        for (declares, text) in [(false, "in steps"), (true, "declared")] {
            let html = format!("<b>{text}</b>");
            put_in_steps(
                &[(TYPE_TEXT, text.as_bytes()), (TYPE_HTML, html.as_bytes())],
                gap,
                declares,
            );
            until(|| got.lock().unwrap().last().is_some_and(|f| f.len() > 1));
            let told = told();
            let whole = told.last().expect(text);
            assert_eq!(whole[0], (MIME_TEXT.to_owned(), text.as_bytes().to_vec()));
            assert_eq!(whole[1].0, MIME_HTML, "{told:?}");
        }
        put_in_steps(
            &[(TYPE_TEXT, b"hunter2"), (mark::MAC_CONCEALED, b"")],
            gap,
            false,
        );
        // Whether the text was told of or not.
        assert!(until(|| got
            .lock()
            .unwrap()
            .last()
            .is_none_or(Vec::is_empty)));
        assert!(told().last().is_none_or(Vec::is_empty));
    }

    /// A program that copies again and again, faster than the types can be
    /// told to stay the same: it is told of meanwhile, and of the last one;
    /// what the peer copied is put all the same, and emptying what it put
    /// loses no copy made here. Ignored: it takes the pasteboard of whoever
    /// runs it. CI runs it.
    #[test]
    #[ignore]
    fn copies_one_after_another_hold_nothing_up() {
        let got: Arc<Mutex<Vec<Formats>>> = Arc::default();
        let mut cb = MacClipboard::new().unwrap();
        let g = got.clone();
        cb.watch(Box::new(move |f| {
            g.lock().unwrap().push(f);
            true
        }));
        let text = |s: &str| vec![(MIME_TEXT.to_owned(), s.as_bytes().to_vec())];
        let last_is = |s: &str| until(|| got.lock().unwrap().last() == Some(&text(s)));
        let program = Copying::begin("copy");
        assert!(
            until(|| got.lock().unwrap().len() > 1),
            "told only of the last"
        );
        let n = program.end();
        assert!(last_is(&format!("copy {n}")), "{:?}", got.lock().unwrap());

        let program = Copying::begin("again");
        thread::sleep(POLL * 2);
        let offer = text("the peer's");
        let fp = crate::fingerprint(&offer);
        // How long it may take: `a_copy_is_read_once_its_types_stay_the_same`.
        assert!(cb.put(offer, fp, &|| true).unwrap());
        assert!(!cb.put(text("not wanted"), None, &|| false).unwrap());
        let n = program.end();
        assert!(last_is(&format!("again {n}")), "{:?}", got.lock().unwrap());

        // Emptied by the peer right as something is copied here.
        for (i, wait) in [0, 100, 200, 260, 290, 310].into_iter().enumerate() {
            let offer = text(&format!("offer {i}"));
            let fp = crate::fingerprint(&offer);
            assert!(cb.put(offer, fp, &|| true).unwrap());
            got.lock().unwrap().clear();
            let copy = format!("over it {i}");
            put_raw(&[(TYPE_TEXT, copy.as_bytes())]);
            thread::sleep(Duration::from_millis(wait));
            cb.clear(fp.unwrap()).unwrap();
            assert!(last_is(&copy), "after {wait} ms: {:?}", got.lock().unwrap());
            thread::sleep(POLL * 2);
            let told = std::mem::take(&mut *got.lock().unwrap());
            assert_eq!(told, [text(&copy)], "after {wait} ms");
        }
    }

    /// Whether the look going on waits no longer for the types to stay the same,
    /// and how often a look found a mark.
    pub(super) static UNSETTLED: AtomicBool = AtomicBool::new(false);
    pub(super) static MARKED: AtomicIsize = AtomicIsize::new(0);

    /// Passwords copied one after another, each with its mark a moment after
    /// its text, later than a text is waited with, or once the text went and was
    /// looked at again, and then gone at once: none is told of, or it is taken back
    /// by the first look that finds a mark, its own or that of a next one. What is
    /// told of with its mark on time is one of a slow Mac, where the types changed
    /// for all the looks there are. Ignored: it takes the pasteboard of whoever runs
    /// it. CI runs it.
    #[test]
    #[ignore]
    fn no_text_is_left_with_the_peer_whose_mark_comes_after_it() {
        // Each with whether it was waited for no longer, and the marks found.
        type Told = (Formats, bool, isize);
        let got: Arc<Mutex<Vec<Told>>> = Arc::default();
        let mut cb = MacClipboard::new().unwrap();
        let g = got.clone();
        cb.watch(Box::new(move |f| {
            let unsettled = UNSETTLED.load(Ordering::Acquire);
            let marked = MARKED.load(Ordering::Acquire);
            g.lock().unwrap().push((f, unsettled, marked));
            true
        }));
        let (gap, pause) = (Duration::from_millis(20), Duration::from_millis(210));
        let mut copied = Vec::new();
        for i in 0..60 {
            let (wait, stays) = match i % 6 {
                1 | 2 => (SETTLE * (SETTLED + 4), pause),
                4 => (POLL * 3, gap),
                _ => (gap, pause),
            };
            let text = format!("hunter {i}");
            begin(&[]);
            thread::sleep(gap);
            let from = Instant::now();
            add(TYPE_TEXT, text.as_bytes());
            thread::sleep(wait);
            add(mark::MAC_CONCEALED, b"");
            // No less than the text was there without its mark: on a slow Mac that
            // is found some time after it was put.
            let marked = || mark::mac(&Sight::now().unwrap().names).is_some();
            assert!(until(marked));
            let bare = from.elapsed();
            copied.push((vec![(MIME_TEXT.to_owned(), text.into_bytes())], bare));
            thread::sleep(stays);
        }
        thread::sleep(POLL * 4);
        until(|| got.lock().unwrap().last().is_none_or(|t| t.0.is_empty()));
        let told = std::mem::take(&mut *got.lock().unwrap());
        for (i, (text, unsettled, marked)) in told.iter().enumerate() {
            if text.is_empty() {
                continue;
            }
            let bare = copied.iter().find(|c| c.0 == *text).unwrap().1;
            let late = bare >= SETTLE * SETTLED;
            let next = told.get(i + 1);
            let gone = next.is_some_and(|n| n.0.is_empty() || n.2 == *marked);
            assert!(
                (late || *unsettled) && gone,
                "{i}: {told:?}, copied {copied:?}"
            );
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
